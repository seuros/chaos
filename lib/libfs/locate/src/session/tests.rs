use super::*;

#[test]
fn a_directory_timestamp_in_the_walks_clock_tick_is_ambiguous() {
    let dir = tempfile::tempdir().unwrap();
    let mut walk = start_walk(
        vec![dir.path().to_owned()],
        &FileSearchOptions::default(),
        Stop::default(),
        true,
    )
    .unwrap();
    walk.join().unwrap();

    let modified = dir.path().metadata().unwrap().modified().unwrap();
    // Model a filesystem clock that rounded a change down past the start
    // of the scan, without relying on the host's timestamp precision.
    walk.started = modified + Duration::from_millis(1);
    assert!(!walk.index_current());
    walk.started = modified + Duration::from_secs(2);
    assert!(walk.index_current());
}
