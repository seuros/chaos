use anyhow::{Context, bail};
use chaos_argv::Arg0DispatchPaths;
use std::ffi::{CStr, CString};
use std::fmt::Write as _;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

const GULAG_ABI: i32 = 1;
const ABI_SYSCTL: &str = "security.mac.gulag.abi_version";
const ENABLED_SYSCTL: &str = "security.mac.gulag.enabled";

#[derive(Debug, usage_rs::Args)]
pub(crate) struct GulagCommand {
    #[usage(subcommand)]
    action: Option<GulagAction>,
}

#[derive(Debug, usage_rs::Subcommands)]
enum GulagAction {
    /// Check the driver and whether the current policy can run.
    Status {
        /// Stay silent on success and print only a brief error on failure.
        #[usage(long)]
        check: bool,
        /// Diagnose the kernel component alone, without requiring a supervisor.
        #[usage(long)]
        driver_only: bool,
    },
    /// Start Chaos through the privileged GULAG launcher.
    Launch,
}

pub(crate) async fn run(
    command: GulagCommand,
    paths: &Arg0DispatchPaths,
    config_overrides: chaos_getopt::CliConfigOverrides,
) -> anyhow::Result<()> {
    let action = command
        .action
        .unwrap_or(GulagAction::Status { check: false, driver_only: false });
    match action {
        GulagAction::Status { check, driver_only } => {
            show_status(read_sysctl(ABI_SYSCTL), read_sysctl(ENABLED_SYSCTL), check)?;
            alcatraz::gulag_client::verify_build().context("GULAG unavailable")?;
            if !check {
                println!(
                    "GULAG kernel module ready (ABI {GULAG_ABI}, enabled). Build {}",
                    alcatraz::gulag_client::BUILD_ID
                );
            }
            if driver_only { return Ok(()); }
            let config = chaos_kern::config::Config::load_with_cli_overrides_and_harness_overrides(
                config_overrides
                    .parse_overrides()
                    .map_err(anyhow::Error::msg)?,
                chaos_kern::config::ConfigOverrides {
                    alcatraz_exe: Some(paths.alcatraz_exe.clone()),
                    ..Default::default()
                },
            )
            .await?;
            if !check {
                println!("Network/process: ABI 1; sandbox PTY and managed proxy: unsupported");
            }
            let report = alcatraz::gulag_client::preflight(
                &config.permissions.vfs_policy,
                config.permissions.socket_policy,
                &config.cwd,
                config.managed_network_requirements_enabled()
                    || config.permissions.network.is_some(),
            )
            .context("GULAG policy unavailable")?;
            if !check {
                println!("Configured policy: {report}");
            }
            Ok(())
        }
        GulagAction::Launch => launch(paths),
    }
}

fn show_status(abi: io::Result<i32>, enabled: io::Result<i32>, check: bool) -> anyhow::Result<()> {
    let mut reason = match (&abi, &enabled) {
        (Ok(GULAG_ABI), Ok(1)) => {
            return Ok(());
        }
        (Ok(abi), Ok(enabled)) => format!(
            "kernel module ABI {abi}, enabled={enabled}; expected ABI {GULAG_ABI} and enabled=1."
        ),
        (Err(a), Err(b))
            if a.kind() == io::ErrorKind::NotFound && b.kind() == io::ErrorKind::NotFound =>
        {
            String::from("mac_gulag is not loaded or its sysctls are hidden.")
        }
        (Err(e), _) | (_, Err(e)) if e.kind() == io::ErrorKind::PermissionDenied => {
            String::from("permission denied reading mac_gulag sysctls.")
        }
        _ => String::from("could not read the complete mac_gulag sysctl interface."),
    };
    if !check {
        for (name, value) in [(ABI_SYSCTL, abi), (ENABLED_SYSCTL, enabled)] {
            if let Err(error) = value {
                write!(reason, "\n  {name}: {error}")?;
            }
        }
        reason.push_str(
            "\nCheck `kldstat -m mac_gulag` on this host or VM. \
             Changing sandbox permissions does not load mac_gulag.ko.",
        );
    }
    bail!("GULAG unavailable: {reason}");
}

fn read_sysctl(name: &str) -> io::Result<i32> {
    let name = CString::new(name)?;
    let mut value = 0i32;
    let mut size = std::mem::size_of_val(&value);
    // SAFETY: name is NUL-terminated and value/size point to writable storage.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut value as *mut i32).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if size != std::mem::size_of_val(&value) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected sysctl value size {size}"),
        ));
    }
    Ok(value)
}

fn launch(paths: &Arg0DispatchPaths) -> anyhow::Result<()> {
    // SAFETY: geteuid has no preconditions. The launcher refuses root targets.
    if unsafe { libc::geteuid() } == 0 {
        bail!("run `chaos gulag launch` as your normal user, not root");
    }
    let username = current_username()?;
    let chaos = std::env::current_exe().context("resolve current Chaos executable")?;
    let chaos = absolute_existing(&chaos, "Chaos executable")?;
    let alcatraz = absolute_existing(&paths.alcatraz_exe, "alcatraz launcher")?;

    let error = Command::new("sudo")
        .arg(alcatraz)
        .arg(alcatraz::gulag_client::LAUNCH_FLAG)
        .arg("--user")
        .arg(username)
        .arg("--")
        .arg(chaos)
        .exec();
    Err(error).context(
        "could not start `sudo`; install sudo or run the documented alcatraz launcher command",
    )
}

fn absolute_existing<'a>(path: &'a Path, label: &str) -> anyhow::Result<&'a Path> {
    if !path.is_absolute() || !path.is_file() {
        bail!(
            "{label} must be an existing absolute path (got {})",
            path.display()
        );
    }
    Ok(path)
}

fn current_username() -> anyhow::Result<String> {
    // SAFETY: getuid has no preconditions. Use kernel identity, not mutable USER.
    let uid = unsafe { libc::getuid() };
    // SAFETY: getpwuid returns a pointer into libc-managed storage, copied before return.
    let entry = unsafe { libc::getpwuid(uid) };
    if entry.is_null() {
        bail!("could not resolve the current UID {uid} to a username");
    }
    // SAFETY: the successful lookup supplies a NUL-terminated login name,
    // copied here before the next NSS lookup.
    let name = unsafe { CStr::from_ptr((*entry).pw_name) }
        .to_str()
        .context("current username is not UTF-8")?
        .to_owned();
    if name.is_empty() || name == "root" {
        bail!("GULAG launch requires a non-root user account");
    }
    // Avoid passing an invalid account string to the privileged helper.
    if name.as_bytes().contains(&0) || name.as_bytes().contains(&b'/') {
        bail!("invalid username returned by NSS");
    }
    Ok(name)
}

#[cfg(test)]
mod tests;
