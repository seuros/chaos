#![expect(clippy::expect_used)]

use chaos_realpath::AbsolutePathBuf;
use regex_lite::Regex;
use std::path::PathBuf;

pub mod responses;

#[track_caller]
pub fn assert_regex_match<'s>(pattern: &str, actual: &'s str) -> regex_lite::Captures<'s> {
    let regex = Regex::new(pattern).unwrap_or_else(|err| {
        panic!("failed to compile regex {pattern:?}: {err}");
    });
    regex
        .captures(actual)
        .unwrap_or_else(|| panic!("regex {pattern:?} did not match {actual:?}"))
}

pub fn test_path_buf(unix_path: &str) -> PathBuf {
    PathBuf::from(unix_path)
}

pub fn test_absolute_path(unix_path: &str) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path(test_path_buf(unix_path))
        .expect("test path should be absolute")
}
