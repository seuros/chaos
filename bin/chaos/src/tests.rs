use super::*;
use chaos_getopt::{ApprovalModeCliArg, AutoExecFlags, SandboxModeCliArg};
use chaos_ipc::ProcessId;
use chaos_ipc::protocol::TokenUsage;
use pretty_assertions::assert_eq;
use std::assert_matches;

#[test]
fn exit_messages_show_usage_and_resume_by_name_or_id() {
    let mut exit = AppExitInfo {
        token_usage: TokenUsage::default(),
        process_id: None,
        process_name: None,
        exit_reason: ExitReason::UserRequested,
    };
    assert!(format_exit_messages(exit.clone(), false).is_empty());

    let id = "123e4567-e89b-12d3-a456-426614174000";
    exit.process_id = Some(ProcessId::from_string(id).expect("valid process id"));
    exit.token_usage = TokenUsage {
        output_tokens: 2,
        total_tokens: 2,
        ..Default::default()
    };
    let usage = "Token usage: total=2 input=0 output=2";
    assert_eq!(
        format_exit_messages(exit.clone(), false),
        [
            usage.to_owned(),
            format!("To continue this session, run chaos resume {id}")
        ]
    );
    assert!(format_exit_messages(exit.clone(), true)[1].contains("\u{1b}[36m"));

    exit.process_name = Some("my-thread".into());
    assert_eq!(
        format_exit_messages(exit, false),
        [
            usage.to_owned(),
            "To continue this session by name, run chaos resume my-thread".to_owned(),
            format!("Or by session ID, run chaos resume {id}"),
        ]
    );
}

#[test]
fn only_the_requested_session_picker_is_activated() {
    for (id, last, all, picker) in [
        (None, false, false, true),
        (None, false, true, true),
        (None, true, true, false),
        (Some("1234"), false, true, false),
    ] {
        let resume = Subcommand::Resume(ResumeCommand {
            session_id: id.map(str::to_owned),
            last,
            all,
            config_overrides: TuiCli::default(),
        });
        let fork = Subcommand::Fork(ForkCommand {
            session_id: id.map(str::to_owned),
            last,
            all,
            config_overrides: TuiCli::default(),
        });
        for (command, is_resume) in [(resume, true), (fork, false)] {
            let cli = finalize_interactive(
                TuiCli::default(),
                CliConfigOverrides::default(),
                Some(command),
            );
            let resume = (
                cli.resume_picker,
                cli.resume_last,
                cli.resume_session_id.as_deref(),
                cli.resume_show_all,
            );
            let fork = (
                cli.fork_picker,
                cli.fork_last,
                cli.fork_session_id.as_deref(),
                cli.fork_show_all,
            );
            let (active, inactive) = if is_resume {
                (resume, fork)
            } else {
                (fork, resume)
            };
            assert_eq!(active, (picker, last, id, all));
            assert_eq!(inactive, (false, false, None, false));
        }
    }
}

#[test]
fn interactive_overrides_merge_before_prompt_normalization() {
    let root = || TuiCli {
        config_profile: Some("root".into()),
        prompt: Some("one\r\ntwo\rthree".into()),
        add_dir: vec!["/root-dir".into()],
        ..Default::default()
    };
    let overrides = CliConfigOverrides {
        raw_overrides: vec!["model=root".into()],
    };
    let fresh = finalize_interactive(root(), overrides.clone(), None);
    assert_eq!(fresh.prompt.as_deref(), Some("one\ntwo\nthree"));
    assert_eq!(fresh.config_overrides.raw_overrides, ["model=root"]);

    let command = Subcommand::Resume(ResumeCommand {
        session_id: None,
        last: true,
        all: false,
        config_overrides: TuiCli {
            config_profile: Some("child".into()),
            config_overrides: CliConfigOverrides {
                raw_overrides: vec!["model=child".into()],
            },
            sandbox_mode: Some(SandboxModeCliArg::WorkspaceWrite),
            approval_policy: Some(ApprovalModeCliArg::Interactive),
            auto_exec: AutoExecFlags {
                full_auto: true,
                headless: false,
            },
            cwd: Some("/tmp".into()),
            add_dir: vec!["/child-dir".into()],
            prompt: Some("child\r\nprompt".into()),
            ..Default::default()
        },
    });
    let merged = finalize_interactive(root(), overrides, Some(command));
    assert_eq!(merged.config_profile.as_deref(), Some("child"));
    assert_eq!(
        merged.config_overrides.raw_overrides,
        ["model=root", "model=child"]
    );
    assert_eq!(merged.prompt.as_deref(), Some("child\nprompt"));
    assert_matches!(merged.sandbox_mode, Some(SandboxModeCliArg::WorkspaceWrite));
    assert_matches!(
        merged.approval_policy,
        Some(ApprovalModeCliArg::Interactive)
    );
    assert!(merged.auto_exec.full_auto);
    assert_eq!(merged.cwd.as_deref(), Some(std::path::Path::new("/tmp")));
    assert_eq!(
        merged.add_dir,
        [
            std::path::Path::new("/root-dir"),
            std::path::Path::new("/child-dir")
        ]
    );
}
