use super::CargoBinError;
use super::cargo_bin;
use super::target_dir_bin_path;
use std::path::Path;

#[test]
fn resolves_helpers_in_the_same_target_and_profile_across_cargo_layouts() {
    let profile = Path::new("/tmp/custom-target/x86_64-unknown-linux-gnu/ci-test");
    let helper = format!("chaos-test-process{}", std::env::consts::EXE_SUFFIX);
    for test in [
        "build/chaos-pty/1c789a0055a7bc7a/out/process-1c789a0055a7bc7a",
        "deps/process-1c789a0055a7bc7a",
        "process",
    ] {
        assert_eq!(
            target_dir_bin_path(profile.join(test), "chaos-test-process"),
            profile.join(&helper),
            "{test}"
        );
    }
    let other = profile.join("unrelated/pkg/hash/out");
    assert_eq!(
        target_dir_bin_path(other.join("process"), "chaos-test-process"),
        other.join(helper)
    );
}

#[test]
fn missing_binary_fails_fast_with_the_fix() {
    let name = "chaos-which-no-such-binary";
    let error = cargo_bin(name).expect_err("binary must not exist");
    let CargoBinError::NotFound { expected, .. } = &error else {
        panic!("unexpected error: {error}");
    };
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    assert!(expected.ends_with(&file), "{expected:?}");
    let message = error.to_string();
    assert!(message.contains("cargo build --bin chaos-which-no-such-binary"));
    assert!(message.contains("CARGO_BIN_EXE_chaos-which-no-such-binary="));
}
