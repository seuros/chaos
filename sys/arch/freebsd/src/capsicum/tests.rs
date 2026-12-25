use super::*;
use chaos_ipc::protocol::SandboxPolicy;
use chaos_ipc::protocol::SocketPolicy;

#[test]
fn network_restrictions_include_managed_proxies() {
    for (policy, proxy, expected) in [
        (SocketPolicy::Restricted, false, true),
        (SocketPolicy::Enabled, true, true),
        (SocketPolicy::Enabled, false, false),
    ] {
        assert_eq!(should_restrict_network(policy, proxy), expected);
    }
}

#[test]
fn unrestricted_policy_succeeds() {
    let result = apply_sandbox_policy_to_current_thread(
        &VfsPolicy::unrestricted(),
        SocketPolicy::Enabled,
        false,
        false,
    );
    assert!(result.is_ok());
}

#[test]
fn unsupported_restrictions_fail_closed() {
    for (name, vfs, socket, proxy) in [
        (
            "read-only",
            VfsPolicy::from(&SandboxPolicy::new_read_only_policy()),
            SocketPolicy::Restricted,
            false,
        ),
        (
            "workspace-write",
            VfsPolicy::from(&SandboxPolicy::new_workspace_write_policy()),
            SocketPolicy::Enabled,
            false,
        ),
        (
            "network-only",
            VfsPolicy::unrestricted(),
            SocketPolicy::Restricted,
            false,
        ),
        (
            "managed proxy",
            VfsPolicy::unrestricted(),
            SocketPolicy::Enabled,
            true,
        ),
    ] {
        assert!(
            apply_sandbox_policy_to_current_thread(&vfs, socket, proxy, proxy).is_err(),
            "{name} restrictions must fail closed"
        );
    }
}
