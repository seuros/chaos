//! Early bootstrap capture and explicit inheritance for sandbox helpers only.
//! Capture must run before the harness creates any threads or subprocesses.

use crate::gulag_channel::Channel;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::OnceLock;

/// Select the privileged launcher instead of the normal `alcatraz` command path.
pub const LAUNCH_FLAG: &str = "--gulag-launch";
pub const CONTROL_ENV: &str = "CHAOS_GULAG_CONTROL_FD";
static CONTROL: OnceLock<Channel> = OnceLock::new();

pub const BUILD_ID: &str = env!("GULAG_BUILD_ID");

fn text(name: &std::ffi::CStr) -> io::Result<Vec<u8>> {
    let mut value = vec![0_u8; 2048];
    let mut size = value.len();
    // SAFETY: name is terminated and size bounds the writable byte buffer.
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        let error = io::Error::last_os_error();
        return Err(io::Error::new(
            error.kind(),
            format!("cannot verify {name:?}: {error}; check loaded mac_gulag build"),
        ));
    }
    value.truncate(size);
    if value.pop() != Some(0) || value.is_empty() || value.contains(&0) {
        return Err(io::Error::other("invalid GULAG build identity"));
    }
    Ok(value)
}

/// Match the loaded module, not the (possibly upgraded) file on disk.
pub fn verify_build() -> io::Result<()> {
    if text(c"security.mac.gulag.build_id")? != BUILD_ID.as_bytes() {
        return Err(io::Error::other(
            "GULAG client/module build mismatch; restart with matching artifacts",
        ));
    }
    if text(c"security.mac.gulag.kernel_build")? != text(c"kern.version")? {
        return Err(io::Error::other(
            "GULAG module targets a different kernel build; reboot into the matching set",
        ));
    }
    Ok(())
}

/// Probe the actual requested policy, without starting a target or mounting a view.
pub fn preflight(
    filesystem: &chaos_ipc::protocol::VfsPolicy,
    network: chaos_ipc::protocol::SocketPolicy,
    cwd: &std::path::Path,
    proxy: bool,
) -> io::Result<&'static str> {
    if proxy {
        return Err(io::Error::other(
            "GULAG does not support managed proxy networking",
        ));
    }
    let plan = crate::gulag_plan::compile(filesystem, network, cwd)
        .map_err(|e| io::Error::other(e.to_string()))?;
    if !plan.requires_jail() {
        if !network.is_enabled() {
            crate::gulag_mac::PreparedPolicy::new(network)
                .map_err(|e| io::Error::other(e.to_string()))?;
        }
        return Ok("filesystem unrestricted; no jail requested");
    }
    verify_build()?;
    if let Some(channel) = CONTROL.get() {
        crate::gulag_transport::probe(channel, filesystem, network, cwd)?;
        return Ok("private launcher; jail prerequisites checked");
    }
    let channel = crate::gulag_service::connect()?;
    crate::gulag_transport::probe(&channel, filesystem, network, cwd)?;
    Ok("rc.d supervisor; jail prerequisites checked")
}

/// # Safety
/// Must run at process startup before any concurrent environment access,
/// fork/exec, or FD-table mutation. An inherited control FD is uniquely owned.
pub unsafe fn initialize() -> io::Result<()> {
    let Some(value) = std::env::var_os(CONTROL_ENV) else {
        return Ok(());
    };
    if CONTROL.get().is_some() {
        return Err(io::Error::other("GULAG already initialized"));
    }
    // SAFETY: the caller guarantees single-threaded startup.
    unsafe {
        std::env::remove_var(CONTROL_ENV);
    }
    let channel = take(value)?;
    CONTROL
        .set(channel)
        .map_err(|_| io::Error::other("GULAG already initialized"))
}

fn take(value: std::ffi::OsString) -> io::Result<Channel> {
    let fd: RawFd = value
        .to_str()
        .and_then(|value| value.parse().ok())
        .filter(|fd| *fd > 2)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid control descriptor"))?;
    // SAFETY: F_GETFD only inspects the numeric descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: F_GETFD succeeded; startup excludes concurrent FD changes.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: startup transferred sole ownership of this open descriptor.
    let channel = Channel::from_owned(unsafe { OwnedFd::from_raw_fd(fd) })?;
    channel.require_root_peer()?;
    Ok(channel)
}

pub(crate) fn prepared_environment() -> Option<String> {
    CONTROL
        .get()
        .map(|channel| channel.as_fd().as_raw_fd().to_string())
}

/// Called by actual spawn sites, not by arbitrary target requests. Returns
/// only a process-owned initialized capability, never an FD chosen by env text.
pub fn inherited_fd(arg0: Option<&str>, value: Option<&str>) -> io::Result<Option<RawFd>> {
    if arg0 != Some("alcatraz") || value.is_none() {
        return Ok(None);
    }
    let channel = CONTROL.get().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "no initialized GULAG bootstrap",
        )
    })?;
    let fd = channel.as_fd().as_raw_fd();
    if value != Some(fd.to_string().as_str()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "GULAG descriptor substitution refused",
        ));
    }
    Ok(Some(fd))
}

/// Wire the authenticated helper capability into a standard Command. Only the
/// forked child clears CLOEXEC; the harness's owned descriptor stays protected.
/// Pipe/PTY backends that accept an explicit inherited-FD list use inherited_fd.
pub fn inherit_for_helper(
    command: &mut Command,
    arg0: Option<&str>,
    value: Option<&str>,
) -> io::Result<()> {
    if let Some(fd) = inherited_fd(arg0, value)? {
        // SAFETY: only async-signal-safe fcntl calls affect the child copy.
        unsafe {
            command.pre_exec(move || {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    Ok(())
}

/// # Safety
/// Single-threaded helper only; the environment names a uniquely inherited FD.
pub(crate) unsafe fn take_helper_channel() -> io::Result<Option<Channel>> {
    let Some(value) = std::env::var_os(CONTROL_ENV) else {
        return Ok(None);
    };
    // SAFETY: the helper is still single-threaded as required above.
    unsafe {
        std::env::remove_var(CONTROL_ENV);
    }
    take(value).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_cannot_select_an_unowned_descriptor_for_a_target() {
        assert_eq!(inherited_fd(Some("/bin/sh"), Some("3")).unwrap(), None);
        assert_eq!(inherited_fd(None, Some("3")).unwrap(), None);
        assert_eq!(inherited_fd(Some("alcatraz"), None).unwrap(), None);
        // No default test installs a process-global root capability.
        assert!(inherited_fd(Some("alcatraz"), Some("3")).is_err());
        let mut command = Command::new("/bin/sh");
        assert!(inherit_for_helper(&mut command, None, Some("3")).is_ok());
        assert!(inherit_for_helper(&mut command, Some("alcatraz"), Some("3")).is_err());
        assert!(take("0".into()).is_err());
        assert!(take("-1".into()).is_err());
        assert!(take("not-an-fd".into()).is_err());
    }
}
