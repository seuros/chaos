extern crate usage as usage_rs;

use serde::Serialize;
use std::collections::HashSet;
use std::num::NonZero;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use tokio::process::Command;

mod cli;
mod ranking;
mod session;

pub use cli::Cli;
pub use ranking::{FuzzyQuery, TopMatches, file_name_from_path, fuzzy_subsequence_score};
pub use session::{FileSearchSession, create_session, run};

/// Directories a link-following walk has entered. The walker only refuses a
/// link back to an ancestor, so a tree of cross-links is otherwise walked once
/// per path that reaches each directory.
#[derive(Debug, Default)]
pub struct VisitedDirs(Mutex<HashSet<(u64, u64)>>);

impl VisitedDirs {
    pub fn first_visit(&self, entry: &ignore::DirEntry) -> bool {
        if !entry.file_type().is_some_and(|kind| kind.is_dir()) {
            return true;
        }
        let Ok(metadata) = entry.metadata() else {
            return true;
        };
        self.0
            .lock()
            .map(|mut seen| seen.insert((metadata.dev(), metadata.ino())))
            .unwrap_or(true)
    }
}

/// A single match result returned from the search.
///
/// * `score` – Local fuzzy relevance score (higher is better).
/// * `path`  – Path to the matched file (relative to the search directory).
/// * `indices` – Matched character offsets in ascending order, only when
///   [`FileSearchOptions::compute_indices`] is enabled.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileMatch {
    pub score: u32,
    pub path: PathBuf,
    pub root: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indices: Option<Vec<u32>>, // Sorted & deduplicated when present
}

impl FileMatch {
    pub fn full_path(&self) -> PathBuf {
        self.root.join(&self.path)
    }
}

#[derive(Debug, Default)]
pub struct FileSearchResults {
    pub matches: Vec<FileMatch>,
    pub total_match_count: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, Default)]
pub struct FileSearchSnapshot {
    pub query: String,
    pub matches: Vec<FileMatch>,
    pub total_match_count: usize,
    pub scanned_file_count: usize,
    pub walk_complete: bool,
}

#[derive(Debug, Clone)]
pub struct FileSearchOptions {
    pub limit: NonZero<usize>,
    pub exclude: Vec<String>,
    pub threads: NonZero<usize>,
    pub compute_indices: bool,
    /// Whether hidden files and directories should be searched.
    pub include_hidden: bool,
    /// Toggle ignore-file processing in the walker.
    ///
    /// When enabled, ignore files below the search root are honored. Parent
    /// ignore files are never scanned because locate treats each explicit
    /// search root as its boundary. When disabled, the walker turns off
    /// `.gitignore`, git-global/exclude rules, and `.ignore`.
    pub respect_gitignore: bool,
}

impl Default for FileSearchOptions {
    fn default() -> Self {
        Self {
            limit: const { NonZero::new(20).expect("nonzero match limit") },
            exclude: Vec::new(),
            threads: const { NonZero::new(2).expect("nonzero thread count") },
            compute_indices: false,
            include_hidden: true,
            respect_gitignore: true,
        }
    }
}

pub trait SessionReporter: Send + Sync + 'static {
    /// Called when the debounced top-N changes.
    fn on_update(&self, snapshot: &FileSearchSnapshot);

    /// Called when the session becomes idle or is cancelled, at least once per
    /// `update_query` even when several edits share a single result.
    fn on_complete(&self);
}

pub trait Reporter {
    fn report_match(&self, file_match: &FileMatch);
    fn warn_matches_truncated(&self, total_match_count: usize, shown_match_count: usize);
    fn warn_no_search_pattern(&self, search_directory: &Path);
}

pub async fn run_main<T: Reporter>(
    Cli {
        pattern,
        limit,
        cwd,
        compute_indices,
        json: _,
        exclude,
        threads,
    }: Cli,
    reporter: T,
) -> anyhow::Result<()> {
    let search_directory = match cwd {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };
    let pattern_text = match pattern {
        Some(pattern) => pattern,
        None => {
            reporter.warn_no_search_pattern(&search_directory);
            Command::new("ls")
                .arg("-al")
                .current_dir(search_directory)
                .stdout(std::process::Stdio::inherit())
                .stderr(std::process::Stdio::inherit())
                .status()
                .await?;
            return Ok(());
        }
    };

    let FileSearchResults {
        total_match_count,
        matches,
    } = run(
        &pattern_text,
        vec![search_directory],
        FileSearchOptions {
            limit,
            exclude,
            threads,
            compute_indices,
            include_hidden: true,
            respect_gitignore: true,
        },
        /*cancel_flag*/ None,
    )?;
    let match_count = matches.len();
    let matches_truncated = total_match_count > match_count;

    for file_match in matches {
        reporter.report_match(&file_match);
    }
    if matches_truncated {
        reporter.warn_matches_truncated(total_match_count, match_count);
    }

    Ok(())
}

/// Returns a comparator closure suitable for `slice.sort_by(...)` that orders
/// items by descending score and then ascending path using the provided accessors.
pub fn cmp_by_score_desc_then_path_asc<T, FScore, FPath>(
    score_of: FScore,
    path_of: FPath,
) -> impl FnMut(&T, &T) -> std::cmp::Ordering
where
    FScore: Fn(&T) -> u32,
    FPath: Fn(&T) -> &str,
{
    move |a, b| {
        score_of(b)
            .cmp(&score_of(a))
            .then_with(|| path_of(a).cmp(path_of(b)))
    }
}

#[cfg(test)]
mod tests;
