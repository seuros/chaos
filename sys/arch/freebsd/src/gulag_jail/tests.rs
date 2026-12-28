//! GULAG jail-ownership regressions.
use super::*;
use std::os::unix::fs::PermissionsExt;

fn integer(options: &JailOptions, name: &CStr) -> i32 {
    let bytes = &options
        .values
        .iter()
        .find(|(key, _)| *key == name)
        .unwrap()
        .1;
    i32::from_ne_bytes(bytes.as_slice().try_into().unwrap())
}

#[test]
fn creation_is_new_owner_only_never_attach_or_update() {
    assert_eq!(CREATE_FLAGS, 0x81);
    assert_eq!(CREATE_FLAGS & libc::JAIL_ATTACH, 0);
    assert_eq!(CREATE_FLAGS & libc::JAIL_UPDATE, 0);
}

#[test]
fn no_network_parameters_and_privileges_are_explicit() {
    let options = JailOptions::new(
        Path::new("/private/jail"),
        "chaos-test",
        SocketPolicy::Restricted,
    )
    .unwrap();
    assert_eq!(integer(&options, c"ip4"), libc::JAIL_SYS_DISABLE);
    assert_eq!(integer(&options, c"ip6"), libc::JAIL_SYS_DISABLE);
    assert_eq!(integer(&options, c"children.max"), 0);
    assert_eq!(integer(&options, c"enforce_statfs"), 2);
    for flag in [
        c"persist",
        c"allow.nomount",
        c"allow.nosuser",
        c"allow.noraw_sockets",
    ] {
        assert!(
            options
                .values
                .iter()
                .any(|(name, value)| *name == flag && value.is_empty())
        );
    }
    assert!(options.returned_descriptor().is_err());
}

#[test]
fn enabled_network_uses_intentional_inheritance_not_disabled_addresses() {
    let options = JailOptions::new(
        Path::new("/private/jail"),
        "chaos-test",
        SocketPolicy::Enabled,
    )
    .unwrap();
    assert_eq!(integer(&options, c"ip4"), libc::JAIL_SYS_INHERIT);
    assert_eq!(integer(&options, c"ip6"), libc::JAIL_SYS_INHERIT);
}

#[test]
fn names_cannot_select_hierarchical_or_existing_unrelated_namespaces() {
    for name in [
        "host",
        "chaos-a.child",
        "chaos-/path",
        "chaos-\0bad",
        &"a".repeat(90),
    ] {
        assert!(
            JailOptions::new(Path::new("/private/jail"), name, SocketPolicy::Restricted).is_err()
        );
    }
}

#[test]
fn iovecs_hold_nul_names_and_correctly_sized_native_values() {
    let mut options = JailOptions::new(
        Path::new("/private/jail"),
        "chaos-test",
        SocketPolicy::Restricted,
    )
    .unwrap();
    let iov = options.iovecs();
    assert_eq!(iov.len(), options.values.len() * 2);
    for (pair, (name, value)) in iov.as_chunks::<2>().0.iter().zip(&options.values) {
        assert_eq!(pair[0].iov_base.cast_const(), name.as_ptr().cast());
        assert_eq!(pair[0].iov_len, name.to_bytes_with_nul().len());
        assert_eq!(pair[1].iov_len, value.len());
        if value.is_empty() {
            assert!(pair[1].iov_base.is_null());
        } else {
            assert_eq!(pair[1].iov_base.cast_const(), value.as_ptr().cast());
        }
    }
}

#[test]
fn plain_or_writable_root_is_not_a_verified_readonly_mount() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(ReadOnlyRootMount::open(temp.path()).is_err());
    assert!(ReadOnlyRootMount::open(Path::new("/")).is_err());
    assert!(ReadOnlyRootMount::open(Path::new("relative")).is_err());
}

#[test]
fn descriptor_is_cloexec_and_closed_before_root_is_returned() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    let temp = tempfile::tempdir().unwrap();
    let (socket, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let owner = OwnedFd::from(socket);
    protect_owner_descriptor(&owner).unwrap();
    // SAFETY: owner is open throughout this descriptor flag query.
    let flags = unsafe { libc::fcntl(owner.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0);
    assert_ne!(flags & libc::FD_CLOEXEC, 0);
    assert_ne!(flags & FD_CLOFORK, 0);
    let jail = OwnedJail {
        owner,
        root: ReadOnlyRootMount {
            path: temp.path().to_owned(),
            directory: File::open(temp.path()).unwrap(),
        },
        diagnostic_jid: 123,
        name: "chaos-test".to_owned(),
    };
    let root = jail.begin_remove();
    // Another test can reuse the descriptor number, but not this socket.
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    assert!(root.directory.metadata().is_ok());
}

#[test]
fn owning_descriptor_is_not_inherited_by_forked_commands() {
    let (reader, _writer) = std::io::pipe().unwrap();
    let owner = OwnedFd::from(reader);
    protect_owner_descriptor(&owner).unwrap();
    let fd = owner.as_raw_fd();
    // SAFETY: The child uses only async-signal-safe calls and never returns.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        // SAFETY: F_GETFD takes no pointer argument, even for a closed fd.
        // Exit without running inherited destructors or test runtime code.
        unsafe {
            let missing = libc::fcntl(fd, libc::F_GETFD) == -1;
            libc::_exit(if missing { 0 } else { 1 });
        }
    }
    let mut status = 0;
    loop {
        // SAFETY: pid identifies our child and status is writable.
        let result = unsafe { libc::waitpid(pid, &mut status, 0) };
        if result == pid {
            break;
        }
        assert_eq!(result, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EINTR));
    }
    assert!(libc::WIFEXITED(status));
    assert_eq!(libc::WEXITSTATUS(status), 0);
    // SAFETY: The parent still owns the descriptor and F_GETFD needs no argument.
    assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0);
}
