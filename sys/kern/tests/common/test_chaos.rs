use std::mem::swap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use chaos_ipc::ProcessId;
use chaos_ipc::config_types::ServiceTier;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::SandboxPolicy;
use chaos_ipc::protocol::SessionConfiguredEvent;
use chaos_ipc::protocol::SessionSource;
use chaos_kern::ChaosAuth;
use chaos_kern::ModelProviderInfo;
use chaos_kern::Process;
use chaos_kern::ProcessTable;
use chaos_kern::built_in_model_providers;
use chaos_kern::config::Config;
use chaos_kern::config::Constrained;
use chaos_kern::models_manager::CollaborationModesConfig;
use chaos_kern::test_support::text_input;
use serde_json::Value;
use tempfile::TempDir;
use wiremock::MockServer;

use crate::load_default_config_for_test;
pub use crate::responses::ApplyPatchModelOutput;
use crate::responses::output_value_to_text;
use crate::responses::start_mock_server;
use crate::streaming_sse::StreamingSseServer;
use crate::user_turn_with_context;
use crate::wait_for_event;
use crate::wait_for_event_match;
use wiremock::Match;
use wiremock::matchers::path_regex;

type ConfigMutator = dyn FnOnce(&mut Config) + Send;
type PreBuildHook = dyn FnOnce(&Path) + Send + 'static;
const TEST_MODEL_WITH_EXPERIMENTAL_TOOLS: &str = "test-serpent";

/// A collection of different ways the model can output an apply_patch call
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShellModelOutput {
    Shell,
    ShellCommand,
    LocalShell,
    // Managed exec has its own set of tests.
}

pub struct TestChaosBuilder {
    config_mutators: Vec<Box<ConfigMutator>>,
    auth: ChaosAuth,
    pre_build_hooks: Vec<Box<PreBuildHook>>,
    home: Option<Arc<TempDir>>,
    collaboration_modes: CollaborationModesConfig,
}

impl TestChaosBuilder {
    /// The mode settings the front end under test starts its sessions with.
    pub fn with_collaboration_modes(mut self, modes: CollaborationModesConfig) -> Self {
        self.collaboration_modes = modes;
        self
    }

    pub fn with_config<T>(mut self, mutator: T) -> Self
    where
        T: FnOnce(&mut Config) + Send + 'static,
    {
        self.config_mutators.push(Box::new(mutator));
        self
    }

    pub fn with_policies(
        self,
        approval_policy: ApprovalPolicy,
        sandbox_policy: SandboxPolicy,
    ) -> Self {
        self.with_config(move |config| {
            config.permissions.approval_policy = Constrained::allow_any(approval_policy);
            config.permissions.sandbox_policy = Constrained::allow_any(sandbox_policy);
        })
    }

    pub fn with_auth(mut self, auth: ChaosAuth) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_model(self, model: &str) -> Self {
        let new_model = model.to_string();
        self.with_config(move |config| {
            config.model = Some(new_model.clone());
        })
    }

    pub fn with_pre_build_hook<F>(mut self, hook: F) -> Self
    where
        F: FnOnce(&Path) + Send + 'static,
    {
        self.pre_build_hooks.push(Box::new(hook));
        self
    }

    pub fn with_home(mut self, home: Arc<TempDir>) -> Self {
        self.home = Some(home);
        self
    }

    fn get_or_create_home(&self) -> anyhow::Result<Arc<TempDir>> {
        let home = match self.home.clone() {
            Some(home) => home,
            None => Arc::new(TempDir::new()?),
        };
        // Storage is never chosen silently; test homes use SQLite inside the home.
        chaos_kern::test_support::bootstrap_sqlite(home.path())?;
        Ok(home)
    }

    pub async fn build(&mut self, server: &wiremock::MockServer) -> anyhow::Result<TestChaos> {
        let home = self.get_or_create_home()?;
        Box::pin(self.build_with_home(server, home, /*resume_from*/ None)).await
    }

    pub async fn build_with_streaming_server(
        &mut self,
        server: &StreamingSseServer,
    ) -> anyhow::Result<TestChaos> {
        let base_url = server.uri();
        let home = self.get_or_create_home()?;
        Box::pin(self.build_with_home_and_base_url(
            format!("{base_url}/v1"),
            home,
            /*resume_from*/ None,
        ))
        .await
    }

    pub async fn resume(
        &mut self,
        server: &wiremock::MockServer,
        home: Arc<TempDir>,
        process_id: ProcessId,
    ) -> anyhow::Result<TestChaos> {
        Box::pin(self.build_with_home(server, home, Some(process_id))).await
    }

    async fn build_with_home(
        &mut self,
        server: &wiremock::MockServer,
        home: Arc<TempDir>,
        resume_from: Option<ProcessId>,
    ) -> anyhow::Result<TestChaos> {
        let base_url = format!("{}/v1", server.uri());
        let (config, cwd) = self.prepare_config(base_url, &home).await?;
        Box::pin(self.build_from_config(config, cwd, home, resume_from)).await
    }

    async fn build_with_home_and_base_url(
        &mut self,
        base_url: String,
        home: Arc<TempDir>,
        resume_from: Option<ProcessId>,
    ) -> anyhow::Result<TestChaos> {
        let (config, cwd) = self.prepare_config(base_url, &home).await?;
        Box::pin(self.build_from_config(config, cwd, home, resume_from)).await
    }

    async fn build_from_config(
        &mut self,
        config: Config,
        cwd: Arc<TempDir>,
        home: Arc<TempDir>,
        resume_from: Option<ProcessId>,
    ) -> anyhow::Result<TestChaos> {
        let auth = self.auth.clone();
        // Integration fixtures point at mock providers and must exercise real
        // discovery/cache refresh. The unit-test constructor intentionally
        // disables automatic refresh for dummy, non-networked control fixtures.
        let process_table = ProcessTable::new(
            &config,
            chaos_kern::test_support::auth_manager_from_auth(auth.clone()),
            SessionSource::Exec,
            self.collaboration_modes,
        );
        let process_table = Arc::new(process_table);

        let new_conversation = match resume_from {
            Some(process_id) => {
                let auth_manager = chaos_kern::test_support::auth_manager_from_auth(auth);
                Box::pin(process_table.resume_process(
                    config.clone(),
                    process_id,
                    auth_manager,
                    /*parent_trace*/ None,
                ))
                .await?
            }
            None => Box::pin(process_table.start_process(config.clone())).await?,
        };

        Ok(TestChaos {
            home,
            cwd,
            config,
            process: new_conversation.process,
            session_configured: new_conversation.session_configured,
            process_table,
        })
    }

    async fn prepare_config(
        &mut self,
        base_url: String,
        home: &TempDir,
    ) -> anyhow::Result<(Config, Arc<TempDir>)> {
        let model_provider = ModelProviderInfo {
            base_url: Some(base_url),
            // These fixtures implement HTTP SSE, not Responses WebSocket v2.
            supports_websockets: false,
            ..built_in_model_providers()["openai"].clone()
        };
        let cwd = Arc::new(TempDir::new()?);
        let mut config = load_default_config_for_test(home).await;
        config.cwd = cwd.path().to_path_buf();
        config.model_provider = model_provider;
        // Prevent real user scripts (~/.config/chaos/scripts/) from loading
        // into test sessions and polluting the tool list.
        config.disable_user_scripts = true;
        for hook in self.pre_build_hooks.drain(..) {
            hook(home.path());
        }
        if let Ok(path) = chaos_which::cargo_bin("chaos") {
            config.alcatraz_exe = path;
        } else if let Ok(exe) = std::env::current_exe()
            && let Some(path) = exe
                .parent()
                .and_then(|parent| parent.parent())
                .map(|parent| parent.join("chaos"))
            && path.is_file()
        {
            config.alcatraz_exe = path;
        }

        let mut mutators = vec![];
        swap(&mut self.config_mutators, &mut mutators);
        for mutator in mutators {
            mutator(&mut config);
        }
        ensure_test_model_catalog(&mut config)?;

        Ok((config, cwd))
    }
}

fn ensure_test_model_catalog(config: &mut Config) -> Result<()> {
    if config.model.as_deref() != Some(TEST_MODEL_WITH_EXPERIMENTAL_TOOLS)
        || config.model_catalog.is_some()
    {
        return Ok(());
    }

    let mut model = chaos_kern::test_support::test_model_info(TEST_MODEL_WITH_EXPERIMENTAL_TOOLS);
    model.experimental_supported_tools = vec![
        "test_sync_tool".to_string(),
        "read_file".to_string(),
        "grep_files".to_string(),
        "list_dir".to_string(),
    ];
    config.model_catalog = Some(chaos_ipc::openai_models::ModelsResponse {
        models: vec![model],
    });
    Ok(())
}

pub struct TestChaos {
    pub home: Arc<TempDir>,
    pub cwd: Arc<TempDir>,
    pub process: Arc<Process>,
    pub session_configured: SessionConfiguredEvent,
    pub config: Config,
    pub process_table: Arc<ProcessTable>,
}

impl TestChaos {
    pub fn cwd_path(&self) -> &Path {
        self.cwd.path()
    }

    pub fn chaos_home_path(&self) -> &Path {
        self.config.chaos_home.as_path()
    }

    pub fn workspace_path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.cwd_path().join(rel)
    }

    pub async fn submit_turn(&self, prompt: &str) -> Result<()> {
        self.submit_turn_with_policies(prompt, ApprovalPolicy::Headless, SandboxPolicy::RootAccess)
            .await
    }

    pub async fn submit_turn_with_policy(
        &self,
        prompt: &str,
        sandbox_policy: SandboxPolicy,
    ) -> Result<()> {
        self.submit_turn_with_policies(prompt, ApprovalPolicy::Headless, sandbox_policy)
            .await
    }

    pub async fn submit_turn_with_service_tier(
        &self,
        prompt: &str,
        service_tier: Option<ServiceTier>,
    ) -> Result<()> {
        self.submit_turn_with_context(
            prompt,
            ApprovalPolicy::Headless,
            SandboxPolicy::RootAccess,
            Some(service_tier),
        )
        .await
    }

    pub async fn submit_turn_with_policies(
        &self,
        prompt: &str,
        approval_policy: ApprovalPolicy,
        sandbox_policy: SandboxPolicy,
    ) -> Result<()> {
        self.submit_turn_with_context(
            prompt,
            approval_policy,
            sandbox_policy,
            /*service_tier*/ None,
        )
        .await
    }

    pub async fn start_turn_with_policies(
        &self,
        prompt: &str,
        approval_policy: ApprovalPolicy,
        sandbox_policy: SandboxPolicy,
    ) -> Result<()> {
        self.start_turn_with_context(
            prompt,
            approval_policy,
            sandbox_policy,
            /*service_tier*/ None,
        )
        .await
    }

    async fn start_turn_with_context(
        &self,
        prompt: &str,
        approval_policy: ApprovalPolicy,
        sandbox_policy: SandboxPolicy,
        service_tier: Option<Option<ServiceTier>>,
    ) -> Result<()> {
        self.process
            .submit(user_turn_with_context(
                text_input(prompt),
                self.cwd.path(),
                approval_policy,
                &sandbox_policy,
                self.session_configured.model.clone(),
                service_tier,
                /*collaboration_mode*/ None,
            ))
            .await?;
        Ok(())
    }

    async fn submit_turn_with_context(
        &self,
        prompt: &str,
        approval_policy: ApprovalPolicy,
        sandbox_policy: SandboxPolicy,
        service_tier: Option<Option<ServiceTier>>,
    ) -> Result<()> {
        self.start_turn_with_context(prompt, approval_policy, sandbox_policy, service_tier)
            .await?;

        let turn_id = wait_for_event_match(&self.process, |event| match event {
            EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
            _ => None,
        })
        .await;
        wait_for_event(&self.process, |event| match event {
            EventMsg::TurnComplete(event) => event.turn_id == turn_id,
            _ => false,
        })
        .await;
        Ok(())
    }
}

pub struct TestChaosHarness {
    server: MockServer,
    test: TestChaos,
}

impl TestChaosHarness {
    pub async fn new() -> Result<Self> {
        Self::with_builder(test_chaos()).await
    }

    pub async fn with_config(mutator: impl FnOnce(&mut Config) + Send + 'static) -> Result<Self> {
        Self::with_builder(test_chaos().with_config(mutator)).await
    }

    pub async fn with_builder(mut builder: TestChaosBuilder) -> Result<Self> {
        let server = start_mock_server().await;
        let test = builder.build(&server).await?;
        Ok(Self { server, test })
    }

    pub fn server(&self) -> &MockServer {
        &self.server
    }

    pub fn test(&self) -> &TestChaos {
        &self.test
    }

    pub fn cwd(&self) -> &Path {
        self.test.cwd_path()
    }

    pub fn path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.test.workspace_path(rel)
    }

    pub async fn submit(&self, prompt: &str) -> Result<()> {
        self.test.submit_turn(prompt).await
    }

    pub async fn submit_with_policy(
        &self,
        prompt: &str,
        sandbox_policy: SandboxPolicy,
    ) -> Result<()> {
        self.test
            .submit_turn_with_policy(prompt, sandbox_policy)
            .await
    }

    pub async fn request_bodies(&self) -> Vec<Value> {
        let path_matcher = path_regex(".*/responses$");
        self.server
            .received_requests()
            .await
            .expect("mock server should not fail")
            .into_iter()
            .filter(|req| path_matcher.matches(req))
            .map(|req| {
                req.body_json::<Value>()
                    .expect("request body to be valid JSON")
            })
            .collect()
    }

    pub async fn function_call_output_value(&self, call_id: &str) -> Value {
        let bodies = self.request_bodies().await;
        function_call_output(&bodies, call_id).clone()
    }

    pub async fn function_call_stdout(&self, call_id: &str) -> String {
        self.function_call_output_value(call_id)
            .await
            .get("output")
            .and_then(Value::as_str)
            .expect("output string")
            .to_string()
    }

    pub async fn custom_tool_call_output(&self, call_id: &str) -> String {
        let bodies = self.request_bodies().await;
        custom_tool_call_output_text(&bodies, call_id)
    }

    pub async fn apply_patch_output(
        &self,
        call_id: &str,
        output_type: ApplyPatchModelOutput,
    ) -> String {
        match output_type {
            // The OpenAI-compat representer converts CustomToolCallOutput →
            // FunctionCallOutput on the wire, so Freeform outputs appear in
            // request bodies as function_call_output, not custom_tool_call_output.
            ApplyPatchModelOutput::Freeform
            | ApplyPatchModelOutput::Function
            | ApplyPatchModelOutput::Shell
            | ApplyPatchModelOutput::ShellViaHeredoc
            | ApplyPatchModelOutput::ShellCommandViaHeredoc => {
                self.function_call_stdout(call_id).await
            }
        }
    }
}

fn output_item<'a>(bodies: &'a [Value], item_type: &str, call_id: &str) -> &'a Value {
    for body in bodies {
        if let Some(items) = body.get("input").and_then(Value::as_array) {
            for item in items {
                if item.get("type").and_then(Value::as_str) == Some(item_type)
                    && item.get("call_id").and_then(Value::as_str) == Some(call_id)
                {
                    return item;
                }
            }
        }
    }
    panic!("{item_type} {call_id} not found");
}

fn custom_tool_call_output<'a>(bodies: &'a [Value], call_id: &str) -> &'a Value {
    output_item(bodies, "custom_tool_call_output", call_id)
}

fn custom_tool_call_output_text(bodies: &[Value], call_id: &str) -> String {
    let output = custom_tool_call_output(bodies, call_id)
        .get("output")
        .unwrap_or_else(|| panic!("custom_tool_call_output {call_id} missing output"));
    output_value_to_text(output)
        .unwrap_or_else(|| panic!("custom_tool_call_output {call_id} missing text output"))
}

fn function_call_output<'a>(bodies: &'a [Value], call_id: &str) -> &'a Value {
    output_item(bodies, "function_call_output", call_id)
}

pub fn test_chaos() -> TestChaosBuilder {
    TestChaosBuilder {
        config_mutators: vec![],
        auth: ChaosAuth::from_api_key("dummy"),
        pre_build_hooks: vec![],
        home: None,
        collaboration_modes: CollaborationModesConfig::default(),
    }
}

#[cfg(test)]
mod tests;
