use super::TestSession;

#[test]
fn reopening_checks_even_previously_empty_directories() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let session = TestSession::new(&dir, None);
    assert_eq!(session.query("main").last().unwrap().total_match_count, 0);
    let file = nested.join("main.rs");
    std::fs::write(&file, []).unwrap();
    session.session.resume_query("main");
    assert_eq!(
        session.until_complete().last().unwrap().total_match_count,
        1
    );
    std::fs::remove_file(file).unwrap();
    session.session.resume_query("main");
    assert_eq!(
        session.until_complete().last().unwrap().total_match_count,
        0
    );
}
