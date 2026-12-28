pub(super) use super::table::snapshot;
use super::table::stat_file;
use super::{MountId, MountRecord, devices, journal, rollback};
use crate::gulag_jail::validate_root_ancestry;
use std::ffi::{CStr, CString, OsStr};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

#[must_use = "mounts must be explicitly cleaned up after jail/process removal"]
pub struct ScopedMounts {
    root: PathBuf,
    journal: journal::Journal,
    owned: Vec<MountRecord>,
    uncertain: bool,
    cleaned: bool,
}

impl ScopedMounts {
    /// Allocate a root-owned, private state directory and a descriptor-only
    /// control mount. No host mount, ruleset or configuration is modified.
    pub fn create(parent: &Path) -> io::Result<Self> {
        root_only()?;
        let parent = std::fs::canonicalize(parent)?;
        let mut bytes = [0_u8; 16];
        if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let root = parent.join(format!("chaos-jail-{suffix}"));
        std::fs::DirBuilder::new().mode(0o700).create(&root)?;
        // No mount exists until the journal and scope are fully initialized.
        let initialize = || -> io::Result<journal::Journal> {
            validate_root_ancestry(&root)?;
            for dir in ["fd", "view", "spacer"] {
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(root.join(dir))?;
            }
            journal::Journal::create(&root)
        };
        let journal = match initialize() {
            Ok(journal) => journal,
            Err(error) => {
                let _ = std::fs::remove_file(root.join("mounts.jsonl"));
                let _ = std::fs::remove_dir(root.join("fd"));
                let _ = std::fs::remove_dir(root.join("view"));
                // Best effort: preserve the original initialization error.
                let _ = std::fs::remove_dir(root.join("spacer"));
                let _ = std::fs::remove_dir(&root);
                return Err(error);
            }
        };
        let mut scope = Self {
            root,
            journal,
            owned: Vec::new(),
            uncertain: false,
            cleaned: false,
        };
        let target = scope.root.join("fd");
        let mut options = Options::new(c"fdescfs", &target)?;
        options.flag(c"nodup");
        scope.perform(options, &target, true, true)?;
        Ok(scope)
    }

    pub fn state_path(&self) -> &Path {
        &self.root
    }
    pub fn view_path(&self) -> PathBuf {
        self.root.join("view")
    }
    pub fn records(&self) -> &[MountRecord] {
        &self.owned
    }

    /// Directory mounts only in this implementation. `relative` is beneath
    /// the view root and contains no symlink traversal or parent components.
    pub fn nullfs(&mut self, source: &Path, relative: &Path, read_only: bool) -> io::Result<()> {
        self.nullfs_checked(source, relative, read_only, None)
    }

    pub(crate) fn nullfs_checked(
        &mut self,
        source: &Path,
        relative: &Path,
        read_only: bool,
        expected_source: Option<MountId>,
    ) -> io::Result<()> {
        let source = pin_absolute_directory(source)?;
        if let Some(expected) = expected_source
            && stat_file(&source)?.id != expected
        {
            return Err(invalid("host mount changed while pinning source"));
        }
        let (target, target_file, mut options) = self.mount_target(relative, c"nullfs")?;
        let from = self.root.join("fd").join(source.as_raw_fd().to_string());
        options.path(c"from", &from)?;
        options.check_target(&target_file)?;
        self.perform(options, &target, read_only, false)
    }

    /// Separate identical lower vnodes without introducing a tmpfs layer.
    /// Both mounts belong to the journal, including on partial setup failure.
    pub(crate) fn overlay(
        &mut self,
        spacer: &Path,
        source: &Path,
        relative: &Path,
        read_only: bool,
        expected: MountId,
    ) -> io::Result<()> {
        let backing = stat_file(&File::open(spacer)?)?;
        if backing.id != expected || !matches!(backing.filesystem_type.as_str(), "ufs" | "zfs") {
            return Err(invalid("GULAG spacer must share the overlay filesystem"));
        }
        self.nullfs_checked(spacer, relative, true, Some(backing.id))?;
        self.nullfs_checked(source, relative, read_only, Some(expected))?;
        let (_, directory) = self.target(relative)?;
        let visible = stat_file(&directory)?;
        if self.owned.last().map(|record| record.id) != Some(visible.id)
            || (visible.flags & libc::MNT_RDONLY as u64 != 0) != read_only
        {
            return Err(invalid("GULAG overlay identity or access mismatch"));
        }
        Ok(())
    }

    /// A private empty read-only filesystem masks unsupported synthetic
    /// mounts. It is NOT a substitute for the contents of a read-only carveout.
    pub fn empty_mask(&mut self, relative: &Path) -> io::Result<()> {
        let (target, target_file, mut options) = self.mount_target(relative, c"tmpfs")?;
        options.string(c"size", "1048576")?;
        options.string(c"mode", "0555")?;
        options.check_target(&target_file)?;
        self.perform(options, &target, true, true)
    }

    /// Fresh per-view devfs, with no host devices other than null/zero/random.
    /// Requires an existing, exactly hide-only global ruleset 1; never creates
    /// or edits rulesets. No terminal, disk, zfs, fuse, or host fdesc exposure.
    pub fn minimal_devices(&mut self, relative: &Path) -> io::Result<()> {
        let host_devices = File::open("/dev")?;
        devices::verify_hide_only(&host_devices)?;
        let (target, target_file, mut options) = self.mount_target(relative, c"devfs")?;
        options.string(c"ruleset", devices::RULESET)?;
        options.check_target(&target_file)?;
        self.perform(options, &target, true, true)?;
        let (_, directory) = self.target(relative)?;
        if stat_file(&directory)?.filesystem_type != "devfs" {
            return Err(invalid("device target was replaced"));
        }
        devices::configure(&directory, &target)
    }

    // Keep the returned file open across nmount: the destination option
    // refers to its descriptor, not to a fresh lookup of the view pathname.
    fn mount_target(
        &self,
        relative: &Path,
        kind: &'static CStr,
    ) -> io::Result<(PathBuf, File, Options)> {
        let (target, file) = self.target(relative)?;
        let destination = self.root.join("fd").join(file.as_raw_fd().to_string());
        let options = Options::new(kind, &destination)?;
        Ok((target, file, options))
    }

    fn target(&self, relative: &Path) -> io::Result<(PathBuf, File)> {
        if self.uncertain || self.cleaned {
            return Err(invalid("mount scope is not usable"));
        }
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(self.view_path())?;
        let directory = pin_relative_directory(directory, relative)?;
        Ok((self.view_path().join(relative), directory))
    }

    fn perform(
        &mut self,
        mut options: Options,
        expected: &Path,
        read_only: bool,
        no_exec: bool,
    ) -> io::Result<()> {
        if self.uncertain || self.cleaned {
            return Err(invalid("mount scope is not usable"));
        }
        let before = snapshot()?;
        let kind = options.kind.clone();
        self.journal.append(&journal::Event::Before {
            filesystem_type: kind.clone(),
            target: expected.to_owned(),
            prior_ids: before.iter().map(|m| m.id).collect(),
        })?;
        let mut flags = libc::MNT_NOSUID;
        if read_only {
            flags |= libc::MNT_RDONLY;
        }
        if no_exec {
            flags |= libc::MNT_NOEXEC;
        }
        let mut iov = options.iovecs();
        let count = u32::try_from(iov.len()).map_err(|_| invalid("too many mount options"))?;
        // SAFETY: count matches iov; options keeps every value buffer alive and
        // unmodified for the duration of the call. The option names are static.
        if unsafe { libc::nmount(iov.as_mut_ptr(), count, flags) } != 0 {
            let error = io::Error::last_os_error();
            self.journal.append(&journal::Event::MountFailed)?;
            return Err(nmount_error(kind, error));
        }
        // A synced Before record permits recovery even if the process dies
        // here, before the new ID can be appended.
        self.uncertain = true;
        let after = snapshot()?;
        let mut added: Vec<_> = after
            .into_iter()
            .filter(|m| {
                m.target.starts_with(&self.root) && !before.iter().any(|old| old.id == m.id)
            })
            .collect();
        if added.len() != 1 || added[0].filesystem_type != kind {
            return Err(invalid(
                "cannot identify the newly created scoped mount; recovery required",
            ));
        }
        let record = added.remove(0);
        self.owned.push(record.clone());
        self.uncertain = false;
        self.journal.append(&journal::Event::Mounted {
            record: record.clone(),
        })?;
        // fdesc_statfs deliberately reports only MNT_IGNORE, not its other
        // mount flags. This exception is for the private control mount,
        // which is protected by the root-only state directory and is never
        // part of a command's filesystem view. devfs_statfs also omits flags;
        // minimal_devices instead verifies its exact device-only namespace,
        // root ownership and persistent hide policy before any child exists.
        // Ordinary filesystem view mounts must report all requested flags.
        let private_control = kind == "fdescfs" && expected == self.root.join("fd");
        let verified_devices = kind == "devfs";
        if record.target != expected
            || (!(private_control || verified_devices)
                && (record.flags & libc::MNT_NOSUID as u64 == 0
                    || (read_only && record.flags & libc::MNT_RDONLY as u64 == 0)
                    || (no_exec && record.flags & libc::MNT_NOEXEC as u64 == 0)))
        {
            return Err(invalid(
                "mounted view did not match the requested location/flags",
            ));
        }
        Ok(())
    }

    /// Call only after jail removal and dropping all pins into owned mounts.
    /// EBUSY stops cleanup; it never triggers FORCE or removal of a parent.
    pub fn cleanup(&mut self) -> io::Result<()> {
        if self.cleaned {
            return Ok(());
        }
        if self.uncertain {
            return Err(invalid("uncertain mount state: use explicit recovery"));
        }
        let root = &self.root;
        let journal = &mut self.journal;
        let mut journal_error = None;
        rollback(&mut self.owned, |record| {
            unmount_owned(root, record)?;
            // Cleanup can still remove known-owned mounts when storage fails.
            // Keep the journal for recovery/reporting, but never append after
            // its first failed write.
            if journal_error.is_none()
                && let Err(error) = journal.append(&journal::Event::Unmounted { id: record.id })
            {
                journal_error = Some(error);
            }
            Ok(())
        })?;
        if let Some(error) = journal_error {
            return Err(error);
        }
        remove_state(&self.root)?;
        self.cleaned = true;
        Ok(())
    }

    /// Replays a trusted root-owned journal. A crash between nmount and the
    /// Mounted append is reconciled using the pre-syscall ID snapshot.
    pub fn recover(root: &Path) -> io::Result<()> {
        root_only()?;
        let root = std::fs::canonicalize(root)?;
        let root = root.as_path();
        validate_root_ancestry(root)?;
        let mut state = journal::read(root)?;
        if let Some((kind, prior, target)) = state.pending {
            let candidates: Vec<_> = snapshot()?
                .into_iter()
                .filter(|m| m.target.starts_with(root) && !prior.contains(&m.id))
                .collect();
            if candidates.len() > 1
                || candidates
                    .iter()
                    .any(|m| m.filesystem_type != kind || m.target != target)
            {
                return Err(invalid(
                    "ambiguous interrupted mount; refusing automatic cleanup",
                ));
            }
            state.owned.extend(candidates);
        }
        rollback(&mut state.owned, |record| unmount_owned(root, record))?;
        remove_state(root)
    }

    #[cfg(test)]
    pub(super) fn leave_for_recovery(mut self) -> PathBuf {
        self.cleaned = true;
        self.root.clone()
    }
}

/// Never reopen a caller-controlled absolute pathname with protection for only
/// its final component. Each successful openat pins the next real directory;
/// subsequent renames cannot redirect traversal through a replacement symlink.
pub(super) fn pin_absolute_directory(path: &Path) -> io::Result<File> {
    let relative = path
        .strip_prefix("/")
        .map_err(|_| invalid("source must be absolute"))?;
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open("/")?;
    pin_relative_directory(root, relative)
}

pub(super) fn pin_relative_directory(mut directory: File, relative: &Path) -> io::Result<File> {
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(invalid(
                "directory path must be relative with no parent components",
            ));
        };
        let name = CString::new(name.as_bytes()).map_err(|_| invalid("NUL in directory path"))?;
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        directory = unsafe { File::from_raw_fd(fd) };
    }
    Ok(directory)
}

impl Drop for ScopedMounts {
    fn drop(&mut self) {
        if !self.cleaned
            && let Err(error) = self.cleanup()
        {
            eprintln!(
                "alcatraz: scoped mount cleanup retained {}: {error}",
                self.root.display()
            );
        }
    }
}

fn remove_state(root: &Path) -> io::Result<()> {
    // Never recursively delete a mount tree or unknown files.
    for dir in ["view", "fd", "spacer"] {
        match std::fs::remove_dir(root.join(dir)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    std::fs::remove_file(root.join("mounts.jsonl"))?;
    std::fs::remove_dir(root)
}

fn unmount_owned(root: &Path, record: &MountRecord) -> io::Result<()> {
    if !journal::scoped_path(root, &record.target) {
        return Err(invalid("mount escaped ownership scope"));
    }
    let current = snapshot()?.into_iter().find(|m| m.id == record.id);
    let Some(current) = current else {
        return Ok(());
    };
    if current.target != record.target
        || current.filesystem_type != record.filesystem_type
        || current.mounted_from != record.mounted_from
    {
        return Err(invalid("mount identity changed; refusing to unmount it"));
    }
    let id = CString::new(record.id.kernel_name()).map_err(|_| invalid("invalid mount ID"))?;
    if unsafe { libc::unmount(id.as_ptr(), libc::MNT_BYFSID) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// The worker sends Display to the client. Identify the kernel operation without
// exposing the private descriptor paths, and keep the OS error as the cause.
#[derive(Debug)]
struct NmountError {
    filesystem: String,
    source: io::Error,
}

impl fmt::Display for NmountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fs = &self.filesystem;
        write!(f, "nmount({fs}): {}", self.source)?;
        if self.source.raw_os_error() == Some(libc::ENODEV) {
            write!(
                f,
                "; ENODEV: check that {fs} is built into the running kernel or a matching {fs}.ko is available"
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for NmountError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

pub(super) fn nmount_error(filesystem: String, source: io::Error) -> io::Error {
    io::Error::new(source.kind(), NmountError { filesystem, source })
}

fn root_only() -> io::Result<()> {
    if unsafe { libc::geteuid() } == 0 {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "mount setup requires root",
        ))
    }
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

struct Options {
    kind: String,
    values: Vec<(&'static CStr, Vec<u8>)>,
}
impl Options {
    fn new(kind: &'static CStr, target: &Path) -> io::Result<Self> {
        let mut options = Self {
            kind: kind.to_string_lossy().into_owned(),
            values: Vec::new(),
        };
        options
            .values
            .push((c"fstype", kind.to_bytes_with_nul().to_vec()));
        options.path(c"fspath", target)?;
        Ok(options)
    }
    fn flag(&mut self, name: &'static CStr) {
        self.values.push((name, Vec::new()));
    }
    fn path(&mut self, name: &'static CStr, value: &Path) -> io::Result<()> {
        self.values.push((
            name,
            CString::new(value.as_os_str().as_bytes())
                .map_err(|_| invalid("NUL in mount option"))?
                .into_bytes_with_nul(),
        ));
        Ok(())
    }
    fn string(&mut self, name: &'static CStr, value: &str) -> io::Result<()> {
        self.path(name, Path::new(OsStr::new(value)))
    }
    fn check_target(&mut self, target: &File) -> io::Result<()> {
        self.string(c"check_fsid", &stat_file(target)?.id.kernel_name())
    }
    fn iovecs(&mut self) -> Vec<libc::iovec> {
        crate::gulag_iovec::option_iovecs(&mut self.values)
    }
}
