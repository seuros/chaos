use super::*;

#[test]
fn delayed_jail_release_shares_a_bounded_recovery_budget() -> io::Result<()> {
    let mut waits = recovery_waits();
    let mut elapsed = Duration::ZERO;
    let mut attempts = 0;
    retry_busy(
        || {
            attempts += 1;
            if attempts <= 45 {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
            Ok(())
        },
        &mut waits,
        |delay| {
            elapsed += delay;
            true
        },
    )?;
    assert!(elapsed > Duration::from_secs(40));
    let error = retry_busy(
        || Err(io::Error::from_raw_os_error(libc::EBUSY)),
        &mut waits,
        |delay| {
            elapsed += delay;
            true
        },
    );
    assert_eq!(
        error.err().and_then(|e| e.raw_os_error()),
        Some(libc::EBUSY)
    );
    assert_eq!(elapsed, Duration::from_millis(119_850));
    Ok(())
}

#[test]
fn recovery_stops_on_shutdown_or_non_busy_error() {
    for errno in [libc::EBUSY, libc::EINVAL] {
        let mut attempts = 0;
        let error = retry_busy(
            || {
                attempts += 1;
                Err(io::Error::from_raw_os_error(errno))
            },
            &mut recovery_waits(),
            |_| {
                assert_eq!(errno, libc::EBUSY);
                false
            },
        );
        assert_eq!(attempts, 1);
        assert_eq!(error.err().and_then(|e| e.raw_os_error()), Some(errno));
    }
}

#[test]
fn identity_requires_a_non_root_peer_in_the_service_group() {
    // SAFETY: xucred is a C record of integers and a zeroable union.
    let mut peer = unsafe { std::mem::zeroed::<libc::xucred>() };
    peer.cr_ngroups = 2;
    peer.cr_groups[0] = 1000;
    peer.cr_groups[1] = 1502;
    assert!(identity(&peer, 1502).is_err());
    peer.cr_uid = 1000;
    assert!(identity(&peer, 1502).is_ok());
    assert!(identity(&peer, 1503).is_err());
    peer.cr_ngroups = peer.cr_groups.len() as _;
    assert_eq!(
        identity(&peer, 1502)
            .err()
            .expect("saturated groups")
            .kind(),
        io::ErrorKind::Unsupported
    );
    for count in [-1, 0, 1, 17] {
        peer.cr_ngroups = count;
        assert!(identity(&peer, 1502).is_err());
    }
}

#[test]
fn unknown_state_is_never_removed() -> io::Result<()> {
    let state = tempfile::tempdir()?;
    recover(state.path())?;
    let unknown = state.path().join("chaos-jail-foreign");
    fs::create_dir(&unknown)?;
    assert!(recover(state.path()).is_err());
    assert!(unknown.exists());
    Ok(())
}
