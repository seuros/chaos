#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::request_permissions_test_support::CommandResult;
use super::request_permissions_test_support::absolute_path;
use super::request_permissions_test_support::build_with_policies;
use super::request_permissions_test_support::decide_exec_and_complete;
use super::request_permissions_test_support::done_response;
use super::request_permissions_test_support::exec_command_event;
use super::request_permissions_test_support::exec_command_event_with_missing_additional_permissions;
use super::request_permissions_test_support::exec_command_event_with_request_permissions;
use super::request_permissions_test_support::expect_exec_approval;
use super::request_permissions_test_support::expect_request_permissions_event;
use super::request_permissions_test_support::grant_requested_permissions;
use super::request_permissions_test_support::normalized_directory_write_permissions;
use super::request_permissions_test_support::parse_call_output;
use super::request_permissions_test_support::parse_result;
use super::request_permissions_test_support::permissions_call_event;
use super::request_permissions_test_support::request_permissions_tool_event;
use super::request_permissions_test_support::requested_directory_write_permissions;
use super::request_permissions_test_support::respond_to_permissions_request;
use super::request_permissions_test_support::shell_command_event;
use super::request_permissions_test_support::shell_event_with_raw_request_permissions;
use super::request_permissions_test_support::shell_event_with_request_permissions;
use super::request_permissions_test_support::wait_for_exec_approval_or_completion;
use super::request_permissions_test_support::workspace_write_excluding_tmp;
use anyhow::Result;
use chaos_ipc::models::FileSystemPermissions;
use chaos_ipc::models::PermissionProfile;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::GranularApprovalConfig;
use chaos_ipc::protocol::ReviewDecision;
use chaos_ipc::protocol::SandboxPolicy;
use chaos_ipc::request_permissions::PermissionGrantScope;
use chaos_ipc::request_permissions::RequestPermissionProfile;
use chaos_realpath::AbsolutePathBuf;
use core_test_support::mount_call_then_done;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_sandbox;
use core_test_support::skip_if_sandbox_unenforceable;
use core_test_support::sse_with_event;
use core_test_support::test_chaos::TestChaos;
use core_test_support::wait_for_completion;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::fs;
use std::path::Path;

fn assert_linux_split_filesystem_rejection(
    result: &CommandResult,
    requested_write: &Path,
    context: &str,
) {
    assert!(
        result.exit_code.is_none() || result.exit_code == Some(1),
        "unexpected Linux exit code for {context}: {result:?}"
    );
    assert!(
        !requested_write.exists(),
        "Linux backend should reject unsupported split filesystem carveouts for {context}"
    );
}

fn assert_touch_result(result: &CommandResult, requested_write: &Path, call_id: &str) {
    if cfg!(target_os = "linux") {
        assert_linux_split_filesystem_rejection(result, requested_write, call_id);
    } else {
        assert!(
            result.exit_code.is_none() || result.exit_code == Some(0),
            "unexpected exit code/output: {:?} {}",
            result.exit_code,
            result.stdout
        );
        assert!(
            requested_write.exists(),
            "touch command should create requested path"
        );
    }
}

async fn approve_exec_and_complete(
    test: &TestChaos,
    approval: &chaos_ipc::protocol::ExecApprovalRequestEvent,
) -> Result<()> {
    decide_exec_and_complete(test, approval, ReviewDecision::Approved).await
}

async fn approve_exec_with_permissions(
    test: &TestChaos,
    command: &str,
    expected_permissions: &PermissionProfile,
) -> Result<()> {
    let approval = expect_exec_approval(test, command).await;
    assert_eq!(
        approval.additional_permissions.as_ref(),
        Some(expected_permissions)
    );
    approve_exec_and_complete(test, &approval).await
}

fn write_and_cat_command(text: &str, path: &Path) -> String {
    format!("printf {:?} > {:?} && cat {:?}", text, path, path)
}

async fn approve_exec_if_requested(test: &TestChaos) -> Result<()> {
    if let Some(approval) = wait_for_exec_approval_or_completion(test).await {
        approve_exec_and_complete(test, &approval).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn with_additional_permissions_requires_approval_under_on_request() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox_unenforceable!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = SandboxPolicy::new_read_only_policy();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let requested_dir = test.workspace_path("requested-dir");
    fs::create_dir_all(&requested_dir)?;
    let requested_dir_canonical = requested_dir.canonicalize()?;
    let requested_write = requested_dir.join("requested-but-unused.txt");
    let _ = fs::remove_file(&requested_write);
    let call_id = "request_permissions_skip_approval";
    let command = "touch requested-dir/requested-but-unused.txt";
    let requested_permissions: PermissionProfile =
        requested_directory_write_permissions(&requested_dir_canonical).into();
    let event = shell_event_with_request_permissions(call_id, command, &requested_permissions)?;

    let results = mount_call_then_done(&server, event, ["resp-1", "msg-1", "resp-2"]).await;

    test.start_turn_with_policies(call_id, approval_policy, sandbox_policy.clone())
        .await?;
    approve_exec_with_permissions(&test, command, &requested_permissions).await?;

    let result = parse_result(&results.single_request().function_call_output(call_id));
    assert_touch_result(&result, &requested_write, call_id);

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_tool_is_auto_denied_when_granular_request_permissions_is_disabled()
-> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Granular(GranularApprovalConfig {
        sandbox_approval: true,
        rules: true,
        request_permissions: false,
        mcp_elicitations: true,
    });
    let sandbox_policy = SandboxPolicy::new_read_only_policy();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let requested_dir = test.workspace_path("request-permissions-reject");
    fs::create_dir_all(&requested_dir)?;
    let requested_permissions = requested_directory_write_permissions(&requested_dir);
    let call_id = "request_permissions_reject_auto_denied";
    let event = request_permissions_tool_event(
        call_id,
        "Request access through the standalone tool",
        &requested_permissions,
    )?;

    let results = mount_call_then_done(
        &server,
        event,
        [
            "resp-request-permissions-reject-1",
            "msg-request-permissions-reject-1",
            "resp-request-permissions-reject-2",
        ],
    )
    .await;

    test.start_turn_with_policies(
        "request permissions under granular.request_permissions = false",
        approval_policy,
        sandbox_policy,
    )
    .await?;

    let event = wait_for_event(&test.process, |event| {
        matches!(
            event,
            EventMsg::RequestPermissions(_) | EventMsg::TurnComplete(_)
        )
    })
    .await;
    std::assert_matches!(
        event,
        EventMsg::TurnComplete(_),
        "request_permissions should not emit a prompt when granular.request_permissions is false: {event:?}"
    );

    // With the tool suppressed by policy, the model never receives a successful
    // response — the harness should still report an output for the call slot.
    let _ = results.single_request().function_call_output(call_id);

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn relative_additional_permissions_resolve_against_tool_workdir() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox_unenforceable!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = SandboxPolicy::new_read_only_policy();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let nested_dir = test.workspace_path("nested");
    fs::create_dir_all(&nested_dir)?;
    let nested_dir_canonical = nested_dir.canonicalize()?;
    let requested_write = nested_dir.join("relative-write.txt");
    let _ = fs::remove_file(&requested_write);

    let call_id = "request_permissions_relative_workdir";
    let command = "touch relative-write.txt";
    let expected_permissions = PermissionProfile {
        file_system: Some(FileSystemPermissions {
            read: None,
            write: Some(vec![absolute_path(&nested_dir_canonical)]),
        }),
        ..Default::default()
    };
    let event = shell_event_with_raw_request_permissions(
        call_id,
        command,
        Some("nested"),
        json!({
            "file_system": {
                "write": ["."],
            },
        }),
    )?;

    let results = mount_call_then_done(
        &server,
        event,
        ["resp-relative-1", "msg-relative-1", "resp-relative-2"],
    )
    .await;

    test.start_turn_with_policies(call_id, approval_policy, sandbox_policy.clone())
        .await?;

    approve_exec_with_permissions(&test, command, &expected_permissions).await?;

    let result = parse_result(&results.single_request().function_call_output(call_id));
    assert_touch_result(&result, &requested_write, call_id);

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[cfg(target_os = "macos")]
async fn read_only_with_additional_permissions_does_not_widen_to_unrequested_cwd_write()
-> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = SandboxPolicy::new_read_only_policy();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let requested_write = test.workspace_path("requested-only-cwd.txt");
    let unrequested_write = test.workspace_path("unrequested-cwd-write.txt");
    let _ = fs::remove_file(&requested_write);
    let _ = fs::remove_file(&unrequested_write);

    let call_id = "request_permissions_cwd_widening";
    let command = write_and_cat_command("cwd-widened", &unrequested_write);
    let requested_permissions: PermissionProfile =
        requested_directory_write_permissions(&requested_write).into();
    let event = shell_event_with_request_permissions(call_id, &command, &requested_permissions)?;

    let results =
        mount_call_then_done(&server, event, ["resp-cwd-1", "msg-cwd-1", "resp-cwd-2"]).await;

    test.start_turn_with_policies(call_id, approval_policy, sandbox_policy.clone())
        .await?;

    approve_exec_with_permissions(&test, &command, &requested_permissions).await?;

    let result = parse_result(&results.single_request().function_call_output(call_id));
    assert!(
        result.exit_code != Some(0),
        "unrequested cwd write should stay denied: {:?} {}",
        result.exit_code,
        result.stdout
    );
    assert!(
        !requested_write.exists(),
        "requested path should remain untouched when the command targets an unrequested file"
    );
    assert!(
        !unrequested_write.exists(),
        "unrequested cwd write should remain blocked"
    );

    let _ = fs::remove_file(unrequested_write);
    let _ = fs::remove_file(requested_write);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[cfg(target_os = "macos")]
async fn read_only_with_additional_permissions_does_not_widen_to_unrequested_tmp_write()
-> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = SandboxPolicy::new_read_only_policy();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let requested_write = test.workspace_path("requested-only-tmp.txt");
    let tmp_dir = tempfile::tempdir()?;
    let tmp_write = tmp_dir.path().join("tmp-widening.txt");
    let _ = fs::remove_file(&requested_write);
    let _ = fs::remove_file(&tmp_write);

    let call_id = "request_permissions_tmp_widening";
    let command = write_and_cat_command("tmp-widened", &tmp_write);
    let requested_permissions: PermissionProfile =
        requested_directory_write_permissions(&requested_write).into();
    let event = shell_event_with_request_permissions(call_id, &command, &requested_permissions)?;

    let results =
        mount_call_then_done(&server, event, ["resp-tmp-1", "msg-tmp-1", "resp-tmp-2"]).await;

    test.start_turn_with_policies(call_id, approval_policy, sandbox_policy.clone())
        .await?;

    approve_exec_with_permissions(&test, &command, &requested_permissions).await?;

    let result = parse_result(&results.single_request().function_call_output(call_id));
    assert!(
        result.exit_code != Some(0),
        "unrequested tmp write should stay denied: {:?} {}",
        result.exit_code,
        result.stdout
    );
    assert!(
        !requested_write.exists(),
        "requested path should remain untouched when the command targets an unrequested file"
    );
    assert!(
        !tmp_write.exists(),
        "unrequested tmp write should remain blocked"
    );

    let _ = fs::remove_file(tmp_write);
    let _ = fs::remove_file(requested_write);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn workspace_write_with_additional_permissions_can_write_outside_cwd() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox_unenforceable!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = workspace_write_excluding_tmp();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let outside_dir = tempfile::tempdir()?;
    let outside_write = outside_dir.path().join("workspace-write-outside.txt");
    let placeholder = test.workspace_path("workspace-write-placeholder.txt");
    let _ = fs::remove_file(&outside_write);
    let _ = fs::remove_file(&placeholder);

    let call_id = "request_permissions_workspace_write_outside";
    let command = write_and_cat_command("outside-cwd-ok", &outside_write);
    let requested_permissions = requested_directory_write_permissions(outside_dir.path());
    let normalized_requested_permissions =
        normalized_directory_write_permissions(outside_dir.path())?;
    let event = shell_event_with_request_permissions(call_id, &command, &requested_permissions)?;

    let results =
        mount_call_then_done(&server, event, ["resp-ww-1", "msg-ww-1", "resp-ww-2"]).await;

    test.start_turn_with_policies(call_id, approval_policy, sandbox_policy.clone())
        .await?;

    approve_exec_with_permissions(&test, &command, &normalized_requested_permissions.into())
        .await?;

    let result = parse_result(&results.single_request().function_call_output(call_id));
    assert!(
        result.exit_code.is_none() || result.exit_code == Some(0),
        "unexpected exit code/output: {:?} {}",
        result.exit_code,
        result.stdout
    );
    assert!(result.stdout.contains("outside-cwd-ok"));
    assert_eq!(fs::read_to_string(&outside_write)?, "outside-cwd-ok");
    assert!(
        !placeholder.exists(),
        "placeholder path should remain untouched"
    );

    let _ = fs::remove_file(outside_write);
    let _ = fs::remove_file(placeholder);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn with_additional_permissions_denied_approval_blocks_execution() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = workspace_write_excluding_tmp();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let outside_dir = tempfile::tempdir()?;
    let outside_write = outside_dir.path().join("workspace-write-denied.txt");
    let _ = fs::remove_file(&outside_write);

    let call_id = "request_permissions_denied";
    let command = write_and_cat_command("should-not-write", &outside_write);
    let requested_permissions: PermissionProfile =
        requested_directory_write_permissions(outside_dir.path()).into();
    let normalized_requested_permissions: PermissionProfile =
        normalized_directory_write_permissions(outside_dir.path())?.into();
    let event = shell_event_with_request_permissions(call_id, &command, &requested_permissions)?;

    let results = mount_call_then_done(
        &server,
        event,
        ["resp-denied-1", "msg-denied-1", "resp-denied-2"],
    )
    .await;

    test.start_turn_with_policies(call_id, approval_policy, sandbox_policy.clone())
        .await?;

    let approval = expect_exec_approval(&test, &command).await;
    assert_eq!(
        approval.additional_permissions,
        Some(normalized_requested_permissions)
    );
    decide_exec_and_complete(&test, &approval, ReviewDecision::Denied).await?;

    let result = parse_result(&results.single_request().function_call_output(call_id));
    assert_ne!(
        result.exit_code,
        Some(0),
        "denied command should not succeed"
    );
    assert!(
        !outside_write.exists(),
        "denied command should not create file"
    );

    let _ = fs::remove_file(outside_write);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_grants_apply_to_later_exec_command_calls() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox_unenforceable!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = workspace_write_excluding_tmp();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let outside_dir = tempfile::tempdir()?;
    let outside_write = outside_dir.path().join("sticky-write.txt");
    let command = write_and_cat_command("sticky-grant-ok", &outside_write);
    let requested_permissions = requested_directory_write_permissions(outside_dir.path());
    let normalized_requested_permissions =
        normalized_directory_write_permissions(outside_dir.path())?;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse_with_event(
                "resp-sticky-1",
                permissions_call_event(
                    "Allow writing outside the workspace",
                    &requested_permissions,
                )?,
            ),
            sse_with_event("resp-sticky-2", exec_command_event("exec-call", &command)?),
            done_response("resp-sticky-3", "msg-sticky-1"),
        ],
    )
    .await;

    test.start_turn_with_policies(
        "write outside the workspace",
        approval_policy,
        sandbox_policy,
    )
    .await?;

    grant_requested_permissions(
        &test,
        normalized_requested_permissions.clone(),
        PermissionGrantScope::Turn,
    )
    .await?;

    if let Some(approval) = wait_for_exec_approval_or_completion(&test).await {
        assert_eq!(
            approval.additional_permissions,
            Some(normalized_requested_permissions.clone().into())
        );
        approve_exec_and_complete(&test, &approval).await?;
    }

    let result = parse_call_output(&responses, "exec-call");
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.stdout.trim(), "sticky-grant-ok");
    assert_eq!(fs::read_to_string(&outside_write)?, "sticky-grant-ok");

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_preapprove_explicit_exec_permissions_outside_on_request() -> Result<()>
{
    skip_if_no_network!(Ok(()));
    skip_if_sandbox_unenforceable!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = workspace_write_excluding_tmp();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let outside_dir = tempfile::tempdir()?;
    let outside_write = outside_dir.path().join("sticky-explicit-write.txt");
    let command = write_and_cat_command("sticky-explicit-grant-ok", &outside_write);
    let requested_permissions = requested_directory_write_permissions(outside_dir.path());
    let normalized_requested_permissions =
        normalized_directory_write_permissions(outside_dir.path())?;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse_with_event(
                "resp-sticky-explicit-1",
                permissions_call_event(
                    "Allow writing outside the workspace",
                    &requested_permissions,
                )?,
            ),
            sse_with_event(
                "resp-sticky-explicit-2",
                exec_command_event_with_request_permissions(
                    "exec-call",
                    &command,
                    &requested_permissions,
                )?,
            ),
            done_response("resp-sticky-explicit-3", "msg-sticky-explicit-1"),
        ],
    )
    .await;

    test.start_turn_with_policies(
        "write outside the workspace",
        approval_policy,
        sandbox_policy,
    )
    .await?;

    grant_requested_permissions(
        &test,
        normalized_requested_permissions,
        PermissionGrantScope::Turn,
    )
    .await?;

    approve_exec_if_requested(&test).await?;

    let result = parse_call_output(&responses, "exec-call");
    assert!(
        result.exit_code.is_none_or(|exit_code| exit_code == 0),
        "expected success output, got exit_code={:?}, stdout={:?}",
        result.exit_code,
        result.stdout
    );
    assert_eq!(result.stdout.trim(), "sticky-explicit-grant-ok");
    assert_eq!(
        fs::read_to_string(&outside_write)?,
        "sticky-explicit-grant-ok"
    );

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_grants_apply_to_later_shell_command_calls_without_inline_permission_approval()
-> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox_unenforceable!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = workspace_write_excluding_tmp();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let outside_dir = tempfile::tempdir()?;
    let outside_write = outside_dir
        .path()
        .join("sticky-shell-approval-independent.txt");
    let command = write_and_cat_command("sticky-shell-approval-independent-ok", &outside_write);
    let requested_permissions = requested_directory_write_permissions(outside_dir.path());
    let normalized_requested_permissions =
        normalized_directory_write_permissions(outside_dir.path())?;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse_with_event(
                "resp-sticky-shell-independent-1",
                permissions_call_event(
                    "Allow writing outside the workspace",
                    &requested_permissions,
                )?,
            ),
            sse_with_event(
                "resp-sticky-shell-independent-2",
                shell_command_event("shell-call", &command)?,
            ),
            done_response(
                "resp-sticky-shell-independent-3",
                "msg-sticky-shell-independent-1",
            ),
        ],
    )
    .await;

    test.start_turn_with_policies(
        "write outside the workspace without inline permission approval",
        approval_policy,
        sandbox_policy,
    )
    .await?;

    grant_requested_permissions(
        &test,
        normalized_requested_permissions,
        PermissionGrantScope::Turn,
    )
    .await?;

    approve_exec_if_requested(&test).await?;

    let result = parse_call_output(&responses, "shell-call");
    assert!(
        result.exit_code.is_none_or(|exit_code| exit_code == 0),
        "expected success output, got exit_code={:?}, stdout={:?}",
        result.exit_code,
        result.stdout
    );
    assert_eq!(result.stdout.trim(), "sticky-shell-approval-independent-ok");
    assert_eq!(
        fs::read_to_string(&outside_write)?,
        "sticky-shell-approval-independent-ok"
    );

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn partial_request_permissions_grants_do_not_preapprove_new_permissions() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox_unenforceable!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = workspace_write_excluding_tmp();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let first_dir = tempfile::tempdir()?;
    let second_dir = tempfile::tempdir()?;
    let second_write = second_dir.path().join("partial-grant-write.txt");
    let command = write_and_cat_command("partial-grant-ok", &second_write);

    let requested_permissions = RequestPermissionProfile {
        file_system: Some(FileSystemPermissions {
            read: Some(vec![]),
            write: Some(vec![
                absolute_path(first_dir.path()),
                absolute_path(second_dir.path()),
            ]),
        }),
        ..RequestPermissionProfile::default()
    };
    let normalized_requested_permissions = RequestPermissionProfile {
        file_system: Some(FileSystemPermissions {
            read: Some(vec![]),
            write: Some(vec![
                AbsolutePathBuf::try_from(first_dir.path().canonicalize()?)?,
                AbsolutePathBuf::try_from(second_dir.path().canonicalize()?)?,
            ]),
        }),
        ..RequestPermissionProfile::default()
    };
    let granted_permissions = normalized_directory_write_permissions(first_dir.path())?;
    let second_dir_permissions = requested_directory_write_permissions(second_dir.path());

    let responses = mount_sse_sequence(
        &server,
        vec![
            sse_with_event(
                "resp-partial-1",
                permissions_call_event(
                    "Allow writing outside the workspace",
                    &requested_permissions,
                )?,
            ),
            sse_with_event(
                "resp-partial-2",
                exec_command_event_with_request_permissions(
                    "exec-call",
                    &command,
                    &second_dir_permissions,
                )?,
            ),
            done_response("resp-partial-3", "msg-partial-1"),
        ],
    )
    .await;

    test.start_turn_with_policies(
        "write outside the workspace",
        approval_policy,
        sandbox_policy,
    )
    .await?;

    let initial_request = expect_request_permissions_event(&test, "permissions-call").await;
    assert_eq!(initial_request, normalized_requested_permissions);
    respond_to_permissions_request(
        &test,
        granted_permissions.clone(),
        PermissionGrantScope::Turn,
    )
    .await?;

    let approval = expect_exec_approval(&test, &command).await;
    let approval_permissions = approval
        .additional_permissions
        .clone()
        .unwrap_or_else(|| panic!("expected merged additional permissions"));
    assert_eq!(approval_permissions.network, None);
    assert_eq!(approval_permissions.macos, None);

    let approval_file_system = approval_permissions
        .file_system
        .unwrap_or_else(|| panic!("expected filesystem permissions"));
    assert!(approval_file_system.read.as_ref().is_none_or(Vec::is_empty));

    let mut approval_writes = approval_file_system.write.unwrap_or_default();
    approval_writes.sort_by_key(|path| path.display().to_string());

    let mut expected_writes = normalized_requested_permissions
        .file_system
        .unwrap_or_else(|| panic!("expected merged filesystem permissions"))
        .write
        .unwrap_or_default();
    expected_writes.sort_by_key(|path| path.display().to_string());

    assert_eq!(approval_writes, expected_writes);
    approve_exec_and_complete(&test, &approval).await?;

    let result = parse_call_output(&responses, "exec-call");
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.stdout.trim(), "partial-grant-ok");
    assert_eq!(fs::read_to_string(&second_write)?, "partial-grant-ok");

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn request_permissions_grants_do_not_carry_across_turns() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = workspace_write_excluding_tmp();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let outside_dir = tempfile::tempdir()?;
    let requested_permissions = requested_directory_write_permissions(outside_dir.path());
    let normalized_requested_permissions =
        normalized_directory_write_permissions(outside_dir.path())?;

    let _first_turn = mount_sse_sequence(
        &server,
        vec![
            sse_with_event(
                "resp-turn-1",
                permissions_call_event(
                    "Allow writing outside the workspace",
                    &requested_permissions,
                )?,
            ),
            done_response("resp-turn-2", "msg-turn-1"),
        ],
    )
    .await;

    test.start_turn_with_policies(
        "request permissions for later use",
        approval_policy,
        sandbox_policy.clone(),
    )
    .await?;

    grant_requested_permissions(
        &test,
        normalized_requested_permissions,
        PermissionGrantScope::Turn,
    )
    .await?;
    wait_for_completion(&test.process).await;

    let second_turn = mount_sse_sequence(
        &server,
        vec![
            sse_with_event(
                "resp-turn-3",
                exec_command_event_with_missing_additional_permissions(
                    "exec-call",
                    "printf 'should not run'",
                )?,
            ),
            done_response("resp-turn-4", "msg-turn-2"),
        ],
    )
    .await;

    test.start_turn_with_policies(
        "try to reuse permissions in a later turn",
        approval_policy,
        sandbox_policy,
    )
    .await?;
    wait_for_completion(&test.process).await;

    let output = second_turn
        .function_call_output_text("exec-call")
        .unwrap_or_else(|| panic!("expected exec-call output"));
    assert!(
        !output.contains("should not run"),
        "later turn should not inherit prior request_permissions grant"
    );

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
#[cfg(target_os = "macos")]
async fn request_permissions_session_grants_carry_across_turns() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = workspace_write_excluding_tmp();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let outside_dir = tempfile::tempdir()?;
    let outside_write = outside_dir.path().join("session-sticky-write.txt");
    let requested_permissions = requested_directory_write_permissions(outside_dir.path());
    let normalized_requested_permissions =
        normalized_directory_write_permissions(outside_dir.path())?;
    let command = write_and_cat_command("session-sticky-ok", &outside_write);

    let _first_turn = mount_sse_sequence(
        &server,
        vec![
            sse_with_event(
                "resp-session-turn-1",
                permissions_call_event(
                    "Allow writing outside the workspace",
                    &requested_permissions,
                )?,
            ),
            done_response("resp-session-turn-2", "msg-session-turn-1"),
        ],
    )
    .await;

    test.start_turn_with_policies(
        "request session permissions for later use",
        approval_policy,
        sandbox_policy.clone(),
    )
    .await?;

    grant_requested_permissions(
        &test,
        normalized_requested_permissions,
        PermissionGrantScope::Session,
    )
    .await?;
    wait_for_completion(&test.process).await;

    let second_turn = mount_sse_sequence(
        &server,
        vec![
            sse_with_event(
                "resp-session-turn-3",
                exec_command_event("exec-call", &command)?,
            ),
            done_response("resp-session-turn-4", "msg-session-turn-2"),
        ],
    )
    .await;

    test.start_turn_with_policies(
        "reuse session permissions in a later turn",
        approval_policy,
        sandbox_policy,
    )
    .await?;

    approve_exec_if_requested(&test).await?;

    let result = parse_call_output(&second_turn, "exec-call");
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.stdout.trim(), "session-sticky-ok");
    assert_eq!(fs::read_to_string(&outside_write)?, "session-sticky-ok");

    Ok(())
}
