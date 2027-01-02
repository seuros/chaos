#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::Result;
use chaos_ipc::models::FileSystemPermissions;
use chaos_ipc::protocol::ApplyPatchApprovalRequestEvent;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::ExecApprovalRequestEvent;
use chaos_ipc::protocol::Op;
use chaos_ipc::protocol::ReviewDecision;
use chaos_ipc::protocol::SandboxPolicy;
use chaos_ipc::request_permissions::PermissionGrantScope;
use chaos_ipc::request_permissions::RequestPermissionProfile;
use chaos_ipc::request_permissions::RequestPermissionsResponse;
use chaos_kern::sandboxing::SandboxPermissions;
use chaos_realpath::AbsolutePathBuf;
use core_test_support::ev_function_call_json;
use core_test_support::responses::ResponseMock;
use core_test_support::responses::ev_assistant_message;
use core_test_support::sse_with_event;
use core_test_support::test_chaos::TestChaos;
use core_test_support::test_chaos::test_chaos;
use core_test_support::wait_for_completion;
use core_test_support::wait_for_event;
use regex_lite::Regex;
use serde_json::Value;
use serde_json::json;
use std::path::Path;
use wiremock::MockServer;

pub(crate) fn absolute_path(path: &Path) -> AbsolutePathBuf {
    AbsolutePathBuf::try_from(path).expect("absolute path")
}

#[derive(Debug)]
pub(crate) struct CommandResult {
    pub(crate) exit_code: Option<i64>,
    pub(crate) stdout: String,
}

pub(crate) fn parse_result(item: &Value) -> CommandResult {
    let output_str = item
        .get("output")
        .and_then(Value::as_str)
        .expect("shell output payload");
    match serde_json::from_str::<Value>(output_str) {
        Ok(parsed) => {
            let exit_code = parsed["metadata"]["exit_code"].as_i64();
            let stdout = parsed["output"].as_str().unwrap_or_default().to_string();
            CommandResult { exit_code, stdout }
        }
        Err(_) => {
            let structured = Regex::new(r"(?s)^Exit code:\s*(-?\d+).*?Output:\n(.*)$").unwrap();
            let regex =
                Regex::new(r"(?s)^.*?Process exited with code (\d+)\n.*?Output:\n(.*)$").unwrap();
            if let Some(captures) = structured
                .captures(output_str)
                .or_else(|| regex.captures(output_str))
            {
                let exit_code = captures.get(1).unwrap().as_str().parse::<i64>().unwrap();
                let output = captures.get(2).unwrap().as_str();
                CommandResult {
                    exit_code: Some(exit_code),
                    stdout: output.to_string(),
                }
            } else {
                CommandResult {
                    exit_code: None,
                    stdout: output_str.to_string(),
                }
            }
        }
    }
}

pub(crate) fn build_add_file_patch(patch_path: impl std::fmt::Display, content: &str) -> String {
    format!("*** Begin Patch\n*** Add File: {patch_path}\n+{content}\n*** End Patch\n")
}

fn function_call_event(call_id: &str, name: &str, args: &Value) -> Result<Value> {
    Ok(ev_function_call_json(call_id, name, args)?)
}

pub(crate) fn shell_event_with_request_permissions<S: serde::Serialize>(
    call_id: &str,
    command: &str,
    additional_permissions: &S,
) -> Result<Value> {
    let args = json!({
        "command": command,
        "timeout_ms": 1_000_u64,
        "sandbox_permissions": SandboxPermissions::WithAdditionalPermissions,
        "additional_permissions": additional_permissions,
    });
    function_call_event(call_id, "shell_command", &args)
}

pub(crate) fn request_permissions_tool_event(
    call_id: &str,
    reason: &str,
    permissions: &RequestPermissionProfile,
) -> Result<Value> {
    let args = json!({
        "reason": reason,
        "permissions": permissions,
    });
    function_call_event(call_id, "request_permissions", &args)
}

pub(crate) fn shell_command_event(call_id: &str, command: &str) -> Result<Value> {
    let args = json!({
        "command": command,
        "timeout_ms": 1_000_u64,
    });
    function_call_event(call_id, "shell_command", &args)
}

pub(crate) fn exec_command_event(call_id: &str, command: &str) -> Result<Value> {
    let args = json!({
        "cmd": command,
        "yield_time_ms": 1_000_u64,
    });
    function_call_event(call_id, "exec_command", &args)
}

pub(crate) fn exec_command_event_with_request_permissions<S: serde::Serialize>(
    call_id: &str,
    command: &str,
    additional_permissions: &S,
) -> Result<Value> {
    let args = json!({
        "cmd": command,
        "yield_time_ms": 1_000_u64,
        "sandbox_permissions": SandboxPermissions::WithAdditionalPermissions,
        "additional_permissions": additional_permissions,
    });
    function_call_event(call_id, "exec_command", &args)
}

pub(crate) fn exec_command_event_with_missing_additional_permissions(
    call_id: &str,
    command: &str,
) -> Result<Value> {
    let args = json!({
        "cmd": command,
        "yield_time_ms": 1_000_u64,
        "sandbox_permissions": SandboxPermissions::WithAdditionalPermissions,
    });
    function_call_event(call_id, "exec_command", &args)
}

pub(crate) fn shell_event_with_raw_request_permissions(
    call_id: &str,
    command: &str,
    workdir: Option<&str>,
    additional_permissions: Value,
) -> Result<Value> {
    let args = json!({
        "command": command,
        "workdir": workdir,
        "timeout_ms": 1_000_u64,
        "sandbox_permissions": SandboxPermissions::WithAdditionalPermissions,
        "additional_permissions": additional_permissions,
    });
    function_call_event(call_id, "shell_command", &args)
}

pub(crate) async fn wait_for_completion_without_exec_approval(test: &TestChaos) {
    if let Some(event) = wait_for_exec_approval_or_completion(test).await {
        panic!("unexpected approval request: {:?}", event.command)
    }
}

pub(crate) async fn expect_exec_approval(
    test: &TestChaos,
    expected_command: &str,
) -> ExecApprovalRequestEvent {
    let Some(approval) = wait_for_exec_approval_or_completion(test).await else {
        panic!("expected approval request before completion")
    };
    let last_arg = approval
        .command
        .last()
        .map(String::as_str)
        .unwrap_or_default();
    assert_eq!(last_arg, expected_command);
    approval
}

pub(crate) async fn wait_for_exec_approval_or_completion(
    test: &TestChaos,
) -> Option<ExecApprovalRequestEvent> {
    let event = wait_for_event(&test.process, |event| {
        matches!(
            event,
            EventMsg::ExecApprovalRequest(_) | EventMsg::TurnComplete(_)
        )
    })
    .await;

    match event {
        EventMsg::ExecApprovalRequest(approval) => Some(approval),
        EventMsg::TurnComplete(_) => None,
        other => panic!("unexpected event: {other:?}"),
    }
}

pub(crate) async fn expect_patch_approval(
    test: &TestChaos,
    expected_call_id: &str,
) -> ApplyPatchApprovalRequestEvent {
    let event = wait_for_event(&test.process, |event| {
        matches!(
            event,
            EventMsg::ApplyPatchApprovalRequest(_) | EventMsg::TurnComplete(_)
        )
    })
    .await;

    match event {
        EventMsg::ApplyPatchApprovalRequest(approval) => {
            assert_eq!(approval.call_id, expected_call_id);
            approval
        }
        EventMsg::TurnComplete(_) => panic!("expected patch approval request before completion"),
        other => panic!("unexpected event: {other:?}"),
    }
}

pub(crate) async fn expect_request_permissions_event(
    test: &TestChaos,
    expected_call_id: &str,
) -> RequestPermissionProfile {
    let event = wait_for_event(&test.process, |event| {
        matches!(
            event,
            EventMsg::RequestPermissions(_) | EventMsg::TurnComplete(_)
        )
    })
    .await;

    match event {
        EventMsg::RequestPermissions(request) => {
            assert_eq!(request.call_id, expected_call_id);
            request.permissions
        }
        EventMsg::TurnComplete(_) => panic!("expected request_permissions before completion"),
        other => panic!("unexpected event: {other:?}"),
    }
}

pub(crate) async fn respond_to_permissions_request(
    test: &TestChaos,
    permissions: RequestPermissionProfile,
    scope: PermissionGrantScope,
) -> Result<()> {
    test.process
        .submit(Op::RequestPermissionsResponse {
            id: "permissions-call".to_string(),
            response: RequestPermissionsResponse { permissions, scope },
        })
        .await?;
    Ok(())
}

pub(crate) async fn build_with_policies(
    server: &MockServer,
    approval_policy: ApprovalPolicy,
    sandbox_policy: &SandboxPolicy,
) -> Result<TestChaos> {
    test_chaos()
        .with_policies(approval_policy, sandbox_policy.clone())
        .build(server)
        .await
}

pub(crate) fn done_response(response_id: &str, message_id: &str) -> String {
    sse_with_event(response_id, ev_assistant_message(message_id, "done"))
}

pub(crate) fn permissions_call_event(
    reason: &str,
    permissions: &RequestPermissionProfile,
) -> Result<Value> {
    request_permissions_tool_event("permissions-call", reason, permissions)
}

pub(crate) fn parse_call_output(responses: &ResponseMock, call_id: &str) -> CommandResult {
    let output = responses
        .function_call_output_text(call_id)
        .map(|output| json!({ "output": output }))
        .unwrap_or_else(|| panic!("expected {call_id} output"));
    parse_result(&output)
}

pub(crate) async fn grant_requested_permissions(
    test: &TestChaos,
    permissions: RequestPermissionProfile,
    scope: PermissionGrantScope,
) -> Result<()> {
    let requested = expect_request_permissions_event(test, "permissions-call").await;
    assert_eq!(requested, permissions);
    respond_to_permissions_request(test, permissions, scope).await
}

pub(crate) async fn submit_exec_decision(
    test: &TestChaos,
    id: String,
    decision: ReviewDecision,
) -> Result<()> {
    test.process
        .submit(Op::ExecApproval {
            id,
            turn_id: None,
            decision,
        })
        .await?;
    Ok(())
}

pub(crate) async fn decide_exec_and_complete(
    test: &TestChaos,
    approval: &ExecApprovalRequestEvent,
    decision: ReviewDecision,
) -> Result<()> {
    submit_exec_decision(test, approval.effective_approval_id(), decision).await?;
    wait_for_completion(&test.process).await;
    Ok(())
}

pub(crate) fn workspace_write_excluding_tmp() -> SandboxPolicy {
    SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![],
        read_only_access: Default::default(),
        network_access: false,
        exclude_tmpdir_env_var: true,
        exclude_slash_tmp: true,
    }
}

fn directory_write_permissions(path: AbsolutePathBuf) -> RequestPermissionProfile {
    RequestPermissionProfile {
        file_system: Some(FileSystemPermissions {
            read: Some(vec![]),
            write: Some(vec![path]),
        }),
        ..RequestPermissionProfile::default()
    }
}

pub(crate) fn requested_directory_write_permissions(path: &Path) -> RequestPermissionProfile {
    directory_write_permissions(absolute_path(path))
}

pub(crate) fn normalized_directory_write_permissions(
    path: &Path,
) -> Result<RequestPermissionProfile> {
    Ok(directory_write_permissions(AbsolutePathBuf::try_from(
        path.canonicalize()?,
    )?))
}
