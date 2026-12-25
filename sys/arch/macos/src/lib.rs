//! macOS sandbox helper entry point.
//!
//! On macOS, `alcatraz` is a thin helper that re-execs the trusted
//! `/usr/bin/sandbox-exec` binary with the Seatbelt arguments supplied by the
//! caller.

#![cfg(target_os = "macos")]

mod macos_run_main;
mod seatbelt;
mod seatbelt_permissions;

pub use macos_run_main::run_main;

pub fn prepare_command(
    request: alcatraz_base::prepared_command::SandboxRequest<'_>,
) -> std::io::Result<alcatraz_base::prepared_command::PreparedCommand> {
    let args = seatbelt::create_seatbelt_command_args(
        request.command,
        request.file_system_policy,
        request.network_policy,
        request.sandbox_policy_cwd,
        request.enforce_managed_network,
        request.network,
        &request.macos_seatbelt_profile_extensions,
    );

    Ok(alcatraz_base::prepared_command::PreparedCommand {
        program: request.executable.to_path_buf(),
        args,
        env: [("CHAOS_SANDBOX".to_string(), "seatbelt".to_string())]
            .into_iter()
            .collect(),
        arg0: Some("alcatraz".to_string()),
    })
}
