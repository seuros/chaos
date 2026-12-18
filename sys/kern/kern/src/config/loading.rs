use std::path::PathBuf;

use chaos_ipc::api::ConfigLayerSource;
use chaos_ipc::config_types::SandboxMode;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_pwd::find_chaos_home;
use chaos_realpath::AbsolutePathBuf;
use toml::Value as TomlValue;

use super::ConfigOverrides;
use super::ConfigToml;
use crate::config::Config;
use crate::config::parsing::deserialize_config_toml_with_base as _deserialize_config_toml_with_base;
use crate::config_loader::ConfigLayerStack;
use crate::config_loader::LoaderOverrides;
use crate::config_loader::load_config_layers_state_with_bootstrap;

/// Builder for constructing a [`Config`] from layered sources.
#[derive(Debug, Clone, Default)]
pub struct ConfigBuilder {
    pub(crate) chaos_home: Option<PathBuf>,
    pub(crate) cli_overrides: Option<Vec<(String, TomlValue)>>,
    pub(crate) harness_overrides: Option<ConfigOverrides>,
    pub(crate) loader_overrides: Option<LoaderOverrides>,
    pub(crate) fallback_cwd: Option<PathBuf>,
    /// Test-only stand-in for the `CHAOS_AUTH_HOME` environment value, so the
    /// load-time check can be exercised without mutating process state.
    #[cfg(test)]
    pub(crate) auth_home_env: Option<Option<std::ffi::OsString>>,
}

impl ConfigBuilder {
    pub fn chaos_home(mut self, chaos_home: PathBuf) -> Self {
        self.chaos_home = Some(chaos_home);
        self
    }

    pub fn cli_overrides(mut self, cli_overrides: Vec<(String, TomlValue)>) -> Self {
        self.cli_overrides = Some(cli_overrides);
        self
    }

    pub fn harness_overrides(mut self, harness_overrides: ConfigOverrides) -> Self {
        self.harness_overrides = Some(harness_overrides);
        self
    }

    pub fn loader_overrides(mut self, loader_overrides: LoaderOverrides) -> Self {
        self.loader_overrides = Some(loader_overrides);
        self
    }

    pub fn fallback_cwd(mut self, fallback_cwd: Option<PathBuf>) -> Self {
        self.fallback_cwd = fallback_cwd;
        self
    }

    pub async fn build(self) -> std::io::Result<Config> {
        let Self {
            chaos_home,
            cli_overrides,
            harness_overrides,
            loader_overrides,
            fallback_cwd,
            #[cfg(test)]
            auth_home_env,
        } = self;
        let chaos_home = chaos_home.map_or_else(find_chaos_home, std::io::Result::Ok)?;
        // Credential storage swallows load errors into "not signed in", so an
        // invalid CHAOS_AUTH_HOME is rejected here, where it fails the run.
        #[cfg(test)]
        let auth_home_env = auth_home_env.unwrap_or_else(chaos_pwd::chaos_auth_home_env);
        #[cfg(not(test))]
        let auth_home_env = chaos_pwd::chaos_auth_home_env();
        chaos_pwd::find_chaos_auth_home_from_env(&chaos_home, auth_home_env.as_deref())?;
        let cli_overrides = cli_overrides.unwrap_or_default();
        let mut harness_overrides = harness_overrides.unwrap_or_default();
        let loader_overrides = loader_overrides.unwrap_or_default();
        let cwd_override = harness_overrides.cwd.as_deref().or(fallback_cwd.as_deref());
        let cwd = match cwd_override {
            Some(path) => AbsolutePathBuf::try_from(path)?,
            None => AbsolutePathBuf::current_dir()?,
        };
        harness_overrides.cwd = Some(cwd.to_path_buf());
        let bootstrap = crate::user_settings::resolve_bootstrap(&chaos_home)
            .await
            .map_err(std::io::Error::other)?;
        let config_layer_stack = load_config_layers_state_with_bootstrap(
            &chaos_home,
            Some(cwd.clone()),
            &cli_overrides,
            loader_overrides,
            &bootstrap,
        )
        .await?;
        let mut merged_toml = config_layer_stack.effective_config();
        // Resolve credentials at runtime, not during inspection.
        for section in ["model_providers", "otel"] {
            let Some(settings) = merged_toml.get_mut(section) else {
                continue;
            };
            let mut json = serde_json::to_value(&*settings).map_err(std::io::Error::other)?;
            let home = chaos_home.clone();
            // Resolving a credential may wait on the OS unlock UI. Keep that
            // synchronous work off the runtime, with no timeout or fallback.
            let json = tokio::task::spawn_blocking(move || {
                chaos_sysctl::secrets::transform(&home, &mut json, false)
                    .map_err(std::io::Error::other)?;
                Ok::<_, std::io::Error>(json)
            })
            .await
            .map_err(std::io::Error::other)??;
            *settings = serde_json::from_value(json).map_err(std::io::Error::other)?;
        }
        strip_toml_global_mcp_servers(&mut merged_toml);

        let config_toml: ConfigToml = merged_toml
            .try_into()
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let trust = crate::config_loader::resolve_active_project_trust(
            &bootstrap,
            cwd.as_path(),
            &config_layer_stack,
        )
        .await?;
        harness_overrides.mcp_servers = Some(
            crate::config::load_effective_mcp_servers(
                &bootstrap.storage_url,
                &bootstrap.storage_home,
                &config_layer_stack,
                trust.is_trusted().then_some(cwd.as_path()),
            )
            .await?,
        );
        harness_overrides.database_agent_roles = Some(
            crate::config::load_agent_role_records(&bootstrap.storage_url, &bootstrap.storage_home)
                .await?,
        );
        harness_overrides.active_project_trust = Some(trust);
        Config::load_config_with_layer_stack(
            config_toml,
            harness_overrides,
            chaos_home,
            config_layer_stack,
            bootstrap,
        )
    }
}

/// Render an error with its causes as `outer: middle: root`. `{err}` on an
/// `io::Error` shows only the outermost message.
pub fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut rendered = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let message = cause.to_string();
        if !rendered.contains(&message) {
            rendered.push_str(": ");
            rendered.push_str(&message);
        }
        source = cause.source();
    }
    rendered
}

fn strip_toml_global_mcp_servers(value: &mut TomlValue) {
    let Some(table) = value.as_table_mut() else {
        return;
    };
    table.remove("mcp_servers");
}

/// Load configuration and exit the process on failure.
///
/// Builds a [`Config`] from the given CLI key/value overrides,
/// harness overrides, and an optional fallback working directory. On
/// success the config is returned. On failure an error message is printed
/// to stderr and the process exits with code 1.
///
/// This function is the single authoritative "load or die" path shared by
/// the chaos CLI and the console TUI. Both call sites pass the already-parsed
/// `Vec<(String, TomlValue)>` produced by
/// [`chaos_getopt::CliConfigOverrides::parse_overrides`], supply their own
/// [`ConfigOverrides`], and opt into fallback-cwd behaviour as needed.
pub async fn load_config_or_exit(
    cli_overrides: Vec<(String, TomlValue)>,
    harness_overrides: ConfigOverrides,
    fallback_cwd: Option<PathBuf>,
) -> Config {
    #[allow(clippy::print_stderr)]
    match ConfigBuilder::default()
        .cli_overrides(cli_overrides)
        .harness_overrides(harness_overrides)
        .fallback_cwd(fallback_cwd)
        .build()
        .await
    {
        Ok(config) => config,
        Err(err) => {
            eprintln!("Error loading configuration: {}", error_chain(&err));
            std::process::exit(1);
        }
    }
}

/// Public load methods on [`Config`] that delegate to the builder or inner
/// loading path.
impl Config {
    /// This is the preferred way to create an instance of [Config].
    pub async fn load_with_cli_overrides(
        cli_overrides: Vec<(String, TomlValue)>,
    ) -> std::io::Result<Self> {
        ConfigBuilder::default()
            .cli_overrides(cli_overrides)
            .build()
            .await
    }

    /// Load a default configuration when user config files are invalid.
    pub fn load_default_with_cli_overrides(
        cli_overrides: Vec<(String, TomlValue)>,
    ) -> std::io::Result<Self> {
        let chaos_home = find_chaos_home()?;
        chaos_pwd::find_chaos_auth_home(&chaos_home)?;
        let mut merged = toml::Value::try_from(ConfigToml::default()).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("failed to serialize default config: {e}"),
            )
        })?;
        let mut cli_layer = crate::config_loader::build_cli_overrides_layer(&cli_overrides);
        crate::config_loader::reject_legacy_global_mcp_servers_in_cli_overrides(&cli_layer)?;
        strip_toml_global_mcp_servers(&mut cli_layer);
        crate::config_loader::merge_toml_values(&mut merged, &cli_layer);
        let config_toml = _deserialize_config_toml_with_base(merged, &chaos_home)?;
        let bootstrap = crate::user_settings::BootstrapConfig::read(&chaos_home)
            .and_then(|bootstrap| bootstrap.resolve(&chaos_home))
            .map_err(std::io::Error::other)?;
        Self::load_config_with_layer_stack(
            config_toml,
            ConfigOverrides::default(),
            chaos_home,
            ConfigLayerStack::default(),
            bootstrap,
        )
    }

    /// Load this config again for a later turn of the same process: the same
    /// home, session flags and profile, at `cwd`, with an optional sandbox mode.
    pub async fn reload_for_turn(
        &self,
        cwd: PathBuf,
        sandbox_mode: Option<SandboxMode>,
        approval_policy: Option<ApprovalPolicy>,
    ) -> std::io::Result<Self> {
        let cli_overrides = self
            .config_layer_stack
            .layers_high_to_low()
            .into_iter()
            .find(|layer| layer.name == ConfigLayerSource::SessionFlags)
            .and_then(|layer| layer.config.as_table())
            .map(|flags| flags.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        ConfigBuilder::default()
            .chaos_home(self.chaos_home.clone())
            .cli_overrides(cli_overrides)
            .harness_overrides(ConfigOverrides {
                cwd: Some(cwd),
                sandbox_mode: sandbox_mode.or(self.sandbox_mode_override),
                approval_policy: approval_policy.or(self.approval_policy_override),
                config_profile: self.active_profile.clone(),
                model_provider: Some(self.model_provider_id.clone()),
                model: self.model.clone(),
                alcatraz_exe: Some(self.alcatraz_exe.clone()),
                base_instructions: self.base_instructions.clone(),
                developer_instructions: self.developer_instructions.clone(),
                compact_prompt: self.compact_prompt.clone(),
                ..Default::default()
            })
            .build()
            .await
    }

    /// Secondary load path for harnesses that need explicit overrides (e.g.
    /// `chaos exec` which always uses `ApprovalPolicy::Headless`).
    pub async fn load_with_cli_overrides_and_harness_overrides(
        cli_overrides: Vec<(String, TomlValue)>,
        harness_overrides: ConfigOverrides,
    ) -> std::io::Result<Self> {
        ConfigBuilder::default()
            .cli_overrides(cli_overrides)
            .harness_overrides(harness_overrides)
            .build()
            .await
    }
}
