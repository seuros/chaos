use super::*;
use crate::config_loader::AssetFolder;
use crate::config_loader::AssetScope;
use crate::config_loader::ConfigLayerStack;
use crate::config_loader::ConfigRequirements;
use crate::config_loader::ConfigRequirementsToml;
use chaos_ipc::permissions::VfsAccessMode;
use chaos_ipc::permissions::VfsEntry;
use chaos_ipc::permissions::VfsPath;
use chaos_ipc::permissions::VfsSpecialPath;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::GranularApprovalConfig;
use chaos_realpath::AbsolutePathBuf;
use chaos_sysctl::assets::RULES_DIR_NAME;
use pretty_assertions::assert_eq;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::tempdir;

fn asset_folder(scope: AssetScope, dir: &Path) -> AssetFolder {
    AssetFolder::new(
        scope,
        AbsolutePathBuf::from_absolute_path(dir).expect("absolute asset folder"),
    )
}

/// A bootstrapped home: stored user rules are read from its database.
fn bootstrapped_home() -> tempfile::TempDir {
    let home = tempdir().expect("create home");
    crate::test_support::bootstrap_sqlite(home.path()).expect("bootstrap home");
    home
}

fn config_stack_for_folders(folders: Vec<AssetFolder>) -> ConfigLayerStack {
    ConfigLayerStack::new(
        Vec::new(),
        ConfigRequirements::default(),
        ConfigRequirementsToml::default(),
    )
    .expect("ConfigLayerStack")
    .with_asset_folders(folders)
}

/// A trusted project `.chaos` folder: rules are restrictions-only.
fn config_stack_for_dot_codex_folder(dot_codex_folder: &Path) -> ConfigLayerStack {
    config_stack_for_folders(vec![asset_folder(AssetScope::Project, dot_codex_folder)])
}

fn host_absolute_path(segments: &[&str]) -> String {
    let mut path = PathBuf::from("/");
    for segment in segments {
        path.push(segment);
    }
    path.to_string_lossy().into_owned()
}

fn host_program_path(name: &str) -> String {
    host_absolute_path(&["usr", "bin", name])
}

fn lua_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn read_only_vfs_policy() -> VfsPolicy {
    VfsPolicy::restricted(vec![VfsEntry {
        path: VfsPath::Special {
            value: VfsSpecialPath::Root,
        },
        access: VfsAccessMode::Read,
    }])
}

fn unrestricted_vfs_policy() -> VfsPolicy {
    VfsPolicy::unrestricted()
}

#[tokio::test]
async fn returns_empty_policy_when_no_policy_files_exist() {
    let temp_dir = tempdir().expect("create temp dir");
    let config_stack = config_stack_for_dot_codex_folder(temp_dir.path());

    let home = bootstrapped_home();
    let manager = ExecPolicyManager::load(&config_stack, home.path())
        .await
        .expect("manager result");
    let policy = manager.current();

    let commands = [vec!["rm".to_string()]];
    assert_eq!(
        Evaluation {
            decision: Decision::Allow,
            matched_rules: vec![RuleMatch::HeuristicsRuleMatch {
                command: vec!["rm".to_string()],
                decision: Decision::Allow
            }],
        },
        policy.check_multiple(commands.iter(), &|_| Decision::Allow)
    );
    assert!(!temp_dir.path().join(RULES_DIR_NAME).exists());
}

#[tokio::test]
async fn collect_policy_files_returns_empty_when_dir_missing() {
    let temp_dir = tempdir().expect("create temp dir");

    let policy_dir = temp_dir.path().join(RULES_DIR_NAME);
    let files = collect_policy_files(&policy_dir)
        .await
        .expect("collect policy files");

    assert!(files.is_empty());
}

#[tokio::test]
async fn format_exec_policy_error_with_source_renders_range() {
    let temp_dir = tempdir().expect("create temp dir");
    let config_stack = config_stack_for_dot_codex_folder(temp_dir.path());
    let policy_dir = temp_dir.path().join(RULES_DIR_NAME);
    fs::create_dir_all(&policy_dir).expect("create policy dir");
    let broken_path = policy_dir.join("broken.decrees");
    fs::write(
        &broken_path,
        r#"prefix_rule {
    pattern = {"tmux capture-pane"},
    decision = "allow",
    match = {"tmux capture-pane -p"},
}"#,
    )
    .expect("write broken policy file");

    let home = bootstrapped_home();
    let err = load_exec_policy(&config_stack, home.path())
        .await
        .expect_err("expected parse error");
    let rendered = format_exec_policy_error_with_source(&err);

    assert!(rendered.contains("broken.decrees"));
    assert!(
        rendered.contains("on or around line")
            || rendered.contains("unexpected")
            || rendered.contains("expected every example to match at least one rule"),
        "rendered parse error should include source context, got: {rendered}"
    );
}

#[test]
fn parse_lua_line_from_message_extracts_path_and_line() {
    let parsed = parse_lua_line_from_message(
        r#"[string "/tmp/default.decrees"]:143: unexpected symbol near 'end'"#,
    )
    .expect("parse should succeed");

    assert_eq!(parsed.0, PathBuf::from("/tmp/default.decrees"));
    assert_eq!(parsed.1, 143);
}

#[test]
fn parse_lua_line_from_message_rejects_zero_line() {
    let parsed = parse_lua_line_from_message(
        r#"[string "/tmp/default.decrees"]:0: unexpected symbol near 'end'"#,
    );
    assert_eq!(parsed, None);
}

#[tokio::test]
async fn loads_policies_from_policy_subdirectory() {
    let temp_dir = tempdir().expect("create temp dir");
    let config_stack = config_stack_for_dot_codex_folder(temp_dir.path());
    let policy_dir = temp_dir.path().join(RULES_DIR_NAME);
    fs::create_dir_all(&policy_dir).expect("create policy dir");
    fs::write(
        policy_dir.join("deny.decrees"),
        r#"prefix_rule {pattern={"rm"}, decision="forbidden"}"#,
    )
    .expect("write policy file");

    let home = bootstrapped_home();
    let policy = load_exec_policy(&config_stack, home.path())
        .await
        .expect("policy result");
    let command = [vec!["rm".to_string()]];
    assert_eq!(
        Evaluation {
            decision: Decision::Forbidden,
            matched_rules: vec![RuleMatch::PrefixRuleMatch {
                matched_prefix: vec!["rm".to_string()],
                decision: Decision::Forbidden,
                resolved_program: None,
                justification: None,
            }],
        },
        policy.check_multiple(command.iter(), &|_| Decision::Allow)
    );
}

#[tokio::test]
async fn merges_requirements_exec_policy_network_rules() -> anyhow::Result<()> {
    let temp_dir = tempdir()?;

    let mut requirements_exec_policy = Policy::empty();
    requirements_exec_policy.add_network_rule(
        "blocked.example.com",
        chaos_selinux::NetworkRuleProtocol::Https,
        Decision::Forbidden,
        None,
    )?;

    let requirements = ConfigRequirements {
        exec_policy: Some(chaos_sysctl::Sourced::new(
            chaos_sysctl::RequirementsExecPolicy::new(requirements_exec_policy),
            chaos_sysctl::RequirementSource::Unknown,
        )),
        ..ConfigRequirements::default()
    };
    let config_stack =
        ConfigLayerStack::new(Vec::new(), requirements, ConfigRequirementsToml::default())?
            .with_asset_folders(vec![asset_folder(AssetScope::Project, temp_dir.path())]);

    let home = bootstrapped_home();
    let policy = load_exec_policy(&config_stack, home.path()).await?;
    let (allowed, denied) = policy.compiled_network_domains();

    assert!(allowed.is_empty());
    assert_eq!(denied, vec!["blocked.example.com".to_string()]);
    Ok(())
}

#[tokio::test]
async fn preserves_host_executables_when_requirements_overlay_is_present() -> anyhow::Result<()> {
    let temp_dir = tempdir()?;
    let policy_dir = temp_dir.path().join(RULES_DIR_NAME);
    fs::create_dir_all(&policy_dir)?;
    let git_path = host_absolute_path(&["usr", "bin", "git"]);
    let git_path_literal = lua_string(&git_path);
    fs::write(
        policy_dir.join("host.decrees"),
        format!(
            r#"
host_executable {{name = "git", paths = {{"{git_path_literal}"}}}}
"#
        ),
    )?;

    let mut requirements_exec_policy = Policy::empty();
    requirements_exec_policy.add_network_rule(
        "blocked.example.com",
        chaos_selinux::NetworkRuleProtocol::Https,
        Decision::Forbidden,
        None,
    )?;

    let requirements = ConfigRequirements {
        exec_policy: Some(chaos_sysctl::Sourced::new(
            chaos_sysctl::RequirementsExecPolicy::new(requirements_exec_policy),
            chaos_sysctl::RequirementSource::Unknown,
        )),
        ..ConfigRequirements::default()
    };
    // Only administrator folders may define host executable identities.
    let config_stack =
        ConfigLayerStack::new(Vec::new(), requirements, ConfigRequirementsToml::default())?
            .with_asset_folders(vec![asset_folder(AssetScope::Admin, temp_dir.path())]);

    let home = bootstrapped_home();
    let policy = load_exec_policy(&config_stack, home.path()).await?;

    assert_eq!(
        policy
            .host_executables()
            .get("git")
            .expect("missing git host executable")
            .as_ref(),
        [AbsolutePathBuf::try_from(git_path)?]
    );
    Ok(())
}

#[tokio::test]
async fn ignores_policies_outside_policy_dir() {
    let temp_dir = tempdir().expect("create temp dir");
    let config_stack = config_stack_for_dot_codex_folder(temp_dir.path());
    fs::write(
        temp_dir.path().join("root.decrees"),
        r#"prefix_rule {pattern={"ls"}, decision="prompt"}"#,
    )
    .expect("write policy file");

    let home = bootstrapped_home();
    let policy = load_exec_policy(&config_stack, home.path())
        .await
        .expect("policy result");
    let command = [vec!["ls".to_string()]];
    assert_eq!(
        Evaluation {
            decision: Decision::Allow,
            matched_rules: vec![RuleMatch::HeuristicsRuleMatch {
                command: vec!["ls".to_string()],
                decision: Decision::Allow
            }],
        },
        policy.check_multiple(command.iter(), &|_| Decision::Allow)
    );
}

#[tokio::test]
async fn ignores_rules_from_untrusted_project_layers() -> anyhow::Result<()> {
    let project_dir = tempdir()?;
    let policy_dir = project_dir.path().join(RULES_DIR_NAME);
    fs::create_dir_all(&policy_dir)?;
    fs::write(
        policy_dir.join("untrusted.decrees"),
        r#"prefix_rule {pattern={"ls"}, decision="forbidden"}"#,
    )?;

    let project_dot_codex_folder = AbsolutePathBuf::from_absolute_path(project_dir.path())?;
    let config_stack = config_stack_for_folders(vec![AssetFolder::disabled(
        AssetScope::Project,
        project_dot_codex_folder,
        "marked untrusted",
    )]);

    let home = bootstrapped_home();
    let policy = load_exec_policy(&config_stack, home.path()).await?;

    assert_eq!(
        Evaluation {
            decision: Decision::Allow,
            matched_rules: vec![RuleMatch::HeuristicsRuleMatch {
                command: vec!["ls".to_string()],
                decision: Decision::Allow,
            }],
        },
        policy.check_multiple([vec!["ls".to_string()]].iter(), &|_| Decision::Allow)
    );
    Ok(())
}

#[tokio::test]
async fn loads_policies_from_multiple_config_layers() -> anyhow::Result<()> {
    let home = tempdir()?;
    crate::test_support::seed_user_rule(
        home.path(),
        "user",
        r#"prefix_rule {pattern={"rm"}, decision="forbidden"}"#,
    )
    .await?;
    let project_dir = tempdir()?;

    let project_policy_dir = project_dir.path().join(RULES_DIR_NAME);
    fs::create_dir_all(&project_policy_dir)?;
    fs::write(
        project_policy_dir.join("project.decrees"),
        r#"prefix_rule {pattern={"ls"}, decision="prompt"}"#,
    )?;

    let config_stack =
        config_stack_for_folders(vec![asset_folder(AssetScope::Project, project_dir.path())]);

    let policy = load_exec_policy(&config_stack, home.path()).await?;

    assert_eq!(
        Evaluation {
            decision: Decision::Forbidden,
            matched_rules: vec![RuleMatch::PrefixRuleMatch {
                matched_prefix: vec!["rm".to_string()],
                decision: Decision::Forbidden,
                resolved_program: None,
                justification: None,
            }],
        },
        policy.check_multiple([vec!["rm".to_string()]].iter(), &|_| Decision::Allow)
    );
    assert_eq!(
        Evaluation {
            decision: Decision::Prompt,
            matched_rules: vec![RuleMatch::PrefixRuleMatch {
                matched_prefix: vec!["ls".to_string()],
                decision: Decision::Prompt,
                resolved_program: None,
                justification: None,
            }],
        },
        policy.check_multiple([vec!["ls".to_string()]].iter(), &|_| Decision::Allow)
    );
    Ok(())
}

#[tokio::test]
async fn stored_rules_cannot_grant() -> anyhow::Result<()> {
    let home = bootstrapped_home();
    let err = crate::test_support::seed_user_rule(
        home.path(),
        "grant",
        r#"prefix_rule {pattern={"ls"}, decision="allow"}"#,
    )
    .await
    .expect_err("allow rules are not user rules");
    assert!(
        err.to_string().contains("administrator policy"),
        "unexpected error: {err}"
    );

    crate::test_support::seed_user_rule(
        home.path(),
        "deny",
        r#"prefix_rule {pattern={"rm"}, decision="forbidden"}"#,
    )
    .await?;
    let config_stack = config_stack_for_folders(Vec::new());

    let policy = load_exec_policy(&config_stack, home.path()).await?;

    // Nothing grants `ls`: heuristics decide instead.
    assert_eq!(
        Evaluation {
            decision: Decision::Prompt,
            matched_rules: vec![RuleMatch::HeuristicsRuleMatch {
                command: vec!["ls".to_string()],
                decision: Decision::Prompt,
            }],
        },
        policy.check_multiple([vec!["ls".to_string()]].iter(), &|_| Decision::Prompt)
    );
    assert_eq!(
        Evaluation {
            decision: Decision::Forbidden,
            matched_rules: vec![RuleMatch::PrefixRuleMatch {
                matched_prefix: vec!["rm".to_string()],
                decision: Decision::Forbidden,
                resolved_program: None,
                justification: None,
            }],
        },
        policy.check_multiple([vec!["rm".to_string()]].iter(), &|_| Decision::Allow)
    );
    Ok(())
}

#[tokio::test]
async fn evaluates_bash_lc_inner_commands() {
    let policy_src = r#"
prefix_rule {pattern={"rm"}, decision="forbidden"}
"#;
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", policy_src)
        .expect("parse policy");
    let policy = Arc::new(parser.build());

    let forbidden_script = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "rm -rf /some/important/folder".to_string(),
    ];

    let manager = ExecPolicyManager::new(policy);
    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &forbidden_script,
            approval_policy: ApprovalPolicy::Interactive,
            vfs_policy: &unrestricted_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::Forbidden {
            reason: concat!(
                "`bash -lc 'rm -rf /some/important/folder'` rejected: ",
                "policy forbids commands starting with `rm`"
            )
            .to_string()
        }
    );
}

#[test]
fn commands_for_exec_policy_falls_back_for_empty_shell_script() {
    let command = vec!["bash".to_string(), "-lc".to_string(), "".to_string()];

    let (sequence, complex) = commands_for_exec_policy(&command);
    assert_eq!((sequence.commands, complex), (vec![command], false));
}

#[test]
fn commands_for_exec_policy_falls_back_for_whitespace_shell_script() {
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "  \n\t  ".to_string(),
    ];

    let (sequence, complex) = commands_for_exec_policy(&command);
    assert_eq!((sequence.commands, complex), (vec![command], false));
}

#[tokio::test]
async fn evaluates_heredoc_script_against_prefix_rules() {
    let policy_src = r#"prefix_rule {pattern={"python3"}, decision="allow"}"#;
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", policy_src)
        .expect("parse policy");
    let policy = Arc::new(parser.build());
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "python3 <<'PY'\nprint('hello')\nPY".to_string(),
    ];

    let requirement = ExecPolicyManager::new(policy)
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Interactive,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::Skip {
            bypass_sandbox: true,
            proposed_execpolicy_amendment: None,
        }
    );
}

#[tokio::test]
async fn omits_auto_amendment_for_heredoc_fallback_prompts() {
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "python3 <<'PY'\nprint('hello')\nPY".to_string(),
    ];

    let requirement = ExecPolicyManager::default()
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Supervised,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: None,
        }
    );
}

#[tokio::test]
async fn drops_requested_amendment_for_heredoc_fallback_prompts_when_it_wont_match() {
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "python3 <<'PY'\nprint('hello')\nPY".to_string(),
    ];
    let requested_prefix = vec!["python3".to_string(), "-m".to_string(), "pip".to_string()];

    let requirement = ExecPolicyManager::default()
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Supervised,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: Some(requested_prefix.clone()),
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: None,
        }
    );
}

#[tokio::test]
async fn justification_is_included_in_forbidden_exec_approval_requirement() {
    let policy_src = r#"
prefix_rule {
    pattern={"rm"},
    decision="forbidden",
    justification="destructive command",
}
"#;
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", policy_src)
        .expect("parse policy");
    let policy = Arc::new(parser.build());

    let manager = ExecPolicyManager::new(policy);
    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &[
                "rm".to_string(),
                "-rf".to_string(),
                "/some/important/folder".to_string(),
            ],
            approval_policy: ApprovalPolicy::Interactive,
            vfs_policy: &unrestricted_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::Forbidden {
            reason: "`rm -rf /some/important/folder` rejected: destructive command".to_string()
        }
    );
}

#[tokio::test]
async fn exec_approval_requirement_prefers_execpolicy_match() {
    let policy_src = r#"prefix_rule {pattern={"rm"}, decision="prompt"}"#;
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", policy_src)
        .expect("parse policy");
    let policy = Arc::new(parser.build());
    let command = vec!["rm".to_string()];

    let manager = ExecPolicyManager::new(policy);
    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Interactive,
            vfs_policy: &unrestricted_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: Some("`rm` requires approval by policy".to_string()),
            proposed_execpolicy_amendment: None,
        }
    );
}

#[tokio::test]
async fn absolute_path_exec_approval_requirement_matches_host_executable_rules() {
    let git_path = host_program_path("git");
    let git_path_literal = lua_string(&git_path);
    let policy_src = format!(
        r#"
host_executable {{name = "git", paths = {{"{git_path_literal}"}}}}
prefix_rule {{pattern={{"git"}}, decision="allow"}}
"#
    );
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", &policy_src)
        .expect("parse policy");
    let manager = ExecPolicyManager::new(Arc::new(parser.build()));
    let command = vec![git_path, "status".to_string()];

    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Supervised,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::Skip {
            bypass_sandbox: true,
            proposed_execpolicy_amendment: None,
        }
    );
}

#[tokio::test]
async fn absolute_path_exec_approval_requirement_ignores_disallowed_host_executable_paths() {
    let allowed_git_path = host_program_path("git");
    let disallowed_git_path = host_absolute_path(&["opt", "homebrew", "bin", "git"]);
    let allowed_git_path_literal = lua_string(&allowed_git_path);
    let policy_src = format!(
        r#"
host_executable {{name = "git", paths = {{"{allowed_git_path_literal}"}}}}
prefix_rule {{pattern={{"git"}}, decision="prompt"}}
"#
    );
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", &policy_src)
        .expect("parse policy");
    let manager = ExecPolicyManager::new(Arc::new(parser.build()));
    let command = vec![disallowed_git_path, "status".to_string()];

    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Supervised,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::Skip {
            bypass_sandbox: false,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(command)),
        }
    );
}

#[tokio::test]
async fn requested_prefix_rule_can_approve_absolute_path_commands() {
    let command = vec![
        host_program_path("cargo"),
        "install".to_string(),
        "cargo-insta".to_string(),
    ];
    let manager = ExecPolicyManager::default();

    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Supervised,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: Some(vec!["cargo".to_string(), "install".to_string()]),
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(vec![
                "cargo".to_string(),
                "install".to_string(),
            ])),
        }
    );
}

#[tokio::test]
async fn exec_approval_requirement_respects_approval_policy() {
    let policy_src = r#"prefix_rule {pattern={"rm"}, decision="prompt"}"#;
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", policy_src)
        .expect("parse policy");
    let policy = Arc::new(parser.build());
    let command = vec!["rm".to_string()];

    let manager = ExecPolicyManager::new(policy);
    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: &unrestricted_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::Forbidden {
            reason: PROMPT_CONFLICT_REASON.to_string()
        }
    );
}

#[test]
fn unmatched_granular_policy_still_prompts_for_restricted_sandbox_escalation() {
    let command = vec!["madeup-cmd".to_string()];

    assert_eq!(
        Decision::Prompt,
        render_decision_for_unmatched_command(
            ApprovalPolicy::Granular(GranularApprovalConfig {
                sandbox_approval: true,
                rules: true,
                request_permissions: true,
                mcp_elicitations: true,
            }),
            &read_only_vfs_policy(),
            &command,
            SandboxPermissions::RequireEscalated,
            false,
            &[],
        )
    );
}

#[test]
fn unmatched_on_request_uses_split_filesystem_policy_for_escalation_prompts() {
    let command = vec!["madeup-cmd".to_string()];
    let restricted_file_system_policy = VfsPolicy::restricted(vec![]);

    assert_eq!(
        Decision::Prompt,
        render_decision_for_unmatched_command(
            ApprovalPolicy::Interactive,
            &restricted_file_system_policy,
            &command,
            SandboxPermissions::RequireEscalated,
            false,
            &[],
        )
    );
}

#[tokio::test]
async fn exec_approval_rejects_unmatched_escalation_when_granular_sandbox_is_off() {
    let command = vec!["madeup-cmd".to_string()];

    let requirement = ExecPolicyManager::default()
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Granular(GranularApprovalConfig {
                sandbox_approval: false,
                rules: true,
                request_permissions: true,
                mcp_elicitations: true,
            }),
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::RequireEscalated,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::Forbidden {
            reason: REJECT_SANDBOX_APPROVAL_REASON.to_string(),
        }
    );
}

#[tokio::test]
async fn mixed_rule_and_sandbox_prompt_prioritizes_rule_for_rejection_decision() {
    let policy_src = r#"prefix_rule {pattern={"git"}, decision="prompt"}"#;
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", policy_src)
        .expect("parse policy");
    let manager = ExecPolicyManager::new(Arc::new(parser.build()));
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "git status && madeup-cmd".to_string(),
    ];

    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Granular(GranularApprovalConfig {
                sandbox_approval: true,
                rules: true,
                request_permissions: true,
                mcp_elicitations: true,
            }),
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::RequireEscalated,
            prefix_rule: None,
        })
        .await;

    std::assert_matches!(requirement, ExecApprovalRequirement::NeedsApproval { .. });
}

#[tokio::test]
async fn mixed_rule_and_sandbox_prompt_rejects_when_granular_rules_are_disabled() {
    let policy_src = r#"prefix_rule {pattern={"git"}, decision="prompt"}"#;
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", policy_src)
        .expect("parse policy");
    let manager = ExecPolicyManager::new(Arc::new(parser.build()));
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "git status && madeup-cmd".to_string(),
    ];

    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Granular(GranularApprovalConfig {
                sandbox_approval: true,
                rules: false,
                request_permissions: true,
                mcp_elicitations: true,
            }),
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::RequireEscalated,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::Forbidden {
            reason: REJECT_RULES_APPROVAL_REASON.to_string(),
        }
    );
}

#[tokio::test]
async fn exec_approval_requirement_falls_back_to_heuristics() {
    let command = vec!["cargo".to_string(), "build".to_string()];

    let manager = ExecPolicyManager::default();
    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Supervised,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(command))
        }
    );
}

#[tokio::test]
async fn empty_bash_lc_script_falls_back_to_original_command() {
    let command = vec!["bash".to_string(), "-lc".to_string(), "".to_string()];

    let manager = ExecPolicyManager::default();
    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Supervised,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(command)),
        }
    );
}

#[tokio::test]
async fn whitespace_bash_lc_script_falls_back_to_original_command() {
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "  \n\t  ".to_string(),
    ];

    let manager = ExecPolicyManager::default();
    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Supervised,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(command)),
        }
    );
}

#[tokio::test]
async fn request_rule_uses_prefix_rule() {
    let command = vec![
        "cargo".to_string(),
        "install".to_string(),
        "cargo-insta".to_string(),
    ];
    let manager = ExecPolicyManager::default();

    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Interactive,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::RequireEscalated,
            prefix_rule: Some(vec!["cargo".to_string(), "install".to_string()]),
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(vec![
                "cargo".to_string(),
                "install".to_string(),
            ])),
        }
    );
}

#[tokio::test]
async fn request_rule_falls_back_when_prefix_rule_does_not_approve_all_commands() {
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "cargo install cargo-insta && rm -rf /tmp/chaos".to_string(),
    ];
    let manager = ExecPolicyManager::default();

    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Interactive,
            vfs_policy: &unrestricted_vfs_policy(),
            sandbox_permissions: SandboxPermissions::RequireEscalated,
            prefix_rule: Some(vec!["cargo".to_string(), "install".to_string()]),
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(vec![
                "rm".to_string(),
                "-rf".to_string(),
                "/tmp/chaos".to_string(),
            ])),
        }
    );
}

#[tokio::test]
async fn heuristics_apply_when_other_commands_match_policy() {
    let policy_src = r#"prefix_rule {pattern={"apple"}, decision="allow"}"#;
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", policy_src)
        .expect("parse policy");
    let policy = Arc::new(parser.build());
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "apple | orange".to_string(),
    ];

    assert_eq!(
        ExecPolicyManager::new(policy)
            .create_exec_approval_requirement_for_command(ExecApprovalRequest {
                command: &command,
                approval_policy: ApprovalPolicy::Supervised,
                vfs_policy: &unrestricted_vfs_policy(),
                sandbox_permissions: SandboxPermissions::UseDefault,
                prefix_rule: None,
            })
            .await,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(vec![
                "orange".to_string()
            ]))
        }
    );
}

#[tokio::test]
async fn append_execpolicy_amendment_updates_policy_and_file() {
    let chaos_home = tempdir().expect("create temp dir");
    crate::test_support::bootstrap_sqlite(chaos_home.path()).expect("bootstrap test storage");
    let prefix = vec!["echo".to_string(), "hello".to_string()];
    let manager = ExecPolicyManager::default();

    manager
        .append_amendment_and_update(
            chaos_home.path(),
            chaos_home.path(),
            &ExecPolicyAmendment::from(prefix),
        )
        .await
        .expect("update policy");
    let updated_policy = crate::user_settings::shell_policy(chaos_home.path(), chaos_home.path())
        .await
        .expect("database policy");

    let evaluation = updated_policy.check(
        &["echo".to_string(), "hello".to_string(), "world".to_string()],
        &|_| Decision::Allow,
    );
    std::assert_matches!(
        evaluation,
        Evaluation {
            decision: Decision::Allow,
            ..
        }
    );

    assert!(!default_policy_path(chaos_home.path()).exists());
}

#[tokio::test]
async fn append_execpolicy_amendment_rejects_empty_prefix() {
    let chaos_home = tempdir().expect("create temp dir");
    let manager = ExecPolicyManager::default();

    let result = manager
        .append_amendment_and_update(
            chaos_home.path(),
            chaos_home.path(),
            &ExecPolicyAmendment::from(vec![]),
        )
        .await;

    std::assert_matches!(result, Err(ExecPolicyUpdateError::Storage(_)));
}

#[tokio::test]
async fn proposed_execpolicy_amendment_is_present_for_multi_command_scripts() {
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "cargo build && echo ok".to_string(),
    ];
    let manager = ExecPolicyManager::default();
    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Supervised,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(vec![
                "cargo".to_string(),
                "build".to_string()
            ])),
        }
    );
}

#[tokio::test]
async fn proposed_execpolicy_amendment_uses_first_no_match_in_multi_command_scripts() {
    let policy_src = r#"prefix_rule {pattern={"cat"}, decision="allow"}"#;
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", policy_src)
        .expect("parse policy");
    let policy = Arc::new(parser.build());

    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "cat && apple".to_string(),
    ];

    assert_eq!(
        ExecPolicyManager::new(policy)
            .create_exec_approval_requirement_for_command(ExecApprovalRequest {
                command: &command,
                approval_policy: ApprovalPolicy::Supervised,
                vfs_policy: &read_only_vfs_policy(),
                sandbox_permissions: SandboxPermissions::UseDefault,
                prefix_rule: None,
            })
            .await,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(vec![
                "apple".to_string()
            ])),
        }
    );
}

#[tokio::test]
async fn proposed_execpolicy_amendment_is_present_when_heuristics_allow() {
    let command = vec!["echo".to_string(), "safe".to_string()];

    let manager = ExecPolicyManager::default();
    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Interactive,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::Skip {
            bypass_sandbox: false,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(command)),
        }
    );
}

#[tokio::test]
async fn proposed_execpolicy_amendment_is_suppressed_when_policy_matches_allow() {
    let policy_src = r#"prefix_rule {pattern={"echo"}, decision="allow"}"#;
    let mut parser = PolicyParser::new();
    parser
        .parse("test.rules", policy_src)
        .expect("parse policy");
    let policy = Arc::new(parser.build());
    let command = vec!["echo".to_string(), "safe".to_string()];

    let manager = ExecPolicyManager::new(policy);
    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Interactive,
            vfs_policy: &read_only_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::Skip {
            bypass_sandbox: true,
            proposed_execpolicy_amendment: None,
        }
    );
}

fn derive_requested_execpolicy_amendment_for_test(
    prefix_rule: Option<&Vec<String>>,
    matched_rules: &[RuleMatch],
) -> Option<ExecPolicyAmendment> {
    let commands = prefix_rule
        .cloned()
        .map(|prefix_rule| vec![prefix_rule])
        .unwrap_or_else(|| vec![vec!["echo".to_string()]]);
    derive_requested_execpolicy_amendment_from_prefix_rule(
        prefix_rule,
        matched_rules,
        &Policy::empty(),
        &commands,
        &|_, _| Decision::Allow,
        &MatchOptions::default(),
    )
}

#[test]
fn derive_requested_execpolicy_amendment_rejects_missing_or_unsafe_prefixes() {
    assert_eq!(
        derive_requested_execpolicy_amendment_for_test(None, &[]),
        None
    );
    for prefix in [
        vec![],
        vec!["python", "-c"],
        vec!["py"],
        vec!["py", "-3"],
        vec!["pythonw"],
        vec!["pyw"],
        vec!["pypy"],
        vec!["pypy3"],
        vec!["bash", "-lc"],
        vec!["sh", "-c"],
        vec!["sh", "-lc"],
        vec!["zsh", "-lc"],
        vec!["/bin/bash", "-lc"],
        vec!["/bin/zsh", "-lc"],
    ] {
        let prefix: Vec<String> = prefix.into_iter().map(str::to_string).collect();
        assert_eq!(
            derive_requested_execpolicy_amendment_for_test(Some(&prefix), &[]),
            None,
            "prefix={prefix:?}"
        );
    }
}

#[test]
fn derive_requested_execpolicy_amendment_allows_non_exact_banned_prefix_rule_match() {
    let prefix_rule = vec![
        "python".to_string(),
        "-c".to_string(),
        "print('hi')".to_string(),
    ];

    assert_eq!(
        Some(ExecPolicyAmendment::new(prefix_rule.clone())),
        derive_requested_execpolicy_amendment_for_test(Some(&prefix_rule), &[])
    );
}

#[test]
fn derive_requested_execpolicy_amendment_returns_none_when_policy_matches() {
    let prefix_rule = vec!["cargo".to_string(), "build".to_string()];

    let matched_rules_prompt = vec![RuleMatch::PrefixRuleMatch {
        matched_prefix: vec!["cargo".to_string()],
        decision: Decision::Prompt,
        resolved_program: None,
        justification: None,
    }];
    assert_eq!(
        None,
        derive_requested_execpolicy_amendment_for_test(Some(&prefix_rule), &matched_rules_prompt),
        "should return none when prompt policy matches"
    );
    let matched_rules_allow = vec![RuleMatch::PrefixRuleMatch {
        matched_prefix: vec!["cargo".to_string()],
        decision: Decision::Allow,
        resolved_program: None,
        justification: None,
    }];
    assert_eq!(
        None,
        derive_requested_execpolicy_amendment_for_test(Some(&prefix_rule), &matched_rules_allow),
        "should return none when prompt policy matches"
    );
    let matched_rules_forbidden = vec![RuleMatch::PrefixRuleMatch {
        matched_prefix: vec!["cargo".to_string()],
        decision: Decision::Forbidden,
        resolved_program: None,
        justification: None,
    }];
    assert_eq!(
        None,
        derive_requested_execpolicy_amendment_for_test(
            Some(&prefix_rule),
            &matched_rules_forbidden,
        ),
        "should return none when prompt policy matches"
    );
}

#[tokio::test]
async fn dangerous_rm_rf_requires_approval_in_root_access() {
    let command = vec_str(&["rm", "-rf", "/tmp/nonexistent"]);
    let manager = ExecPolicyManager::default();
    let requirement = manager
        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
            command: &command,
            approval_policy: ApprovalPolicy::Interactive,
            vfs_policy: &unrestricted_vfs_policy(),
            sandbox_permissions: SandboxPermissions::UseDefault,
            prefix_rule: None,
        })
        .await;

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: Some(ExecPolicyAmendment::new(command)),
        }
    );
}

fn vec_str(items: &[&str]) -> Vec<String> {
    items.iter().map(std::string::ToString::to_string).collect()
}

#[tokio::test]
async fn git_after_cd_in_a_script_is_not_auto_approved() {
    let manager = ExecPolicyManager::default();
    let requirement_for = |script: &str| {
        let command = vec!["bash".to_string(), "-lc".to_string(), script.to_string()];
        let manager = &manager;
        async move {
            manager
                .create_exec_approval_requirement_for_command(ExecApprovalRequest {
                    command: &command,
                    approval_policy: ApprovalPolicy::Supervised,
                    vfs_policy: &read_only_vfs_policy(),
                    sandbox_permissions: SandboxPermissions::UseDefault,
                    prefix_rule: None,
                })
                .await
        }
    };

    std::assert_matches!(
        requirement_for("cd /tmp/elsewhere && git status").await,
        ExecApprovalRequirement::NeedsApproval {
            proposed_execpolicy_amendment: None,
            ..
        }
    );
    std::assert_matches!(
        requirement_for("cd sub | cat; git status").await,
        ExecApprovalRequirement::Skip { .. }
    );
    std::assert_matches!(
        requirement_for("git status && cd sub && ls").await,
        ExecApprovalRequirement::Skip { .. }
    );
    std::assert_matches!(
        requirement_for("cd missing || git status").await,
        ExecApprovalRequirement::Skip { .. }
    );
    std::assert_matches!(
        requirement_for("cd missing || git status | cat").await,
        ExecApprovalRequirement::Skip { .. }
    );
    std::assert_matches!(
        requirement_for("cd sub || git status | cat; git log").await,
        ExecApprovalRequirement::NeedsApproval { .. }
    );
}

#[tokio::test]
async fn literal_rm_targets_keep_their_quoting_in_policy_fallback() {
    for (script, forbidden) in [
        ("rm -r '*' '$HOME'", false),
        ("rm -r ./'*'", false),
        ("rm -r '$HOME'/* '~'/* '*'?", false),
        ("rm -r '*'; rm -r *", true),
        ("rm -r './*'; rm -r './'*", true),
    ] {
        let requirement = ExecPolicyManager::default()
            .create_exec_approval_requirement_for_command(ExecApprovalRequest {
                command: &vec_str(&["bash", "-lc", script]),
                approval_policy: ApprovalPolicy::Headless,
                vfs_policy: &read_only_vfs_policy(),
                sandbox_permissions: SandboxPermissions::UseDefault,
                prefix_rule: None,
            })
            .await;
        assert_eq!(
            matches!(requirement, ExecApprovalRequirement::Forbidden { .. }),
            forbidden,
            "{script}: {requirement:?}"
        );
    }
}

#[tokio::test]
async fn escaped_words_still_match_prefix_rules() {
    let mut parser = PolicyParser::new();
    parser
        .parse(
            "test.rules",
            r#"prefix_rule {pattern={"printf", "two words"}, decision="forbidden"}"#,
        )
        .expect("parse policy");
    let command = vec![
        "bash".to_string(),
        "-c".to_string(),
        r"printf two\ words".to_string(),
    ];

    std::assert_matches!(
        ExecPolicyManager::new(Arc::new(parser.build()))
            .create_exec_approval_requirement_for_command(ExecApprovalRequest {
                command: &command,
                approval_policy: ApprovalPolicy::Supervised,
                vfs_policy: &read_only_vfs_policy(),
                sandbox_permissions: SandboxPermissions::UseDefault,
                prefix_rule: None,
            })
            .await,
        ExecApprovalRequirement::Forbidden { .. }
    );
}
