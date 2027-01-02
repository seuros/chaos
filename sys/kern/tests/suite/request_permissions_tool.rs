#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "macos")]

use super::request_permissions_test_support::build_add_file_patch;
use super::request_permissions_test_support::build_with_policies;
use super::request_permissions_test_support::done_response;
use super::request_permissions_test_support::grant_requested_permissions;
use super::request_permissions_test_support::normalized_directory_write_permissions;
use super::request_permissions_test_support::parse_call_output;
use super::request_permissions_test_support::permissions_call_event;
use super::request_permissions_test_support::requested_directory_write_permissions;
use super::request_permissions_test_support::workspace_write_excluding_tmp;
use anyhow::Result;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::request_permissions::PermissionGrantScope;
use core_test_support::responses::ev_apply_patch_function_call;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_sandbox;
use core_test_support::sse_with_event;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use std::fs;

#[tokio::test(flavor = "current_thread")]
#[cfg(target_os = "macos")]
async fn approved_folder_write_request_permissions_unblocks_later_apply_patch_without_prompt()
-> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = ApprovalPolicy::Interactive;
    let sandbox_policy = workspace_write_excluding_tmp();

    let test = build_with_policies(&server, approval_policy, &sandbox_policy).await?;

    let requested_dir = tempfile::tempdir()?;
    let requested_file = requested_dir.path().join("allowed-patch.txt");
    let requested_permissions = requested_directory_write_permissions(requested_dir.path());
    let normalized_requested_permissions =
        normalized_directory_write_permissions(requested_dir.path())?;
    let patch = build_add_file_patch(requested_file.display(), "patched-via-request-permissions");

    let responses = mount_sse_sequence(
        &server,
        vec![
            sse_with_event(
                "resp-request-permissions-patch-1",
                permissions_call_event(
                    "Allow patching outside the workspace",
                    &requested_permissions,
                )?,
            ),
            sse_with_event(
                "resp-request-permissions-patch-2",
                ev_apply_patch_function_call("apply-patch-call", &patch),
            ),
            done_response(
                "resp-request-permissions-patch-3",
                "msg-request-permissions-patch-1",
            ),
        ],
    )
    .await;

    test.start_turn_with_policies(
        "patch outside the workspace",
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

    let event = wait_for_event(&test.process, |event| {
        matches!(
            event,
            EventMsg::ApplyPatchApprovalRequest(_) | EventMsg::TurnComplete(_)
        )
    })
    .await;
    match event {
        EventMsg::TurnComplete(_) => {}
        EventMsg::ApplyPatchApprovalRequest(approval) => {
            panic!(
                "unexpected apply_patch approval request after granted permissions: {:?}",
                approval.call_id
            )
        }
        other => panic!("unexpected event: {other:?}"),
    }

    let result = parse_call_output(&responses, "apply-patch-call");
    assert!(result.exit_code.is_none() || result.exit_code == Some(0));
    assert!(
        !result.stdout.trim().is_empty(),
        "expected apply_patch to report some output"
    );
    assert_eq!(
        fs::read_to_string(&requested_file)?,
        "patched-via-request-permissions\n"
    );

    Ok(())
}
