//! One authenticated, one-shot connection per request. Never retry a submission.
//! Serialize mount transactions: the host-view snapshot must not contain another
//! worker's private fdescfs, nullfs or devfs mounts.
use crate::gulag_channel::Channel;
use crate::gulag_process::CommandIdentity;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const DIRECTORY: &str = "/var/run/gulag";
const SOCKET: &str = "/var/run/gulag/control";
const STATE: &str = "/.gulag-state";
const HELLO: &[u8] = concat!("gulag-v2:", env!("GULAG_BUILD_ID")).as_bytes();
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

pub(crate) fn stopping() -> bool {
    STOP.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests;

fn socket() -> io::Result<(OwnedFd, libc::sockaddr_un)> {
    // SAFETY: socket takes value arguments and returns a fresh descriptor.
    let fd = unsafe { libc::socket(libc::AF_LOCAL, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd was just created, and sockaddr_un is zero-initializable.
    let (fd, mut addr) = unsafe {
        (
            OwnedFd::from_raw_fd(fd),
            std::mem::zeroed::<libc::sockaddr_un>(),
        )
    };
    addr.sun_family = libc::AF_LOCAL as _;
    addr.sun_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + SOCKET.len() + 1) as _;
    for (slot, byte) in addr.sun_path.iter_mut().zip(SOCKET.bytes()) {
        *slot = byte as _;
    }
    Ok((fd, addr))
}

fn timeout(fd: &OwnedFd) -> io::Result<()> {
    let tv = libc::timeval {
        tv_sec: 3,
        tv_usec: 0,
    };
    for option in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
        // SAFETY: tv has the size and layout expected by the socket options.
        if unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                std::ptr::from_ref(&tv).cast(),
                std::mem::size_of_val(&tv) as _,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(crate) fn connect() -> io::Result<Channel> {
    crate::gulag_client::verify_build()?;
    let (fd, addr) = socket()?;
    timeout(&fd)?;
    // SAFETY: addr contains the fixed, terminated local socket name.
    if unsafe {
        libc::connect(
            fd.as_raw_fd(),
            std::ptr::from_ref(&addr).cast(),
            addr.sun_len.into(),
        )
    } != 0
    {
        let error = io::Error::last_os_error();
        let reason = match error.kind() {
            io::ErrorKind::PermissionDenied => {
                "GULAG access denied; check gulag group and log in again"
            }
            io::ErrorKind::WouldBlock => "GULAG supervisor busy",
            _ if Path::new(RECOVERY_FAILED).exists() => {
                "GULAG recovery blocked; inspect retained state"
            }
            _ => "GULAG supervisor disconnected; check service gulag status",
        };
        return Err(io::Error::new(error.kind(), format!("{reason}: {error}")));
    }
    let channel = Channel::from_owned(fd)?;
    channel.require_root_peer()?;
    channel.send(HELLO, &[])?;
    let response = channel
        .receive()
        .map_err(|e| match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => io::Error::new(
                io::ErrorKind::TimedOut,
                "GULAG supervisor busy; handshake timed out",
            ),
            _ => e,
        })?
        .ok_or_else(|| {
            io::Error::other(
                "GULAG service refused handshake; check supervisor build and membership",
            )
        })?;
    if response.bytes != HELLO || !response.descriptors.is_empty() {
        return Err(io::Error::other(
            "incompatible GULAG supervisor build; restart the matching service",
        ));
    }
    Ok(channel)
}

fn identity(peer: &libc::xucred, group: libc::gid_t) -> io::Result<CommandIdentity> {
    // LOCAL_PEERCRED cannot distinguish an exact fit from a truncated list.
    if peer.cr_ngroups as usize == peer.cr_groups.len() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "GULAG cannot verify the full peer group list: LOCAL_PEERCRED is at capacity",
        ));
    }
    let groups = peer
        .cr_groups
        .get(..peer.cr_ngroups as usize)
        .filter(|g| g.contains(&group))
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EPERM))?;
    CommandIdentity::new(peer.cr_uid, groups[0], groups.to_vec())
}

fn serve(fd: OwnedFd, group: libc::gid_t, writable: bool) -> io::Result<()> {
    timeout(&fd)?;
    let channel = Channel::from_owned(fd)?;
    let user = identity(&channel.peer_credentials()?, group)?;
    let hello = channel
        .receive()?
        .ok_or_else(|| io::Error::other("missing handshake"))?;
    if hello.bytes != HELLO || !hello.descriptors.is_empty() {
        channel.send(b"incompatible", &[])?;
        return Err(io::Error::other("invalid GULAG handshake"));
    }
    channel.send(HELLO, &[])?;
    let parent = Path::new(STATE);
    crate::gulag_transport::serve_checked(
        &channel,
        Some(channel.as_fd()),
        Duration::from_secs(2700),
        parent,
        writable,
        |request, stdio| {
            crate::gulag::CommandSession::start_with_stdio(request, &user, parent, Some(stdio))
        },
    )?;
    Ok(())
}

const RECOVERY_FAILED: &str = "/var/run/gulag/recovery-failed";

fn recover_service() -> io::Result<()> {
    if let Err(error) = recover(Path::new(STATE)) {
        fs::write(RECOVERY_FAILED, b"inspect service logs before restarting\n")?;
        return Err(error);
    }
    match fs::remove_file(RECOVERY_FAILED) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// A dying prison can hold the root vnode after its last process exits.
fn recovery_waits() -> impl Iterator<Item = Duration> {
    [10, 40, 160, 640]
        .into_iter()
        .chain(std::iter::repeat_n(1000, 119))
        .map(Duration::from_millis)
}

fn recover(parent: &Path) -> io::Result<()> {
    // Share the wait budget across all journals, not per mount or per jail.
    let mut waits = recovery_waits();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        if !entry.file_type()?.is_dir()
            || !name
                .to_str()
                .and_then(|n| n.strip_prefix("chaos-jail-"))
                .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(io::Error::other(
                "unrecognized GULAG state; administrator review required",
            ));
        }
        let path = entry.path();
        retry_busy(
            || crate::gulag_mount::ScopedMounts::recover(&path),
            &mut waits,
            |delay| {
                std::thread::sleep(delay);
                !stopping()
            },
        )?;
    }
    Ok(())
}

fn retry_busy(
    mut cleanup: impl FnMut() -> io::Result<()>,
    waits: &mut impl Iterator<Item = Duration>,
    mut wait: impl FnMut(Duration) -> bool,
) -> io::Result<()> {
    loop {
        match cleanup() {
            Err(error) if error.raw_os_error() == Some(libc::EBUSY) => {
                if stopping() || !waits.next().is_some_and(&mut wait) {
                    return Err(error);
                }
            }
            result => return result,
        }
    }
}

fn listen(writable: bool) -> io::Result<()> {
    // SAFETY: single-threaded daemon, no concurrent NSS calls.
    let group = unsafe {
        if libc::geteuid() != 0 {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        libc::umask(0o077);
        let record = libc::getgrnam(c"gulag".as_ptr());
        if record.is_null() {
            return Err(io::Error::other("missing gulag group"));
        }
        (*record).gr_gid
    };
    for directory in [DIRECTORY, STATE] {
        crate::gulag_jail::validate_root_ancestry(Path::new(directory))?;
    }
    let lock = File::create(format!("{DIRECTORY}/lock"))?;
    lock.try_lock()?;
    // SAFETY: the daemon is single threaded. The handler only stores an
    // atomic flag; caught signals revert to their default action on exec.
    if unsafe { libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t) }
        == libc::SIG_ERR
    {
        return Err(io::Error::last_os_error());
    }
    recover_service()?;
    crate::gulag_client::verify_build()?;
    match fs::symlink_metadata(SOCKET) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(SOCKET)?,
        Ok(_) => return Err(io::Error::other("unexpected file at GULAG socket path")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    let (listener, addr) = socket()?;
    // SAFETY: addr is a bounded AF_LOCAL address, listener remains owned here.
    if unsafe {
        libc::bind(
            listener.as_raw_fd(),
            std::ptr::from_ref(&addr).cast(),
            addr.sun_len.into(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    std::os::unix::fs::chown(SOCKET, Some(0), Some(group))?;
    fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o660))?;
    // SAFETY: listener is a bound sequence-packet socket.
    if unsafe { libc::listen(listener.as_raw_fd(), 16) } != 0 {
        return Err(io::Error::last_os_error());
    }
    while !stopping() {
        let mut event = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized descriptor; bounded wait also covers
        // SIGTERM arriving immediately before poll.
        let ready = unsafe { libc::poll(&mut event, 1, 200) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 || stopping() {
            continue;
        }
        // SAFETY: no peer address requested. Credentials come from LOCAL_PEERCRED.
        let fd = unsafe {
            libc::accept4(
                listener.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: accept4 returned a unique descriptor.
        if let Err(e) = serve(unsafe { OwnedFd::from_raw_fd(fd) }, group, writable) {
            eprintln!("GULAG request rejected: {e}");
        }
        recover_service()?;
    }
    fs::remove_file(SOCKET)
}

pub(crate) fn run(args: &[std::ffi::OsString]) -> ! {
    let writable = match args {
        [_] => false,
        [_, flag] if flag == "--experimental-workspace" => true,
        _ => std::process::exit(64),
    };
    match listen(writable) {
        Ok(()) => std::process::exit(0),
        Err(error) => {
            eprintln!("GULAG service unavailable: {error}");
            std::process::exit(1)
        }
    }
}
