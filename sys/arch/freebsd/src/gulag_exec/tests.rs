use super::*;
use alcatraz_base::prepared_command::SandboxRequest;
use chaos_ipc::protocol::SocketPolicy;

#[test]
fn prepare_command_passes_split_policies_and_optional_proxy_flag() {
    for enforce_managed_network in [false, true] {
        let prepared = crate::prepare_command(SandboxRequest {
            executable: Path::new("/usr/local/bin/alcatraz"),
            command: vec!["/bin/echo".into(), "hello".into()],
            file_system_policy: &VfsPolicy::default(),
            network_policy: SocketPolicy::Restricted,
            sandbox_policy_cwd: Path::new("/tmp"),
            enforce_managed_network,
            network: None,
        })
        .expect("command preparation should succeed");
        assert_eq!(prepared.program, Path::new("/usr/local/bin/alcatraz"));
        assert_eq!(prepared.arg0.as_deref(), Some("alcatraz"));
        assert_eq!(&prepared.args[..2], ["--sandbox-policy-cwd", "/tmp"]);
        assert_eq!(prepared.args[2], "--file-system-sandbox-policy");
        assert_eq!(prepared.args[4], "--network-sandbox-policy");
        let mut tail = &prepared.args[6..];
        if enforce_managed_network {
            assert_eq!(tail[0], "--allow-network-for-proxy");
            tail = &tail[1..];
        }
        assert_eq!(tail, ["--", "/bin/echo", "hello"]);
    }
}

#[test]
fn network_restriction_truth_table() {
    for (network, proxy, restricted) in [
        (SocketPolicy::Enabled, false, false),
        (SocketPolicy::Enabled, true, true),
        (SocketPolicy::Restricted, false, true),
        (SocketPolicy::Restricted, true, true),
    ] {
        assert_eq!(should_restrict_network(network, proxy), restricted);
    }
}

#[test]
fn managed_proxy_mode_is_rejected() {
    let result = apply_sandbox_policy_to_current_thread(
        &VfsPolicy::unrestricted(),
        SocketPolicy::Enabled,
        true,
        true,
        Path::new("/tmp"),
    );
    assert!(result.is_err(), "managed proxy mode must fail closed");
}

#[test]
fn root_access_applies_hardening() {
    let result = apply_sandbox_policy_to_current_thread(
        &VfsPolicy::unrestricted(),
        SocketPolicy::Enabled,
        false,
        false,
        Path::new("/tmp"),
    );
    assert!(
        result.is_ok(),
        "RootAccess should succeed with procctl hardening"
    );
    let mut status = 0;
    assert_eq!(
        unsafe {
            libc::procctl(
                libc::P_PID,
                0,
                libc::PROC_NO_NEW_PRIVS_STATUS,
                std::ptr::addr_of_mut!(status).cast(),
            )
        },
        0
    );
    assert_eq!(status, libc::PROC_NO_NEW_PRIVS_ENABLE);
}
