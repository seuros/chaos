use std::path::PathBuf;

use anyhow::Context;
use chaos_kern::user_settings;
use chaos_sysctl::persistence::SettingsScope;
use chaos_sysctl::secrets;
use serde_json::Value;

pub(super) async fn run(home: PathBuf, scope: SettingsScope) -> anyhow::Result<()> {
    user_settings::BootstrapConfig::read(&home)?;
    println!("Bootstrap: valid");
    let snapshot = user_settings::snapshot(&home).await?;
    println!("Database settings: revision {}", snapshot.revision);
    let mut settings = snapshot.settings;
    if matches!(scope, SettingsScope::Installation) {
        let installation = user_settings::installation_snapshot(&home).await?;
        println!("Installation settings: revision {}", installation.revision);
        chaos_sysctl::merge_toml_values(&mut settings, &installation.settings);
    }
    let servers = chaos_kern::config::load_global_mcp_servers(&home).await?;
    let mut settings = serde_json::to_value(settings)?;
    let reflex = settings
        .get_mut("reflex")
        .map(Value::take)
        .unwrap_or_default();
    let servers = serde_json::to_value(servers)?;

    // The OS may prompt to unlock the vault. Don't block the async runtime.
    let report = tokio::task::spawn_blocking(move || {
        let sections = std::iter::once(("settings".to_owned(), &settings))
            .chain(named_sections("reflex", &reflex))
            .chain(named_sections("mcp", &servers));
        secrets::check_credentials(&home, sections)
    })
    .await
    .context("credential check task failed")??;

    if report.checked == 0 {
        println!("Local credentials: no saved references to check");
        return Ok(());
    }
    let available = report.checked - report.issues.len();
    println!(
        "Local credentials: {available}/{} available",
        report.checked
    );
    for (label, error) in &report.issues {
        println!("  {label}: {error}");
    }
    if report
        .issues
        .iter()
        .any(|(label, _)| label.starts_with("reflex."))
    {
        println!(
            "Open /reflex on this installation and edit the affected backend to save a new key."
        );
    }
    if report
        .issues
        .iter()
        .any(|(label, _)| label.starts_with("mcp."))
    {
        println!("Check the affected MCP registrations and configure their credentials locally.");
    }
    anyhow::ensure!(report.issues.is_empty(), "local credential check failed");
    Ok(())
}

fn named_sections<'a>(
    prefix: &str,
    entries: &'a Value,
) -> impl Iterator<Item = (String, &'a Value)> {
    entries
        .as_object()
        .into_iter()
        .flatten()
        .map(move |(name, value)| {
            // Only display ordinary backend/server identifiers, never arbitrary config text.
            let name = if name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                name.as_str()
            } else {
                "<redacted>"
            };
            (format!("{prefix}.{name}"), value)
        })
}
