//! Root of the `chaos-kern` library.

// Prevent accidental direct writes to stdout/stderr in library code. All
// user-visible output must go through the appropriate abstraction (e.g.,
// the TUI or the tracing stack).
#![deny(clippy::print_stdout, clippy::print_stderr)]

// Force-link catalog module crates so the linker preserves their
// `inventory::submit!` registrations. Without these references the linker
// may drop the object files and `inventory::iter` will not discover the
// static CatalogRegistration entries.
extern crate chaos_arsenal;
extern crate chaos_cron;

#[cfg(test)]
#[macro_use]
mod test_skip;

pub mod activity;
pub mod api_bridge;
mod apply_patch;
mod arc_monitor;
mod async_breaker;
pub mod auth;
pub mod builtin_mcp_resources;
pub(crate) mod catalog;
pub mod chaos;
mod clamp_bridge;
pub mod clamp_egress;
mod clamp_wiretap;
mod client;
mod client_common;
pub(crate) mod collaboration_modes;
pub use chaos::SteerInputError;
mod distill_remote;
mod process;
mod recall;
pub mod recall_admin;
pub mod reflex;
pub use process::Process;
pub use process::ProcessConfigSnapshot;
pub use process::TurnSubmission;
pub use process::WorkflowOwner;
pub use process::WorkflowScope;
pub use process::{EditorFileAccess, EditorFileFuture, EditorFileScope};
pub use process::{ProcessControlError, ProcessMode, ProcessSessionControls};
mod chaos_delegate;
mod command_canonicalization;
pub mod config;
pub mod config_loader;
mod context_manager;
pub mod hooks;
mod human_approval;
pub mod import_admin;
pub mod inference;
pub mod trust_admin;
pub mod user_documents;
pub mod user_settings;
mod contextual_user_message {
    pub use chaos_context::contextual_user_message::*;
}
pub mod custom_prompts;
mod developer_instructions;
pub mod env;
mod environment_context;
pub mod error;
pub mod exec;
pub mod exec_env;
mod exec_policy;
mod file_watcher;
mod flags;
pub mod git_info;
mod goal;
pub mod host_notice;
pub mod invocation;
mod lua_hooks;
mod machine_recovery;
pub mod machine_status;
mod machine_warnings;

pub mod background_recovery;
mod background_tasks;
mod internal_tasks;
pub mod landlock;
pub mod mcp;
pub mod mcp_admin;
mod mcp_manage_tools;
mod mcp_registry;
mod mcp_tool_approval_templates;
mod minions;
pub mod models_manager;
mod network_policy_decision;
pub mod network_proxy_loader;
mod original_image_detail;
mod planning_consolidation;
pub use chaos_mcp_runtime::manager::SandboxState;
pub use text_encoding::bytes_to_string_smart;
mod mcp_tool_call;
pub mod mention_syntax;
mod message_history;
mod model_identity_registry;
mod model_provider_info;
pub(crate) mod modes;
pub mod path_utils;
mod sandbox_tags;
pub mod sandboxing;
mod scheduled_exec;
mod session_prefix;
mod stream_events_utils;
pub mod test_support;
mod text_encoding;
pub mod token_data;
mod traits_impl;
mod truncate {
    pub use chaos_context::allotment::*;
}
pub use client::X_RESPONSESAPI_INCLUDE_TIMING_METRICS_HEADER;
pub use model_provider_info::ModelProviderInfo;
pub use model_provider_info::OPENAI_DEFAULT_BASE_URL;
pub use model_provider_info::OPENAI_PROVIDER_ID;
pub use model_provider_info::ProviderAuthCapabilities;
pub use model_provider_info::ProviderAuthMethod;
pub use model_provider_info::WireApi;
pub use model_provider_info::built_in_model_providers;
pub use model_provider_info::create_oss_provider_with_base_url;
mod event_mapping {
    pub use chaos_context::event_mapping::*;
}
mod process_table;
mod prompt_images;
mod prompt_template;
mod protected_context;
mod response_debug_context;
pub mod review_format;
pub mod review_prompts;
mod review_provenance;
pub mod reviewer_orchestration;
pub mod web_search {
    pub use chaos_context::web_search::*;
}
pub use process_table::NewProcess;
pub use process_table::ProcessTable;
// Re-export common auth types for workspace consumers
pub use auth::AuthManager;
pub use auth::ChaosAuth;
pub mod default_client;
mod rollout;
mod run_observer;
pub mod runtime_db;
pub(crate) mod safety;
pub mod saved_selection;
pub mod shell;
pub mod shell_environment;
pub mod spawn;
mod tools;
pub mod turn_diff_tracker;
mod turn_metadata;
mod turn_scope;
mod turn_timing;
pub use rollout::INTERACTIVE_SESSION_SOURCES;
pub use rollout::ProcessItem;
pub use rollout::ProcessSortKey;
pub use rollout::ProcessesPage;
pub use rollout::RolloutRecorder;
pub use rollout::RolloutRecorderParams;
pub use rollout::SessionMeta;
pub use rollout::find_process_id_by_name;
pub use rollout::find_process_name_by_id;
pub use rollout::find_process_names_by_ids;
pub use rollout::health::PersistenceHealth;
pub use rollout::health::PersistenceStatus;
pub use rollout::health::RuntimeStorageBackend;
pub use rollout::health::persistence_health;
pub use rollout::health::runtime_storage_backend;
pub use rollout::health::subscribe_persistence_status;
pub use rollout::list::Cursor;
pub use rollout::list::parse_cursor;
pub use rollout::policy::EventPersistenceMode;
pub use rollout::recorder::journal_client_for;
pub use turn_scope::TurnScope;
/// Returns the built-in persona catalog (excludes operational roles like default/scout/task).
pub fn list_personas() -> &'static std::collections::BTreeMap<String, config::AgentRoleConfig> {
    minions::role::built_in::personas()
}
mod function_tool;
mod state;
mod tasks;
mod user_shell_command;
pub mod util;
pub(crate) use chaos_ipc::protocol;
pub(crate) use chaos_sh::bash;
pub(crate) use chaos_sh::is_dangerous_command;
pub(crate) use chaos_sh::is_safe_command;
pub(crate) use chaos_sh::parse_command;

pub use client::ModelClient;
pub use client::ModelClientSession;
pub use client::X_CODEX_BETA_FEATURES_HEADER;
pub use client::X_CODEX_TURN_METADATA_HEADER;
pub use client::X_CODEX_TURN_STATE_HEADER;
pub use client_common::Prompt;
pub use client_common::REVIEW_PROMPT;
pub use client_common::ResponseEvent;
pub use client_common::ResponseStream;
pub use distill::content_items_to_text;
pub use event_mapping::parse_turn_item;
pub use exec_policy::ExecPolicyError;
pub use exec_policy::check_execpolicy_for_warnings;
pub use exec_policy::format_exec_policy_error_with_source;
pub use exec_policy::load_exec_policy;
pub use file_watcher::FileWatcherEvent;
pub use mcp_manage_tools::McpAddServerParams;
pub use mcp_manage_tools::McpServerActionParams;
pub use mcp_manage_tools::add_server_to_dot_mcp_json;
pub use mcp_manage_tools::project_mcp_json_path_for_cwd;
pub use mcp_manage_tools::project_server_action;
pub use mcp_manage_tools::project_server_names;
pub use safety::get_platform_sandbox;
pub use turn_metadata::build_turn_metadata_header;
pub mod distill;
pub mod otel_init;
