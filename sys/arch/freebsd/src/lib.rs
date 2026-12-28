//! GULAG, the FreeBSD sandbox backend for `alcatraz`.
//!
//! GULAG combines `procctl` hardening, jail/nullfs filesystem confinement
//! and the experimental `mac_gulag` network/process policy. Generic commands
//! do not enter Capsicum capability mode.
#[cfg(target_os = "freebsd")]
mod freebsd_run_main;
/// GULAG's one-command root-worker lifecycle for the private launcher transport.
#[cfg(target_os = "freebsd")]
pub mod gulag;
/// Private descriptor-capability transport primitives; no public root socket.
#[cfg(target_os = "freebsd")]
pub mod gulag_channel;
/// Early private bootstrap capture and helper-only descriptor inheritance.
#[cfg(target_os = "freebsd")]
pub mod gulag_client;
#[cfg(target_os = "freebsd")]
mod gulag_exec;
#[cfg(target_os = "freebsd")]
mod gulag_helper;
#[cfg(target_os = "freebsd")]
mod gulag_iovec;
/// GULAG's low-level jail ownership primitive.
#[cfg(target_os = "freebsd")]
pub mod gulag_jail;
/// Explicit root launcher with a private broker capability and fixed identity.
#[cfg(target_os = "freebsd")]
pub mod gulag_launch;
#[cfg(target_os = "freebsd")]
mod gulag_mac;
/// Scoped native mounts with durable ownership records and reverse cleanup.
#[cfg(target_os = "freebsd")]
pub mod gulag_mount;
/// Planning-only interface for GULAG's privileged jail/nullfs backend.
/// No jail, mount, or command execution is performed by this module.
#[cfg(target_os = "freebsd")]
pub mod gulag_plan;
/// Identity dropping and descriptor-bound child attachment primitives.
#[cfg(target_os = "freebsd")]
pub mod gulag_process;
#[cfg(target_os = "freebsd")]
mod gulag_service;
/// Command-specific GULAG RPC with explicit descriptor capabilities.
#[cfg(target_os = "freebsd")]
pub mod gulag_transport;
/// Initial read-only host view, including mount boundaries and minimal devices.
#[cfg(target_os = "freebsd")]
pub mod gulag_view;

#[cfg(target_os = "freebsd")]
pub fn prepare_command(
    request: alcatraz_base::prepared_command::SandboxRequest<'_>,
) -> std::io::Result<alcatraz_base::prepared_command::PreparedCommand> {
    let vfs = request.file_system_policy;
    let mut prepared = alcatraz_base::prepare::prepare_command(request)?;
    if !chaos_parole::sandbox::has_full_disk_write_access(vfs)
        && let Some(fd) = gulag_client::prepared_environment()
    {
        prepared
            .env
            .insert(gulag_client::CONTROL_ENV.to_owned(), fd);
    }
    Ok(prepared)
}

#[cfg(target_os = "freebsd")]
pub fn run_main() -> ! {
    freebsd_run_main::run_main();
}

#[cfg(not(target_os = "freebsd"))]
pub fn run_main() -> ! {
    panic!("alcatraz is only supported on FreeBSD");
}
