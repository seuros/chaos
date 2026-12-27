//! GULAG process hardening for the generic exec helper.
//!
//! Capsicum capability mode (`cap_enter()`) is the wrong tool for arbitrary
//! commands — it blocks `open(2)`, `connect(2)`, and `openat(AT_FDCWD)`, which
//! ordinary shell commands rely on.
//!
//! What we *can* do for every child process right now:
//!
//!   1. `procctl(PROC_NO_NEW_PRIVS_CTL)` — prevent setuid/setgid escalation.
//!   2. `procctl(PROC_TRACE_CTL, PROC_TRACE_CTL_DISABLE)` — block ptrace.
//!
//! mac_gulag ABI 1 provides network/process restrictions only. Filesystem
//! restrictions require a private GULAG jail/nullfs connection, otherwise
//! they fail closed. Unsupported policies/modules also fail closed.

use alcatraz_base::error::AlcatrazError;
use alcatraz_base::error::Result;
use chaos_ipc::protocol::SocketPolicy;
use chaos_ipc::protocol::VfsPolicy;
use chaos_parole::sandbox::has_full_disk_read_access;
use chaos_parole::sandbox::has_full_disk_write_access;
use std::path::Path;

/// Apply sandbox policies inside this process before exec.
///
/// Requires successful process hardening (no-new-privs, anti-ptrace).
/// Unsupported policies and unavailable MAC enforcement fail closed.
pub fn apply_sandbox_policy_to_current_thread(
    vfs_policy: &VfsPolicy,
    socket_policy: SocketPolicy,
    allow_network_for_proxy: bool,
    proxy_routed_network: bool,
    sandbox_policy_cwd: &Path,
) -> Result<()> {
    // ── Layer 1: process hardening (always applied) ──────────────────────
    apply_procctl_hardening()?;

    if proxy_routed_network || allow_network_for_proxy {
        return Err(AlcatrazError::UnsupportedOperation(
            "managed network proxy mode is not supported by mac_gulag ABI 1".into(),
        ));
    }

    if has_full_disk_read_access(vfs_policy)
        && has_full_disk_write_access(vfs_policy)
        && !should_restrict_network(socket_policy, false)
    {
        return Ok(());
    }
    crate::gulag_mac::apply(vfs_policy, socket_policy, sandbox_policy_cwd)
}

/// Apply `procctl` process hardening that is safe for arbitrary commands.
///
/// - `PROC_NO_NEW_PRIVS_CTL`: prevents setuid/setgid privilege escalation.
///   Survives `execve()`.
/// - `PROC_TRACE_CTL`: disables `ptrace(2)` attachment to this process.
///   Survives `execve()` with `PROC_TRACE_CTL_DISABLE_EXEC`.
///
/// Use only syscalls and raw OS errors so this also works in `pre_exec`.
pub(crate) fn apply_procctl_hardening() -> std::io::Result<()> {
    // PROC_NO_NEW_PRIVS_CTL — block setuid/setgid escalation
    let mut arg: libc::c_int = libc::PROC_NO_NEW_PRIVS_ENABLE;
    let ret = unsafe {
        libc::procctl(
            libc::P_PID,
            0, // 0 = current process
            libc::PROC_NO_NEW_PRIVS_CTL,
            std::ptr::addr_of_mut!(arg).cast(),
        )
    };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }

    // PROC_TRACE_CTL — block ptrace attachment (survives exec)
    let mut arg: libc::c_int = libc::PROC_TRACE_CTL_DISABLE_EXEC;
    let ret = unsafe {
        libc::procctl(
            libc::P_PID,
            0,
            libc::PROC_TRACE_CTL,
            std::ptr::addr_of_mut!(arg).cast(),
        )
    };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Check if network should be restricted based on policy and proxy settings.
fn should_restrict_network(socket_policy: SocketPolicy, allow_network_for_proxy: bool) -> bool {
    !socket_policy.is_enabled() || allow_network_for_proxy
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests;
