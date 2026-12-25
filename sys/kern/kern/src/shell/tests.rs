use super::*;

#[test]
fn runs_bash_in_both_login_modes() {
    let shell = default_user_shell();
    for login in [true, false] {
        let args = shell
            .tool_args("test -n \"$BASH_VERSION\"", Some(login), true)
            .expect("login permitted");
        assert_eq!(args[1], if login { "-lc" } else { "-c" });
        let status = Command::new(&args[0])
            .args(&args[1..])
            .status()
            .expect("run Bash");
        assert!(status.success());
    }
}

#[test]
fn parses_shell_version_banners() {
    assert_eq!(
        parse_shell_version("GNU bash, version 3.2.57(1)-release (arm64-apple-darwin23)\n"),
        Some("3.2.57".to_string())
    );
    assert_eq!(parse_shell_version(""), None);
}
