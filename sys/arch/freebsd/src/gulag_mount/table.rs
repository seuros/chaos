//! Read-only FreeBSD mount table and per-descriptor mount metadata.

use super::{MountId, MountRecord};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

pub(crate) fn snapshot() -> io::Result<Vec<MountRecord>> {
    for _ in 0..6 {
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let capacity = usize::try_from(count).map_err(|_| invalid("invalid mount count"))? + 16;
        if capacity > 16384 {
            return Err(invalid("mount table too large"));
        }
        let mut entries: Vec<std::mem::MaybeUninit<libc::statfs>> = Vec::with_capacity(capacity);
        // MaybeUninit elements may be uninitialized; the kernel fills the
        // returned count, and no other element is inspected.
        unsafe {
            entries.set_len(capacity);
        }
        let bytes = libc::c_long::try_from(capacity * std::mem::size_of::<libc::statfs>())
            .map_err(|_| invalid("mount snapshot overflow"))?;
        let found =
            unsafe { libc::getfsstat(entries.as_mut_ptr().cast(), bytes, libc::MNT_NOWAIT) };
        if found < 0 {
            return Err(io::Error::last_os_error());
        }
        let found = found as usize;
        if found >= capacity {
            continue;
        }
        return Ok(entries
            .into_iter()
            .take(found)
            .map(|entry| {
                let stat = unsafe { entry.assume_init() };
                mount_info(&stat)
            })
            .collect());
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "mount table changed repeatedly",
    ))
}

pub(super) fn stat_file(file: &File) -> io::Result<MountRecord> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(mount_info(&unsafe { stat.assume_init() }))
}

fn mount_info(stat: &libc::statfs) -> MountRecord {
    const {
        assert!(std::mem::size_of::<libc::fsid_t>() == std::mem::size_of::<[i32; 2]>());
    }
    // libc keeps fsid_t's two C int fields private. FreeBSD's fsid_t ABI is
    // exactly int32_t val[2]; size asserted above, no reference alias is made.
    let id =
        unsafe { std::ptr::read_unaligned(std::ptr::addr_of!(stat.f_fsid).cast::<[i32; 2]>()) };
    MountRecord {
        id: MountId(id),
        target: chars_path(&stat.f_mntonname),
        mounted_from: chars_path(&stat.f_mntfromname),
        filesystem_type: String::from_utf8_lossy(&chars_bytes(&stat.f_fstypename)).into_owned(),
        flags: stat.f_flags,
    }
}

fn chars_bytes(chars: &[libc::c_char]) -> Vec<u8> {
    chars
        .iter()
        .take_while(|b| **b != 0)
        .map(|b| *b as u8)
        .collect()
}

fn chars_path(chars: &[libc::c_char]) -> PathBuf {
    OsString::from_vec(chars_bytes(chars)).into()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
