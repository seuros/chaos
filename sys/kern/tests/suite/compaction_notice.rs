//! An unread compaction notice holds off the compaction before a turn's first
//! step, but only while the step still fits once everything has been added.

use chaos_kern::host_notice::HostNotice;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_chaos::test_chaos;
use pretty_assertions::assert_eq;

const NOTICE: &str = "<compaction_reflex window_id=";
const COMPACTION_PROMPT: &str = "CONTEXT CHECKPOINT COMPACTION";
const SUMMARY: &str = "SUMMARY_MARKER";
const PROMPT: &str = "SECOND_PROMPT_MARKER";
const LATE: &str = "LATE_INPUT_MARKER";

/// Ends a first turn at 110k of a 128k window, which writes the notice, then
/// sends a prompt that crosses the 115.2k limit but not the 121.6k ceiling.
/// `late_bytes` more arrive between the turn's preparation and its first step.
async fn requests_after_notice(
    first_reply: Option<&str>,
    late_bytes: usize,
    replies: &[&str],
) -> anyhow::Result<Vec<ResponsesRequest>> {
    let server = start_mock_server().await;
    let mut first = vec![ev_completed_with_tokens("resp-1", 110_000)];
    if let Some(reply) = first_reply {
        first.insert(0, ev_assistant_message("msg-1", reply));
    }
    let mut bodies = vec![sse(first)];
    bodies.extend(replies.iter().map(|reply| {
        sse(vec![
            ev_assistant_message("msg-n", reply),
            ev_completed_with_tokens("resp-n", 20_000),
        ])
    }));
    let mock = mount_sse_sequence(&server, bodies).await;

    let test = test_chaos()
        .with_config(|config| {
            // Any other name compacts through an ordinary model request.
            config.model_provider.name = "mock".to_string();
            config.model_context_window = Some(128_000);
            config.model_auto_compact_token_limit = Some(115_200);
        })
        .build(&server)
        .await?;
    test.submit_turn("first prompt").await?;
    test.process.set_host_notice(Some(HostNotice {
        id: "late".to_string(),
        text: format!("{LATE} {}", "x".repeat(late_bytes)),
        expires_at: None,
    }));
    test.submit_turn(&format!("{PROMPT} {}", "x".repeat(24_000)))
        .await?;
    Ok(mock.requests())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unread_notice_is_read_before_compaction() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let requests = requests_after_notice(Some("first reply"), 100, &["second reply"]).await?;
    assert_eq!(requests.len(), 2);
    for marker in [NOTICE, PROMPT, LATE] {
        assert!(requests[1].body_contains_text(marker), "missing {marker}");
    }
    // A compaction request would carry the same three markers.
    assert!(!requests[1].body_contains_text(COMPACTION_PROMPT));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_added_after_preparation_cannot_pass_the_step_ceiling() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    // Without a first reply nothing can measure the late input, so that case
    // compacts without waiting.
    for first_reply in [Some("first reply"), None] {
        let requests =
            requests_after_notice(first_reply, 24_000, &[SUMMARY, "second reply"]).await?;
        assert_eq!(requests.len(), 3);
        assert!(requests[1].body_contains_text(COMPACTION_PROMPT));
        let step = &requests[2];
        for marker in [SUMMARY, PROMPT, LATE] {
            assert!(step.body_contains_text(marker), "missing {marker}");
        }
        assert!(!step.body_contains_text(NOTICE));
    }
    Ok(())
}
