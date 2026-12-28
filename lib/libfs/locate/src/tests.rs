#![allow(clippy::unwrap_used)]

use super::*;
use crossbeam_channel::{Receiver, Sender, unbounded};
use pretty_assertions::assert_eq;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn invalid_root_fails_the_search_instead_of_returning_partial_results() {
    let dir = create_temp_tree(1);
    let roots = vec![dir.path().to_owned(), dir.path().join("file-0000.txt")];
    assert!(run("file", roots, FileSearchOptions::default(), None).is_err());
}

#[test]
fn tie_breakers_sort_by_path_when_scores_equal() {
    let mut matches = [(90, "zzz"), (100, "c"), (100, "b"), (100, "a"), (90, "aaa")]
        .map(|(score, path)| (score, path.to_owned()));
    let mut top = TopMatches::new(NonZero::new(2).unwrap());
    for (score, path) in &matches {
        top.push(*score, path.as_str());
    }
    matches.sort_by(cmp_by_score_desc_then_path_asc::<(u32, String), _, _>(
        |t| t.0,
        |t| t.1.as_str(),
    ));
    assert_eq!(top.total(), matches.len());
    assert_eq!(matches[..2], [(100, "a".to_owned()), (100, "b".to_owned())]);
    assert_eq!(top.into_sorted().collect::<Vec<_>>(), matches[..2]);
}

#[test]
fn file_name_from_path_uses_basename_and_falls_back_to_full_path() {
    assert_eq!(file_name_from_path("foo/bar.txt"), "bar.txt");
    assert_eq!(file_name_from_path(""), "");
}

#[test]
fn fuzzy_subsequence_ignores_query_whitespace() {
    assert!(fuzzy_subsequence_score("libfs locate", "lib/libfs/locate/src/lib.rs").is_some());
    assert!(fuzzy_subsequence_score("chaos halluacinate", "man/chaos-halluacinate.7.md").is_some());
    assert_eq!(fuzzy_subsequence_score(" \t", "file.rs"), None);
    let query = FuzzyQuery::new("é R");
    let path = "🦀/É_r.rs";
    assert_eq!(query.indices(path).collect::<Vec<_>>(), [2, 4]);
    assert_eq!(query.score(path), Some(69_985));
}

#[test]
fn exact_normalized_path_matches_are_boosted_above_loose_subsequences() {
    let exact = fuzzy_subsequence_score("locate", "lib/libfs/locate/src/lib.rs").unwrap();
    let loose = fuzzy_subsequence_score("locate", "lib/libcontract/traits/README.md").unwrap();

    assert!(exact > loose, "exact={exact}, loose={loose}");
}

#[test]
fn run_matches_space_separated_path_query() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("lib/libfs/locate/src");
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("lib.rs"), "").unwrap();

    let results = run(
        "libfs locate",
        vec![temp.path().to_path_buf()],
        FileSearchOptions::default(),
        None,
    )
    .unwrap();

    assert!(
        results
            .matches
            .iter()
            .any(|file_match| file_match.path.ends_with("lib/libfs/locate/src/lib.rs")),
        "results: {results:?}"
    );
}

#[test]
fn run_counts_each_file_once_and_limits_the_global_top_matches() {
    let first = create_temp_tree(4);
    let second = create_temp_tree(3);
    let results = run(
        "file",
        vec![
            first.path().to_path_buf(),
            second.path().to_path_buf(),
            first.path().to_path_buf(),
        ],
        FileSearchOptions {
            limit: NonZero::new(2).unwrap(),
            compute_indices: true,
            ..Default::default()
        },
        None,
    )
    .unwrap();

    assert_eq!(results.total_match_count, 7);
    assert_eq!(results.matches.len(), 2);
    assert_eq!(results.matches[0].path, Path::new("file-0000.txt"));
    assert_eq!(results.matches[1].path, Path::new("file-0000.txt"));
    assert!(results.matches[0].root < results.matches[1].root);
    assert_eq!(results.matches[0].indices, Some(vec![0, 1, 2, 3]));
}

#[test]
fn run_walks_cross_linked_directories_once() {
    use std::os::unix::fs::symlink;

    const DIRS: usize = 7;
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    for index in 0..DIRS {
        fs::create_dir(dir.join(format!("d{index}"))).unwrap();
        fs::write(dir.join(format!("d{index}/f{index}.txt")), "").unwrap();
    }
    for from in 0..DIRS {
        for to in (0..DIRS).filter(|to| *to != from) {
            symlink(
                dir.join(format!("d{to}")),
                dir.join(format!("d{from}/to{to}")),
            )
            .unwrap();
        }
    }

    let results = run(
        "txt",
        vec![dir.to_path_buf()],
        FileSearchOptions {
            limit: NonZero::new(1000).unwrap(),
            ..Default::default()
        },
        None,
    )
    .unwrap();

    assert_eq!(results.total_match_count, DIRS);
}

#[test]
fn run_filters_exclusions_and_nested_ignore_rules_before_counting() {
    let parent = tempfile::tempdir().unwrap();
    fs::write(parent.path().join(".ignore"), "*\n").unwrap();
    let root = parent.path().join("repo");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join(".git/config"), "metadata").unwrap();
    fs::write(root.join("visible.txt"), "").unwrap();
    fs::write(root.join("excluded.txt"), "").unwrap();
    fs::write(root.join("nested/.gitignore"), "*.txt\n!keep.txt\n").unwrap();
    fs::write(root.join("nested/.ignore"), "*.log\n").unwrap();
    fs::write(root.join("nested/keep.txt"), "").unwrap();
    fs::write(root.join("nested/ignored.txt"), "").unwrap();
    fs::write(root.join("nested/ignored.log"), "").unwrap();

    for (respect_gitignore, expected) in [
        (true, vec!["nested/keep.txt", "visible.txt"]),
        (
            false,
            vec!["nested/ignored.txt", "nested/keep.txt", "visible.txt"],
        ),
    ] {
        let results = run(
            "txt",
            vec![root.clone()],
            FileSearchOptions {
                exclude: vec!["excluded.txt".to_string()],
                respect_gitignore,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let mut paths = results
            .matches
            .iter()
            .map(|m| m.path.to_str().unwrap())
            .collect::<Vec<_>>();
        paths.sort_unstable();
        assert_eq!(paths, expected);
        assert_eq!(results.total_match_count, expected.len());
    }
    let results = run("config", vec![root], FileSearchOptions::default(), None).unwrap();
    assert_eq!(
        results.total_match_count, 0,
        "Git metadata is never indexed"
    );
}

struct RecordingReporter(Sender<Option<FileSearchSnapshot>>);

impl SessionReporter for RecordingReporter {
    fn on_update(&self, snapshot: FileSearchSnapshot) {
        let _ = self.0.send(Some(snapshot));
    }

    fn on_complete(&self) {
        // The test may have dropped the receiver during shutdown.
        let _ = self.0.send(None);
    }
}

struct TestSession {
    session: FileSearchSession,
    updates: Receiver<Option<FileSearchSnapshot>>,
}

impl TestSession {
    fn new(dir: &TempDir, cancel_flag: Option<Arc<AtomicBool>>) -> Self {
        let (tx, updates) = unbounded();
        let session = create_session(
            vec![dir.path().to_owned()],
            FileSearchOptions::default(),
            Arc::new(RecordingReporter(tx)),
            cancel_flag,
        )
        .expect("session");
        Self { session, updates }
    }

    fn query(&self, query: &str) -> Vec<FileSearchSnapshot> {
        self.session.update_query(query);
        self.until_complete()
    }

    fn until_complete(&self) -> Vec<FileSearchSnapshot> {
        std::iter::from_fn(|| {
            self.updates
                .recv_timeout(Duration::from_secs(5))
                .expect("query did not complete")
        })
        .collect()
    }
}

fn create_temp_tree(file_count: usize) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..file_count {
        let path = dir.path().join(format!("file-{i:04}.txt"));
        fs::write(path, format!("contents {i}")).unwrap();
    }
    dir
}

#[test]
fn session_scanned_file_count_is_monotonic_across_queries() {
    let dir = create_temp_tree(3);
    let session = TestSession::new(&dir, None);
    let mut previous = 0;
    for query in ["file-0000", "file-0001"] {
        let updates = session.query(query);
        let last = updates.last().expect("query emitted a snapshot");
        assert!(last.walk_complete);
        assert_eq!(last.scanned_file_count, 3);
        for snapshot in updates {
            assert_eq!(snapshot.query, query);
            assert!(snapshot.scanned_file_count >= previous);
            previous = snapshot.scanned_file_count;
        }
    }
}

mod reopen;

#[test]
fn session_streams_updates_before_walk_complete() {
    let dir = create_temp_tree(600);
    let session = TestSession::new(&dir, None);
    let updates = session.query("file-0");
    assert!(updates.iter().any(|snapshot| !snapshot.walk_complete));
    for update in &updates {
        assert_eq!(update.total_match_count, update.scanned_file_count);
    }
    let last = updates.last().unwrap();
    assert!(last.walk_complete);
    assert_eq!(last.total_match_count, 600);
    let expected = run(
        "file-0",
        vec![dir.path().to_owned()],
        FileSearchOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(last.total_match_count, expected.total_match_count);
    assert_eq!(last.matches, expected.matches);
}

#[test]
fn session_accepts_query_updates_after_walk_complete() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("alpha.txt"), "alpha").unwrap();
    fs::write(dir.path().join("beta.txt"), "beta").unwrap();
    let session = TestSession::new(&dir, None);
    for query in ["alpha", "beta"] {
        let last = session.query(query).pop().unwrap();
        assert!(last.walk_complete);
        assert_eq!(last.total_match_count, 1);
        assert_eq!(last.matches[0].path, PathBuf::from(format!("{query}.txt")));
    }
}

#[test]
fn session_emits_complete_when_query_changes_with_no_matches() {
    let dir = create_temp_tree(2);
    let session = TestSession::new(&dir, None);
    for query in ["asdf", "asdfa"] {
        let last = session.query(query).pop().unwrap();
        assert!(last.walk_complete);
        assert_eq!(last.query, query);
        assert!(last.matches.is_empty());
        assert_eq!(last.total_match_count, 0);
    }
}

#[test]
fn dropping_session_does_not_cancel_siblings_with_shared_cancel_flag() {
    let root_a = tempfile::tempdir().unwrap();
    let root_b = tempfile::tempdir().unwrap();
    fs::write(root_b.path().join("survivor.txt"), "sibling").unwrap();
    let cancel_flag = Arc::new(AtomicBool::new(false));

    let session_a = TestSession::new(&root_a, Some(cancel_flag.clone()));
    let session_b = TestSession::new(&root_b, Some(cancel_flag.clone()));

    drop(session_a);
    assert!(!cancel_flag.load(Ordering::Relaxed));
    let snapshot = session_b.query("survivor").pop().unwrap();
    assert_eq!(snapshot.query, "survivor");
    assert!(snapshot.walk_complete);
    assert_eq!(snapshot.matches.len(), 1);
    assert_eq!(
        snapshot.matches[0].full_path(),
        root_b.path().join("survivor.txt")
    );
}

#[test]
fn session_emits_updates_when_query_changes() {
    let dir = create_temp_tree(200);
    let session = TestSession::new(&dir, None);
    assert_eq!(session.query("file").pop().unwrap().total_match_count, 200);
    let updates = session.query("zzzzzzzzq");
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].total_match_count, 0);
    assert!(updates[0].matches.is_empty());
}

#[test]
fn rapid_edits_finish_on_the_latest_query_and_idle_cancellation_wakes_the_worker() {
    let dir = create_temp_tree(3);
    let cancel = Arc::new(AtomicBool::new(false));
    let session = TestSession::new(&dir, Some(cancel.clone()));
    let queries = ["f", "fi", "file", "file-0002"];
    for query in queries {
        session.session.update_query(query);
    }
    let last = queries
        .iter()
        .flat_map(|_| session.until_complete())
        .last()
        .unwrap();
    assert!(last.walk_complete);
    assert_eq!(last.query, "file-0002");
    assert_eq!(last.total_match_count, 1);
    cancel.store(true, Ordering::Relaxed);
    assert!(session.until_complete().is_empty());
}

#[test]
fn cancel_exits_run() {
    let dir = create_temp_tree(1);
    let cancel_flag = Arc::new(AtomicBool::new(true));
    let search_dir = dir.path().to_path_buf();
    let options = FileSearchOptions {
        compute_indices: false,
        ..Default::default()
    };
    let (tx, rx) = std::sync::mpsc::channel();

    let handle = thread::spawn(move || {
        let result = run("file-", vec![search_dir], options, Some(cancel_flag));
        let _ = tx.send(result);
    });

    let result = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("run should exit after cancellation");
    handle.join().unwrap();

    let results = result.expect("run ok");
    assert_eq!(results.matches, Vec::new());
    assert_eq!(results.total_match_count, 0);
}

/// Regression for #3493: parent rules never apply across the search boundary,
/// and the root's own rules apply with or without a `.git` directory.
#[test]
fn gitignore_uses_search_root_as_boundary_with_or_without_git() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("home");
    let repo = parent.join("repo");
    fs::create_dir_all(repo.join(".vscode")).unwrap();

    fs::write(parent.join(".gitignore"), "*\n!.gitignore\n").unwrap();
    fs::write(
        repo.join(".gitignore"),
        ".vscode/*\n!.vscode/\n!.vscode/settings.json\n!package.json\n",
    )
    .unwrap();
    let package = Path::new("package.json");
    let settings = Path::new(".vscode/settings.json");
    let extensions = Path::new(".vscode/extensions.json");
    for path in [package, settings, extensions] {
        fs::write(repo.join(path), "").unwrap();
    }
    for is_repo in [false, true] {
        if is_repo {
            fs::create_dir(repo.join(".git")).unwrap();
        }
        let results = run(
            "json",
            vec![repo.clone()],
            FileSearchOptions::default(),
            None,
        )
        .unwrap();
        let mut paths: Vec<_> = results.matches.iter().map(|m| m.path.as_path()).collect();
        paths.sort_unstable();
        assert_eq!(paths, [settings, package], "is_repo={is_repo}");
        assert_eq!(results.total_match_count, 2);
        assert!(results.matches.iter().all(|m| m.indices.is_none()));
    }
}
