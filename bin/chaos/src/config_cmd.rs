//! Recovery commands intentionally bypass ConfigBuilder and runtime startup.
use anyhow::Context;
use chaos_kern::user_settings;
use chaos_sysctl::persistence::SettingsScope;
use std::path::PathBuf;

#[derive(Debug, usage_rs::Args)]
pub struct ConfigCommand {
    /// Target the settings shared by every installation instead of this one.
    #[usage(short = 'g', long = "global", global)]
    pub global: bool,
    #[usage(subcommand)]
    pub action: ConfigAction,
}

#[derive(Debug, usage_rs::Subcommands)]
pub enum ConfigAction {
    /// Inspect effective settings (optional dotted key); -g shows the shared document only.
    Get { key: Option<String> },
    /// Set a setting for this installation using a JSON value; -g sets it for all.
    Set { key: String, value: String },
    /// Set a setting from JSON on stdin, securely storing credential fields in the vault.
    #[usage(name = "set-stdin")]
    SetStdin { key: String },
    /// Remove a setting from this installation; -g removes it from the shared document.
    Unset { key: String },
    /// Export settings as JSON; grants and secret values are excluded.
    Export,
    /// Replace settings from a JSON file using a revision-checked write.
    Import { file: PathBuf },
    /// Diagnose bootstrap/storage without starting providers or MCP servers.
    Doctor,
    /// Inspect or edit bootstrap settings without opening storage.
    Bootstrap(BootstrapCommand),
}

#[derive(Debug, usage_rs::Args)]
pub struct BootstrapCommand {
    #[usage(subcommand)]
    pub action: BootstrapAction,
}

#[derive(Debug, usage_rs::Subcommands)]
pub enum BootstrapAction {
    Show,
    Set { key: String, value: String },
}

#[derive(Debug, usage_rs::Args)]
pub struct ApprovalsCommand {
    #[usage(subcommand)]
    pub action: ApprovalsAction,
}

#[derive(Debug, usage_rs::Subcommands)]
pub enum ApprovalsAction {
    List,
    /// Revoke a grant ID or all installation-local grants.
    Revoke {
        id: String,
    },
}

pub async fn run(command: ConfigCommand) -> anyhow::Result<()> {
    let home = chaos_pwd::find_chaos_home()?;
    user_settings::install_persistence();
    let scope = if command.global {
        SettingsScope::Global
    } else {
        SettingsScope::Installation
    };
    match command.action {
        ConfigAction::Bootstrap(command) => match command.action {
            BootstrapAction::Show => {
                let bootstrap = user_settings::BootstrapConfig::read(&home)?.redacted();
                println!("{}", toml::to_string_pretty(&bootstrap)?);
            }
            BootstrapAction::Set { key, value } => {
                user_settings::set_bootstrap(&home, &key, &value)?;
                println!("Bootstrap updated; restart ChaOS to use it.");
            }
        },
        ConfigAction::Doctor => {
            user_settings::BootstrapConfig::read(&home)?;
            println!("Bootstrap: valid");
            let snapshot = user_settings::snapshot(&home).await?;
            println!("Database settings: revision {}", snapshot.revision);
            let installation = user_settings::installation_snapshot(&home).await?;
            println!("Installation settings: revision {}", installation.revision);
        }
        ConfigAction::Get { key } => {
            let settings = if command.global {
                user_settings::snapshot(&home).await?.settings
            } else {
                user_settings::effective_settings(&home).await?
            };
            let mut value = &settings;
            if let Some(key) = key {
                for segment in key.split('.') {
                    value = value.get(segment).context("setting not found")?;
                }
            }
            println!("{}", serde_json::to_string_pretty(value)?);
        }
        ConfigAction::Export => {
            let settings = user_settings::scoped_snapshot(&home, scope).await?.settings;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::to_value(settings)?)?
            );
        }
        ConfigAction::Import { file } => {
            let json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(file)?)
                .context("settings file must be JSON")?;
            let settings: toml::Value =
                serde_json::from_value(json).context("settings must be a JSON object")?;
            let snapshot = user_settings::scoped_snapshot(&home, scope).await?;
            user_settings::commit(&home, scope, snapshot.revision, settings).await?;
            println!("Settings imported; approvals were not imported.");
        }
        ConfigAction::Set { key, value } => {
            let value: serde_json::Value =
                serde_json::from_str(&value).context("value must be JSON")?;
            set_value(&home, scope, &key, value).await?;
        }
        ConfigAction::SetStdin { key } => {
            use std::io::IsTerminal;
            use std::io::Read;
            use zeroize::Zeroize;

            let mut stdin = std::io::stdin();
            anyhow::ensure!(
                !stdin.is_terminal(),
                "config set-stdin expects a JSON value on stdin"
            );
            let mut input = Vec::new();
            stdin.read_to_end(&mut input)?;
            let parsed = serde_json::from_slice(&input).context("stdin must contain a JSON value");
            input.zeroize();
            let mut value: serde_json::Value = parsed?;
            chaos_sysctl::secrets::transform(&home, &mut value, true)
                .context("failed to store configuration credentials")?;
            set_value(&home, scope, &key, value).await?;
        }
        ConfigAction::Unset { key } => {
            chaos_sysctl::edit::ConfigEditsBuilder::new(&home)
                .with_scope(scope)
                .with_edits([chaos_sysctl::edit::ConfigEdit::ClearPath {
                    segments: key.split('.').map(str::to_owned).collect(),
                }])
                .apply()
                .await?;
        }
    }
    Ok(())
}

async fn set_value(
    home: &std::path::Path,
    scope: SettingsScope,
    key: &str,
    value: serde_json::Value,
) -> anyhow::Result<()> {
    let value: toml::Value = serde_json::from_value(value)?;
    let doc = toml::to_string(&std::collections::BTreeMap::from([("value", value)]))?
        .parse::<toml_edit::DocumentMut>()?;
    chaos_sysctl::edit::ConfigEditsBuilder::new(home)
        .with_scope(scope)
        .with_edits([chaos_sysctl::edit::ConfigEdit::SetPath {
            segments: key.split('.').map(str::to_owned).collect(),
            value: doc["value"].clone(),
        }])
        .apply()
        .await?;
    Ok(())
}

pub async fn approvals(command: ApprovalsCommand) -> anyhow::Result<()> {
    let home = chaos_pwd::find_chaos_home()?;
    let runtime = user_settings::open(&home).await?;
    let installation = user_settings::installation_id(&home)?;
    match command.action {
        ApprovalsAction::List => {
            println!(
                "{}",
                serde_json::to_string_pretty(&runtime.list_approvals(&installation).await?)?
            );
        }
        ApprovalsAction::Revoke { id } => {
            let count = runtime
                .revoke_approvals(&installation, (id != "all").then_some(id.as_str()))
                .await?;
            println!("Revoked {count} grants. Matching session approvals are invalidated.");
        }
    }
    Ok(())
}
