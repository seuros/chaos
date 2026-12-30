use crate::FileMatch;
use crate::FileSearchOptions;
use crate::FileSearchResults;
use crate::FileSearchSnapshot;
use crate::FuzzyQuery;
use crate::SessionReporter;
use crate::TopMatches;
use crate::VisitedDirs;
use crossbeam_channel::{
    Receiver, RecvTimeoutError, Sender, bounded, never, select_biased, tick, unbounded,
};
use ignore::overrides::OverrideBuilder;
use ignore::{WalkBuilder, WalkState};
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

#[cfg(test)]
mod tests;

const FILE_QUEUE_SIZE: usize = 1024;
const INDEX_BATCH: usize = 256;
const CANCEL_INTERVAL: Duration = Duration::from_millis(10);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(33);

struct Query {
    text: String,
    validate: bool,
}

pub struct FileSearchSession {
    queries: Sender<Query>,
    shutdown: Arc<AtomicBool>,
}

impl FileSearchSession {
    /// Change the query without restarting the walk.
    pub fn update_query(&self, pattern_text: &str) {
        // A disconnected worker has already stopped.
        let _ = self.queries.send(Query {
            text: pattern_text.to_owned(),
            validate: false,
        });
    }

    /// Recheck the completed index after an idle period before scoring again.
    pub fn resume_query(&self, pattern_text: &str) {
        // A disconnected worker has already stopped.
        let _ = self.queries.send(Query {
            text: pattern_text.to_owned(),
            validate: true,
        });
    }
}

impl Drop for FileSearchSession {
    fn drop(&mut self) {
        // Interrupt an in-flight search. Dropping `queries` wakes an idle worker.
        self.shutdown.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Default)]
struct Stop {
    cancelled: Option<Arc<AtomicBool>>,
    shutdown: Arc<AtomicBool>,
}

impl Stop {
    fn requested(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
            || self
                .cancelled
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
}

// The roots are sorted, so the index breaks path ties in root order without
// storing another copy of the root for every file.
type IndexedFile = (PathBuf, usize);

/// Rank paths as they arrive. Unlike a session, a one-shot search doesn't
/// need to keep an index for later queries or publish intermediate snapshots.
pub fn run(
    pattern_text: &str,
    roots: Vec<PathBuf>,
    options: FileSearchOptions,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> anyhow::Result<FileSearchResults> {
    let mut walk = start_walk(
        roots,
        &options,
        Stop {
            cancelled: cancel_flag,
            ..Stop::default()
        },
        false,
    )?;
    let mut search = Search::new(pattern_text, options.limit);
    // An external cancellation flag must also interrupt a walk stalled on I/O.
    while !walk.stop.requested() {
        match walk.incoming.recv_timeout(CANCEL_INTERVAL) {
            Ok(file) => search.add(&file),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if walk.stop.requested() {
        return Ok(FileSearchResults::default());
    }
    walk.join()?;
    Ok(search.results(&walk, &options))
}

pub fn create_session(
    search_directories: Vec<PathBuf>,
    options: FileSearchOptions,
    reporter: Arc<dyn SessionReporter>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> anyhow::Result<FileSearchSession> {
    let walk = start_walk(
        search_directories,
        &options,
        Stop {
            cancelled: cancel_flag,
            ..Stop::default()
        },
        true,
    )?;
    let (queries, query_rx) = unbounded();
    let session = FileSearchSession {
        queries,
        shutdown: walk.stop.shutdown.clone(),
    };
    thread::Builder::new().spawn(move || walk.serve(query_rx, &options, reporter.as_ref()))?;
    Ok(session)
}

struct FileWalk {
    roots: Vec<PathBuf>,
    incoming: Receiver<IndexedFile>,
    walkers: Vec<thread::JoinHandle<()>>,
    stop: Stop,
    started: SystemTime,
    watched: Arc<Mutex<Vec<PathBuf>>>,
}

fn start_walk(
    mut roots: Vec<PathBuf>,
    options: &FileSearchOptions,
    stop: Stop,
    reusable: bool,
) -> anyhow::Result<FileWalk> {
    let started = SystemTime::now();
    let watched = Arc::new(Mutex::new(Vec::new()));
    if roots.is_empty() {
        anyhow::bail!("at least one search directory is required");
    }
    roots.sort();
    roots.dedup();
    // Validate every root and exclusion before starting any background work.
    let builders = roots
        .iter()
        .map(|root| walker(root, options))
        .collect::<anyhow::Result<Vec<_>>>()?;

    let (files, incoming) = bounded(FILE_QUEUE_SIZE);
    let mut walkers = Vec::with_capacity(builders.len());
    for (id, builder) in builders.into_iter().enumerate() {
        let root = roots[id].clone();
        let stop = stop.clone();
        let files = files.clone();
        let watched = watched.clone();
        walkers.push(thread::Builder::new().spawn(move || {
            builder.build_parallel().run(|| {
                Box::new(|entry| {
                    if stop.requested() {
                        return WalkState::Quit;
                    }
                    let Ok(entry) = entry else {
                        return WalkState::Continue;
                    };
                    if reusable
                        && (entry.file_type().is_some_and(|ft| ft.is_dir())
                            || entry.file_name() == ".gitignore"
                            || entry.file_name() == ".ignore")
                        && let Ok(mut paths) = watched.lock()
                    {
                        paths.push(entry.path().to_owned());
                    }
                    if entry.file_type().is_some_and(|ft| ft.is_file())
                        && let Ok(path) = entry.path().strip_prefix(&root)
                        && path.to_str().is_some()
                        && files.send((path.to_owned(), id)).is_err()
                    {
                        return WalkState::Quit;
                    }
                    WalkState::Continue
                })
            });
        })?);
    }
    Ok(FileWalk {
        roots,
        incoming,
        walkers,
        stop,
        started,
        watched,
    })
}

fn walker(root: &Path, options: &FileSearchOptions) -> anyhow::Result<WalkBuilder> {
    if !std::fs::metadata(root)?.is_dir() {
        anyhow::bail!("search root must be a directory: {}", root.display());
    }
    let visited = VisitedDirs::default();
    let mut builder = WalkBuilder::new(root);
    builder
        .threads(options.threads.get())
        .hidden(!options.include_hidden)
        .follow_links(true)
        .same_file_system(true)
        // The explicit root is the boundary, even outside a Git repository.
        .git_ignore(options.respect_gitignore)
        .git_global(options.respect_gitignore)
        .git_exclude(options.respect_gitignore)
        .ignore(options.respect_gitignore)
        .require_git(false)
        .parents(false)
        .filter_entry(move |entry| entry.file_name() != ".git" && visited.first_visit(entry));
    if !options.exclude.is_empty() {
        let mut overrides = OverrideBuilder::new(root);
        for exclude in &options.exclude {
            overrides.add(&format!("!{exclude}"))?;
        }
        builder.overrides(overrides.build()?);
    }
    Ok(builder)
}

struct Search {
    query: FuzzyQuery,
    scanned: usize,
    matches: TopMatches<IndexedFile>,
}

impl Search {
    fn new(text: &str, limit: NonZero<usize>) -> Self {
        Self {
            query: FuzzyQuery::new(text),
            scanned: 0,
            matches: TopMatches::new(limit),
        }
    }

    fn add(&mut self, file: &IndexedFile) {
        self.scanned += 1;
        if let Some(score) = self.query.score(&file.0.to_string_lossy()) {
            self.matches.push(score, file);
        }
    }

    fn results(&mut self, walk: &FileWalk, options: &FileSearchOptions) -> FileSearchResults {
        // Partial updates need a sorted copy; the final update can consume the heap.
        let matches = if walk.walkers.is_empty() {
            std::mem::replace(&mut self.matches, TopMatches::new(options.limit))
        } else {
            self.matches.clone()
        };
        let total_match_count = matches.total();
        let matches = matches
            .into_sorted()
            .map(|(score, (path, id))| FileMatch {
                score,
                indices: options
                    .compute_indices
                    .then(|| self.query.indices(&path.to_string_lossy()).collect()),
                path,
                root: walk.roots[id].clone(),
            })
            .collect();
        FileSearchResults {
            matches,
            total_match_count,
        }
    }
}

impl FileWalk {
    // A panicking walker also drops its sender. Don't mark partial results
    // complete unless all walkers finished successfully.
    fn join(&mut self) -> anyhow::Result<()> {
        for walker in self.walkers.drain(..) {
            walker
                .join()
                .map_err(|_| anyhow::anyhow!("file search walker panicked"))?;
        }
        Ok(())
    }

    fn serve(
        mut self,
        queries: Receiver<Query>,
        options: &FileSearchOptions,
        reporter: &dyn SessionReporter,
    ) {
        let mut files = Vec::new();
        let mut active: Option<(String, Search)> = None;
        let mut pending = 0;
        let interval = if self.stop.cancelled.is_some() {
            CANCEL_INTERVAL
        } else {
            PROGRESS_INTERVAL
        };
        let mut progress = tick(interval);
        let mut validate = false;
        'session: while !self.stop.requested() {
            select_biased! {
                recv(queries) -> query => {
                    let Ok(query) = query else { break };
                    validate |= query.validate;
                    // Superseded queries still get their completion callback, but
                    // only the most recent one needs to score the index.
                    pending += 1;
                    if !queries.is_empty() {
                        continue;
                    }
                    if std::mem::take(&mut validate)
                        && self.walkers.is_empty()
                        && !self.index_current()
                    {
                        files.clear();
                        let Ok(walk) =
                            start_walk(self.roots.clone(), options, self.stop.clone(), true)
                        else {
                            reporter.on_update(FileSearchSnapshot {
                                query: query.text,
                                walk_complete: true,
                                ..Default::default()
                            });
                            for _ in 0..std::mem::take(&mut pending) { reporter.on_complete(); }
                            continue;
                        };
                        self = walk;
                        progress = tick(interval);
                    }
                    let text = query.text;
                    let search = Search::new(&text, options.limit);
                    active = Some((text, search));
                }
                recv(progress) -> _ => {
                    if active.as_ref().is_none_or(|(_, s)| s.scanned == files.len()) {
                        continue;
                    }
                }
                recv(self.incoming) -> file => {
                    if let Ok(file) = file {
                        files.push(file);
                        files.extend(self.incoming.try_iter().take(INDEX_BATCH - 1));
                        // Show the first batch promptly, then throttle partial updates.
                        if files.len() < INDEX_BATCH
                            || active.as_ref().is_none_or(|(_, s)| s.scanned != 0)
                        {
                            continue;
                        }
                    } else {
                        // All walkers have dropped their senders and the queue is drained.
                        if self.join().is_err() || self.stop.requested() {
                            break;
                        }
                        self.incoming = never();
                        if self.stop.cancelled.is_none() {
                            progress = never();
                        }
                    }
                }
            }
            let Some((text, search)) = &mut active else {
                continue;
            };
            // Only a new query revisits the prefix already scored on previous ticks.
            for batch in files[search.scanned..].chunks(INDEX_BATCH) {
                if self.stop.requested() {
                    break 'session;
                }
                if !queries.is_empty() {
                    continue 'session;
                }
                for file in batch {
                    search.add(file);
                }
            }
            let walk_complete = self.walkers.is_empty();
            let results = search.results(&self, options);
            reporter.on_update(FileSearchSnapshot {
                query: text.clone(),
                matches: results.matches,
                total_match_count: results.total_match_count,
                scanned_file_count: files.len(),
                walk_complete,
            });
            if walk_complete {
                active = None;
                for _ in 0..std::mem::take(&mut pending) {
                    reporter.on_complete();
                }
            }
        }
        for _ in 0..(pending + queries.len()).max(1) {
            reporter.on_complete();
        }
    }

    // Directory timestamps cover additions, removals and renames, even in
    // previously empty directories. Ignore files can also change in place.
    fn index_current(&self) -> bool {
        // Filesystem mtimes can round down to a coarser tick than SystemTime.
        // A change during or after the walk can therefore appear to predate
        // it. Only reuse timestamps more than a full second older than the scan.
        let cutoff = self.started - Duration::from_secs(1);
        self.watched.lock().is_ok_and(|paths| {
            !paths.is_empty()
                && paths.iter().all(|path| {
                    !self.stop.requested()
                        && path
                            .metadata()
                            .and_then(|m| m.modified())
                            .is_ok_and(|t| t < cutoff)
                })
        })
    }
}
