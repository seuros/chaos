//! FreeBSD-specific system fact detection.
//!
//! Gathers information from `sysctl`, `uname`, and the jail subsystem.

use super::sysctl::{sysctl_string, sysctl_u32, sysctl_u64};
use super::{
    SandboxKind, SystemInfo, detect_display_server, detect_hostname, detect_locale,
    detect_os_version, detect_shell, detect_timezone,
};
use std::mem;

/// Only a missing module selects the legacy backend. Leave partial installs,
/// permission errors, disabled modules and ABI/build mismatches to GULAG's
/// strict preflight. This probe is not authorization to execute a command.
pub(super) fn sandbox_kind() -> SandboxKind {
    detect_sandbox(|name| {
        let mut size = 0;
        // SAFETY: the name is terminated; a null output requests only the size.
        let status = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        status != 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound
    })
}

pub(super) fn detect_sandbox(missing: impl Fn(&std::ffi::CStr) -> bool) -> SandboxKind {
    if missing(c"security.mac.gulag.abi_version")
        && missing(c"security.mac.gulag.enabled")
        && missing(c"security.mac.gulag.build_id")
    {
        SandboxKind::Capsicum
    } else {
        SandboxKind::Gulag
    }
}

/// Construct a fully-populated [`SystemInfo`] for this FreeBSD host.
pub(super) fn detect() -> SystemInfo {
    let (in_container, container_type) = detect_jail();

    SystemInfo {
        os: "freebsd".into(),
        os_version: detect_os_version(),
        os_distro: String::new(), // not applicable
        arch: std::env::consts::ARCH.into(),
        hostname: detect_hostname(),

        memory_total: detect_memory_total(),
        memory_available: detect_memory_available(),
        cpu_cores: detect_cpu_cores(),
        cpu_model: detect_cpu_model(),
        uptime_secs: detect_uptime(),
        sandbox_type: SandboxKind::for_platform(),
        in_container,
        container_type,
        shell: detect_shell(),
        display_server: detect_display_server(),
        locale: detect_locale(),
        timezone: detect_timezone(),
        has_network: super::detect_has_network(),
        multiplexer: crate::terminal::multiplexer(),
    }
}

// ── Memory ───────────────────────────────────────────────────────────

fn detect_memory_total() -> u64 {
    sysctl_u64("hw.physmem").unwrap_or(0)
}

fn detect_memory_available() -> u64 {
    // Free + inactive pages
    let page_size = sysctl_u64("hw.pagesize").unwrap_or(4096);
    let free = sysctl_u32("vm.stats.vm.v_free_count").unwrap_or(0) as u64;
    let inactive = sysctl_u32("vm.stats.vm.v_inactive_count").unwrap_or(0) as u64;
    (free + inactive) * page_size
}

// ── CPU ──────────────────────────────────────────────────────────────

fn detect_cpu_cores() -> u32 {
    sysctl_u32("hw.ncpu").unwrap_or(1)
}

fn detect_cpu_model() -> String {
    sysctl_string("hw.model").unwrap_or_else(|| "unknown".into())
}

// ── Uptime ───────────────────────────────────────────────────────────

fn detect_uptime() -> u64 {
    let Some(c_name) = std::ffi::CString::new("kern.boottime").ok() else {
        return 0;
    };
    let mut tv: libc::timeval = unsafe { mem::zeroed() };
    let mut size = mem::size_of::<libc::timeval>();
    let ret = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            &mut tv as *mut libc::timeval as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret == 0 {
        let mut now: libc::timeval = unsafe { mem::zeroed() };
        unsafe { libc::gettimeofday(&mut now, std::ptr::null_mut()) };
        (now.tv_sec - tv.tv_sec).max(0) as u64
    } else {
        0
    }
}

// ── Jail Detection ───────────────────────────────────────────────────

fn detect_jail() -> (bool, String) {
    // security.jail.jailed sysctl is 1 inside a jail
    match sysctl_u32("security.jail.jailed") {
        Some(1) => (true, "jail".into()),
        _ => (false, String::new()),
    }
}
