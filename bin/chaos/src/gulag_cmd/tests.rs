use super::*;

#[test]
fn gulag_commands_parse() {
    for args in [
        &["chaos", "gulag"][..],
        &["chaos", "gulag", "status"],
        &["chaos", "gulag", "status", "--check"],
        &["chaos", "gulag", "launch"],
    ] {
        let argv = args.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>();
        let cli = crate::MultitoolCli::parse_from_argv(&argv).expect("GULAG should parse");
        std::assert_matches!(cli.subcommand, Some(crate::Subcommand::Gulag(_)));
    }
}

#[test]
fn status_accepts_root_permission_overrides() {
    for profile in ["workspace", "readonly"] {
        let setting = format!("default_permissions={profile}");
        let args = ["chaos", "-c", &setting, "gulag", "status"];
        let argv = args.map(std::ffi::OsStr::new);
        let cli = crate::MultitoolCli::parse_from_argv(&argv).expect("status");
        let overrides = cli.config_overrides.parse_overrides().expect("overrides");
        assert_eq!(overrides[0].0, "default_permissions");
        assert_eq!(overrides[0].1.as_str(), Some(profile));
    }
}

#[test]
fn status_requires_both_readable_sysctls_and_an_enabled_matching_abi() {
    for check in [false, true] {
        show_status(Ok(GULAG_ABI), Ok(1), check).expect("matching enabled module");
        for (abi, enabled) in [
            (Ok(GULAG_ABI + 1), Ok(1)),
            (Ok(GULAG_ABI), Ok(0)),
            (Ok(GULAG_ABI), Ok(2)),
            (Err(io::Error::other("missing ABI")), Ok(1)),
            (Ok(GULAG_ABI), Err(io::Error::other("missing enabled"))),
        ] {
            let error = show_status(abi, enabled, check).expect_err("module must not be ready");
            assert_eq!(error.to_string().contains("mac_gulag.ko"), !check);
        }
    }
}

#[test]
fn status_distinguishes_absent_sysctls_from_denied_or_partial_reads() {
    let missing = || Err(io::Error::from_raw_os_error(libc::ENOENT));
    let denied = || Err(io::Error::from_raw_os_error(libc::EACCES));
    for check in [false, true] {
        let report = |abi, enabled| {
            show_status(abi, enabled, check)
                .expect_err("unavailable module")
                .to_string()
        };
        let absent = report(missing(), missing());
        assert!(absent.contains("mac_gulag is not loaded or its sysctls are hidden"));
        assert_eq!(absent.contains("kldstat -m mac_gulag"), !check);
        assert_eq!(absent.contains(ABI_SYSCTL), !check);
        assert_eq!(absent.contains(ENABLED_SYSCTL), !check);
        for denied in [report(denied(), Ok(1)), report(missing(), denied())] {
            assert!(denied.contains("permission denied"));
            assert!(!denied.contains("not loaded"));
        }
        assert!(!report(Ok(GULAG_ABI), missing()).contains("not loaded"));
        assert!(!report(missing(), Ok(1)).contains("not loaded"));
    }
}
