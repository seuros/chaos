use super::*;

fn vec_str(items: &[&str]) -> Vec<String> {
    items.iter().map(std::string::ToString::to_string).collect()
}

#[test]
fn rm_rf_is_dangerous() {
    assert!(command_might_be_dangerous(&vec_str(&["rm", "-rf", "/"])));
}

#[test]
fn rm_f_is_dangerous() {
    assert!(command_might_be_dangerous(&vec_str(&["rm", "-f", "/"])));
}

#[test]
fn home_matching_uses_the_supplied_directory() {
    let home = Some("/home/test/");
    let quoting = Quoting::default();
    assert!(is_critical_rm_target("/home/test", &quoting, home));
    assert!(!is_critical_rm_target("/home/other", &quoting, home));
    assert!(!is_critical_rm_target("/home/test", &quoting, None));
}

#[test]
fn rm_force_options() {
    for argv in [
        &["rm", "-fr", "build"][..],
        &["rm", "-r", "-f", "x"],
        &["rm", "-Rf", "x"],
        &["rm", "-rfv", "x"],
        &["rm", "--force", "x"],
        &["rm", "--recursive", "--for", "x"],
        &["rm", "x", "-f"],
        &["rm", "-r", "--no-preserve-root", "x"],
        &["/bin/rm", "-f", "x"],
    ] {
        assert!(command_might_be_dangerous(&vec_str(argv)), "{argv:?}");
    }
}

#[test]
fn recursive_targets() {
    for argv in [
        &["rm", "-r", "/"][..],
        &["rm", "-R", "~"],
        &["rm", "-r", "~/"],
        &["rm", "-r", "--", "/usr/"],
        &["rm", "-r", "$HOME"],
        &["rm", "-r", "*"],
        &["rm", "-r", "."],
        &["rm", "-r", "/home/*"],
        &["sudo", "rm", "-fr", "/"],
    ] {
        assert!(command_might_be_dangerous(&vec_str(argv)), "{argv:?}");
    }
}

#[test]
fn shell_invocations() {
    for argv in [
        &["bash", "-lc", "rm -fr ~"][..],
        &["bash", "-lc", "rm -rf $HOME"],
        &["bash", "-lc", "echo $(pwd) && rm -r -f \"$HOME\""],
        &["zsh", "-lc", "cd /tmp; rm -rf /"],
        &["bash", "-lc", "\"rm\" -f x"],
        &["bash", "-lc", "r\\m -rf build"],
        &["bash", "-lc", "rm -r \"$HOME\""],
        &["bash", "-lc", "rm -r '/'"],
        &["bash", "-lc", "rm '-f' '*'"],
        &["bash", "-ec", "rm -f x"],
        &["bash", "-o", "pipefail", "-c", "rm -f x", "label"],
        &["bash", "-lc", "r'm' -f x"],
        &["bash", "-lc", "rm $'-f' x"],
        &["bash", "-c", "--", "rm -f x"],
        &["bash", "--rcfile", "/dev/null", "-c", "rm -f x"],
        &["bash", "-lc", "r\\m -f x <<EOF\nEOF"],
        &["bash", "-lc", "rm -r \"$OUT_DIR\"/*"],
        &["bash", "-lc", "rm -r './'*"],
        &["bash", "-c", "-o", "pipefail", "rm -f x"],
    ] {
        assert!(command_might_be_dangerous(&vec_str(argv)), "{argv:?}");
    }
}

#[test]
fn normalized_targets() {
    for argv in [
        &["rm", "-r", "/./usr"][..],
        &["rm", "-r", "/opt//*/"],
        &["rm", "-r", "?*"],
        &["rm", "-r", ".*"],
        &["rm", "-r", "./"],
        &["rm", "-r", "../"],
        &["rm", "-r", "~/*"],
        &["rm", "-r", "/tmp/../usr"],
        &["rm", "-r", "build/.."],
        &["rm", "-r", "$PWD"],
    ] {
        assert!(command_might_be_dangerous(&vec_str(argv)), "{argv:?}");
    }
}

#[test]
fn interactive_option_precedence() {
    for argv in [
        &["rm", "--interactive=never", "x"][..],
        &["rm", "--interactive=no", "x"],
        &["rm", "--i=none", "x"],
        &["rm", "--interactive=n", "x"],
        &["rm", "-if", "x"],
        &["rm", "-i", "--force", "x"],
        &["rm", "-I", "--interactive=never", "x"],
        &["rm", "-rfi", "/usr"],
    ] {
        assert!(command_might_be_dangerous(&vec_str(argv)), "{argv:?}");
    }

    for argv in [
        &["rm", "--interactive=always", "x"][..],
        &["rm", "-fi", "x"],
        &["rm", "--force", "-I", "x"],
        &["rm", "-f", "--interactive", "x"],
        &["rm", "--interactive=never", "--interactive=once", "x"],
    ] {
        assert!(!command_might_be_dangerous(&vec_str(argv)), "{argv:?}");
    }
}

#[test]
fn ordinary_and_quoted_targets() {
    for argv in [
        &["rm", "x"][..],
        &["bash", "-lc", "rm -r '$HOME'/* '~'/* '*'?"],
        &["bash", "-lc", r#"rm -r '*' '$HOME' "~" "?" \* "\$HOME""#],
        &["rm", "-r", "build"],
        &["bash", "-lc", r#"rm -r './'"*" ./'?' '$'HOME"#],
        &["rm", "-r", "./target/debug"],
        &["rm", "-v", "--", "-f"],
        &["rm", "-ri", "src/old"],
        &["bash", "-lc", "rm -r target && ls"],
        &["rm", "-r", "../build"],
        &["rm", "-r", "~/scratch"],
        &["rm", "-r", ".git-old"],
        &["bash", "script.sh", "-c"],
        &["rm", "-r", ""],
        &["rm", "-r", "${OUT_DIR:?}/*"],
        &["rm", "-r", "$OUT_DIR/cache"],
    ] {
        assert!(!command_might_be_dangerous(&vec_str(argv)), "{argv:?}");
    }
}
