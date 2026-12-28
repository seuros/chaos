//! Session-based orchestration for `@` file searches.
//!
//! `ChatComposer` publishes every change of the `@token` as
//! `AppEvent::StartFileSearch(query)`. This manager owns a single
//! `chaos-locate` session, retaining a completed index briefly between searches.

use chaos_locate as file_search;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;

use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;

pub(crate) struct FileSearchManager {
    state: Arc<Mutex<SearchState>>,
    search_dir: PathBuf,
    app_tx: AppEventSender,
}

struct SearchState {
    latest_query: String,
    session: Option<file_search::FileSearchSession>,
    session_token: usize,
    complete: bool,
    expiry: Option<tokio::task::JoinHandle<()>>,
}

impl FileSearchManager {
    pub fn new(search_dir: PathBuf, tx: AppEventSender) -> Self {
        Self {
            state: Arc::new(Mutex::new(SearchState {
                latest_query: String::new(),
                session: None,
                session_token: 0,
                complete: false,
                expiry: None,
            })),
            search_dir,
            app_tx: tx,
        }
    }

    /// Updates the directory used for file searches.
    /// This should be called when the session's CWD changes on resume.
    /// Drops the current session so it will be recreated with the new directory on next query.
    pub fn update_search_dir(&mut self, new_dir: PathBuf) {
        self.search_dir = new_dir;
        let Ok(mut st) = self.state.lock() else {
            tracing::warn!("file search state is poisoned; directory update skipped");
            return;
        };
        st.session.take();
        if let Some(task) = st.expiry.take() {
            task.abort();
        }
        st.latest_query.clear();
    }

    /// Call whenever the user edits the `@` token.
    pub fn on_user_query(&self, query: String) {
        let Ok(mut st) = self.state.lock() else {
            tracing::warn!("file search state is poisoned; query skipped");
            return;
        };
        if query == st.latest_query {
            return;
        }
        let reopening = st.expiry.take();
        st.latest_query = query;

        if st.latest_query.is_empty() {
            if st.complete && st.session.is_some() {
                let state = Arc::downgrade(&self.state);
                let token = st.session_token;
                st.expiry = Some(tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    if let Some(state) = state.upgrade()
                        && let Ok(mut st) = state.lock()
                        && st.session_token == token
                        && st.latest_query.is_empty()
                        && st
                            .expiry
                            .as_ref()
                            .is_some_and(|task| task.id() == tokio::task::id())
                    {
                        st.session.take();
                        st.expiry.take();
                    }
                }));
            } else {
                st.session.take();
            }
            return;
        }

        st.complete = false;
        if let Some(task) = reopening {
            task.abort();
            if let Some(session) = &st.session {
                session.resume_query(&st.latest_query);
                return;
            }
        }
        if st.session.is_none() {
            self.start_session_locked(&mut st);
        }
        if let Some(session) = st.session.as_ref() {
            session.update_query(&st.latest_query);
        }
    }

    fn start_session_locked(&self, st: &mut SearchState) {
        st.session_token = st.session_token.wrapping_add(1);
        let session_token = st.session_token;
        let reporter = Arc::new(TuiSessionReporter {
            state: Arc::downgrade(&self.state),
            app_tx: self.app_tx.clone(),
            session_token,
        });
        let session = file_search::create_session(
            vec![self.search_dir.clone()],
            file_search::FileSearchOptions {
                compute_indices: true,
                ..Default::default()
            },
            reporter,
            /*cancel_flag*/ None,
        );
        match session {
            Ok(session) => st.session = Some(session),
            Err(err) => {
                tracing::warn!("file search session failed to start: {err}");
                st.session = None;
            }
        }
    }
}

struct TuiSessionReporter {
    state: Weak<Mutex<SearchState>>,
    app_tx: AppEventSender,
    session_token: usize,
}

impl TuiSessionReporter {
    fn send_snapshot(&self, snapshot: file_search::FileSearchSnapshot) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Ok(mut st) = state.lock() else {
            tracing::warn!("file search state is poisoned; snapshot skipped");
            return;
        };
        if st.session_token != self.session_token
            || st.latest_query.is_empty()
            || snapshot.query != st.latest_query
        {
            return;
        }
        st.complete = snapshot.walk_complete;
        drop(st);
        self.app_tx.send(AppEvent::FileSearchResult {
            query: snapshot.query,
            matches: snapshot.matches,
        });
    }
}

impl file_search::SessionReporter for TuiSessionReporter {
    fn on_update(&self, snapshot: file_search::FileSearchSnapshot) {
        self.send_snapshot(snapshot);
    }

    fn on_complete(&self) {}
}

#[cfg(test)]
mod tests;
