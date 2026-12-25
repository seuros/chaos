//! FreeBSD process hardening for the generic exec helper.
//!
//! Capsicum capability mode (`cap_enter()`) is the wrong tool for arbitrary
//! commands — it blocks `open(2)`, `connect(2)`, and `openat(AT_FDCWD)`, which
//! every shell command relies on.  Full Capsicum enforcement belongs in
//! controlled code paths (Phase 3: `apply_patch` fork).
//!
//! What we *can* do for every child process right now:
//!
//!   1. `procctl(PROC_NO_NEW_PRIVS_CTL)` — prevent setuid/setgid escalation.
//!   2. `procctl(PROC_TRACE_CTL, PROC_TRACE_CTL_DISABLE)` — block ptrace.
//!
//! Filesystem and network restrictions that require `cap_enter()`, `ipfw`, or
//! jails are currently unsupported for general command execution. When such
//! restrictions are requested, we fail closed and return an explicit error.

use alcatraz_base::error::AlcatrazError;
use alcatraz_base::error::Result;
use chaos_ipc::protocol::SocketPolicy;
use chaos_ipc::protocol::VfsPolicy;
use chaos_parole::sandbox::has_full_disk_read_access;
use chaos_parole::sandbox::has_full_disk_write_access;

/// Apply sandbox policies inside this process before exec.
///
/// Always applies process hardening (no-new-privs, anti-ptrace). Logs
/// warnings for enforcement dimensions that are not yet implemented and then
/// rejects execution to avoid fail-open behavior.
pub fn apply_sandbox_policy_to_current_thread(
    vfs_policy: &VfsPolicy,
    socket_policy: SocketPolicy,
    allow_network_for_proxy: bool,
    proxy_routed_network: bool,
) -> Result<()> {
    // ── Layer 1: process hardening (always applied) ──────────────────────
    apply_procctl_hardening();
    let mut unsupported_restrictions = Vec::new();

    // ── Layer 2: network isolation ───────────────────────────────────────
    if should_restrict_network(socket_policy, allow_network_for_proxy) {
        unsupported_restrictions.push(
            "network isolation requested but ipfw enforcement is not yet implemented on FreeBSD",
        );
    }

    if proxy_routed_network || allow_network_for_proxy {
        unsupported_restrictions
            .push("managed network proxy mode requested but not yet implemented on FreeBSD");
    }

    // ── Layer 3: filesystem confinement ──────────────────────────────────
    if !has_full_disk_write_access(vfs_policy) {
        if !has_full_disk_read_access(vfs_policy) {
            unsupported_restrictions.push(
                "restricted read-only filesystem access requested but jail-based confinement is not yet implemented on FreeBSD",
            );
        } else {
            unsupported_restrictions.push(
                "restricted filesystem write access requested but jail-based confinement is not yet implemented on FreeBSD",
            );
        }
    }

    if unsupported_restrictions.is_empty() {
        return Ok(());
    }

    for message in &unsupported_restrictions {
        eprintln!("alcatraz: warning: {message}");
    }

    Err(AlcatrazError::UnsupportedOperation(format!(
        "requested sandbox restrictions are not enforceable on FreeBSD: {}",
        unsupported_restrictions.join("; ")
    )))
}

/// Apply `procctl` process hardening that is safe for arbitrary commands.
///
/// - `PROC_NO_NEW_PRIVS_CTL`: prevents setuid/setgid privilege escalation.
///   Survives `execve()`.
/// - `PROC_TRACE_CTL`: disables `ptrace(2)` attachment to this process.
///   Survives `execve()` with `PROC_TRACE_CTL_DISABLE_EXEC`.
fn apply_procctl_hardening() {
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
        let err = std::io::Error::last_os_error();
        eprintln!("alcatraz: warning: procctl(PROC_NO_NEW_PRIVS_CTL) failed: {err}");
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
        let err = std::io::Error::last_os_error();
        eprintln!("alcatraz: warning: procctl(PROC_TRACE_CTL) failed: {err}");
    }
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
