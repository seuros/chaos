//! Child setup for the single-threaded privileged GULAG worker.
//!
//! This is a low-level primitive, not the public sandbox dispatch path. It
//! does not compile/verify a filesystem policy. It applies the ABI-checked MAC
//! network/process label after attachment, identity dropping and hardening.
//! Keep the owning jail handle until the process tree is to be removed.

use crate::gulag_jail::OwnedJail;
use crate::gulag_mac::PreparedPolicy;
use chaos_ipc::protocol::SocketPolicy;
use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};

/// Identity supplied by the authenticated GULAG launcher, NEVER by an
/// untrusted command/request body. No root command identities are supported.
#[derive(Debug, Clone)]
pub struct CommandIdentity {
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: Vec<libc::gid_t>,
}

impl CommandIdentity {
    pub fn new(uid: libc::uid_t, gid: libc::gid_t, groups: Vec<libc::gid_t>) -> io::Result<Self> {
        if uid == 0
            || uid == u32::MAX
            || gid == u32::MAX
            || groups.len() > 1024
            || groups.contains(&u32::MAX)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid non-root command identity",
            ));
        }
        Ok(Self { uid, gid, groups })
    }

    /// Install the validated supplementary groups, GID and UID in that order.
    ///
    /// # Safety
    /// Call only in the forked child, before exec. A failure may leave its
    /// credentials partially changed; the caller must abort child setup.
    pub(crate) unsafe fn drop_in_child(&self) -> io::Result<()> {
        // The constructor bounds the group count well below c_int::MAX.
        if unsafe {
            libc::setgroups(self.groups.len() as libc::c_int, self.groups.as_ptr()) != 0
                || libc::setresgid(self.gid, self.gid, self.gid) != 0
                || libc::setresuid(self.uid, self.uid, self.uid) != 0
        } {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Consume the command so the parent's temporary attachment authority is
/// closed immediately after spawn, not retained in a reusable Command.
///
/// Must be called in a dedicated single-threaded GULAG worker. This
/// marks all non-stdio parent descriptors CLOEXEC; no unrelated concurrent
/// exec/fork or library users may depend on their previous inheritance flags.
pub fn spawn(
    jail: &OwnedJail,
    command: Command,
    identity: &CommandIdentity,
    cwd: &Path,
    network: SocketPolicy,
) -> io::Result<Child> {
    let policy = PreparedPolicy::new(network)
        .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error.to_string()))?;
    spawn_inner(jail, command, identity, cwd, Some(policy))
}

pub(crate) fn spawn_inner(
    jail: &OwnedJail,
    mut command: Command,
    identity: &CommandIdentity,
    cwd: &Path,
    mut policy: Option<PreparedPolicy>,
) -> io::Result<Child> {
    if !Path::new(command.get_program()).is_absolute() || !cwd.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "jailed executable and cwd must be absolute",
        ));
    }
    let cwd = CString::new(cwd.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let attachment = jail.attachment()?;
    let inherited = inherited_descriptors(attachment.raw_descriptor())?;
    let identity = identity.clone();
    // Do not close std::Command's future exec-error pipe in pre_exec.
    // Instead all inherited authority is CLOEXEC before fork, while the
    // known attachment descriptor is explicitly consumed in trusted setup.
    if unsafe { libc::close_range(3, u32::MAX, libc::CLOSE_RANGE_CLOEXEC as libc::c_int) } != 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        command.pre_exec(move || {
            // Only direct syscalls / raw-errno Results below. All strings,
            // vectors and symbol resolution were prepared before fork.
            // Never join the GULAG worker's process group or controlling terminal.
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            for signal in [
                libc::SIGINT,
                libc::SIGTERM,
                libc::SIGHUP,
                libc::SIGQUIT,
                libc::SIGCHLD,
            ] {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
            }
            // CLOEXEC alone is insufficient: jail attachment refuses open
            // directory descriptors, even when they would close at exec.
            // These numbers were occupied before Command created its error
            // pipe, so closing them cannot close that future pipe.
            for &fd in &inherited {
                if libc::close(fd) != 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::EBADF) {
                        return Err(error);
                    }
                }
            }
            // Drop host identity first: allow.nosuser intentionally prevents
            // relying on root privilege after attachment. The stored root
            // credentials of the scoped descriptor authorize only the attach.
            identity.drop_in_child()?;
            attachment.attach_in_child()?;
            if libc::chdir(cwd.as_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            crate::gulag_exec::apply_procctl_hardening()?;
            if let Some(policy) = policy.as_mut() {
                policy.apply_in_child()?;
            }
            Ok(())
        });
    }
    command.spawn()
}

fn inherited_descriptors(attachment: libc::c_int) -> io::Result<Vec<libc::c_int>> {
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_FILEDESC,
        unsafe { libc::getpid() },
    ];
    for _ in 0..4 {
        let mut size = 0;
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                4,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if size > 16 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "descriptor snapshot too large",
            ));
        }
        // sysctl's size query is a hint, not a reservation. Leave bounded
        // headroom for libc/NSS or test-runner descriptor changes between
        // calls; the returned packed length is still checked by the parser.
        size = size
            .saturating_add(16 * std::mem::size_of::<libc::kinfo_file>())
            .min(16 * 1024 * 1024);
        let mut bytes = vec![0_u8; size];
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                4,
                bytes.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null(),
                0,
            )
        } != 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return Err(error);
        }
        bytes.truncate(size);
        return parse_descriptors(&bytes, attachment);
    }
    Err(io::Error::other("descriptor table changed during snapshot"))
}

fn parse_descriptors(mut bytes: &[u8], attachment: libc::c_int) -> io::Result<Vec<libc::c_int>> {
    let mut descriptors = Vec::new();
    let offset = std::mem::offset_of!(libc::kinfo_file, kf_fd);
    while !bytes.is_empty() {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid descriptor snapshot");
        let len = i32::from_ne_bytes(
            bytes
                .get(..4)
                .ok_or_else(invalid)?
                .try_into()
                .map_err(|_| invalid())?,
        );
        let len = usize::try_from(len).map_err(|_| invalid())?;
        if len < offset + 4 || len > bytes.len() {
            return Err(invalid());
        }
        let fd = i32::from_ne_bytes(
            bytes[offset..offset + 4]
                .try_into()
                .map_err(|_| invalid())?,
        );
        if fd > 2 && fd != attachment {
            descriptors.push(fd);
        }
        bytes = &bytes[len..];
    }
    descriptors.sort_unstable();
    descriptors.dedup();
    Ok(descriptors)
}

#[cfg(test)]
mod tests;
