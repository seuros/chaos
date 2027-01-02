use super::*;
use crate::test_support::area_with_desired_height;
use crate::test_support::renderable_buffer;
use crate::test_support::renderable_buffer_with_size;
macro_rules! assert_snapshot {
    ($($arg:tt)*) => {
        insta::with_settings!({ snapshot_path => "../snapshots" }, {
            insta::assert_snapshot!($($arg)*);
        })
    };
}
use pretty_assertions::assert_eq;

pub(crate) fn pending_input_preview_suite() {
    desired_height_empty();
    desired_height_one_message();
    render_one_message();
    render_two_messages();
    render_more_than_three_messages();
    render_wrapped_message();
    render_many_line_message();
    long_url_like_message_does_not_expand_into_wrapped_ellipsis_rows();
    render_one_pending_steer();
    render_pending_steers_above_queued_messages();
    render_multiline_pending_steer_uses_single_prefix_and_truncates();
}

fn preview(pending_steers: &[&str], queued_messages: &[&str]) -> PendingInputPreview {
    let mut queue = PendingInputPreview::new();
    queue
        .pending_steers
        .extend(pending_steers.iter().map(|steer| steer.to_string()));
    queue
        .queued_messages
        .extend(queued_messages.iter().map(|message| message.to_string()));
    queue
}

fn render_debug(queue: &PendingInputPreview, width: u16) -> String {
    let buf = renderable_buffer(queue, area_with_desired_height(queue, width));
    format!("{buf:?}")
}

fn desired_height_empty() {
    let queue = PendingInputPreview::new();
    assert_eq!(queue.desired_height(40), 0);
}

fn desired_height_one_message() {
    let queue = preview(&[], &["Hello, world!"]);
    assert_eq!(queue.desired_height(40), 3);
}

fn render_one_message() {
    let queue = preview(&[], &["Hello, world!"]);
    assert_snapshot!("render_one_message", render_debug(&queue, 40));
}

fn render_two_messages() {
    let queue = preview(&[], &["Hello, world!", "This is another message"]);
    assert_snapshot!("render_two_messages", render_debug(&queue, 40));
}

fn render_more_than_three_messages() {
    let queue = preview(
        &[],
        &[
            "Hello, world!",
            "This is another message",
            "This is a third message",
            "This is a fourth message",
        ],
    );
    assert_snapshot!("render_more_than_three_messages", render_debug(&queue, 40));
}

fn render_wrapped_message() {
    let queue = preview(
        &[],
        &[
            "This is a longer message that should be wrapped",
            "This is another message",
        ],
    );
    assert_snapshot!("render_wrapped_message", render_debug(&queue, 40));
}

fn render_many_line_message() {
    let queue = preview(&[], &["This is\na message\nwith many\nlines"]);
    assert_snapshot!("render_many_line_message", render_debug(&queue, 40));
}

fn long_url_like_message_does_not_expand_into_wrapped_ellipsis_rows() {
    let mut queue = PendingInputPreview::new();
    queue.queued_messages.push(
            "example.test/api/v1/projects/alpha-team/releases/2026-02-17/builds/1234567890/artifacts/reports/performance/summary/detail/session_id=abc123def456ghi789"
                .to_string(),
        );

    let width = 36;
    let height = queue.desired_height(width);
    assert_eq!(
        height, 3,
        "expected header, one message row, and hint row for URL-like token"
    );

    let buf = renderable_buffer_with_size(&queue, width, height);

    let rendered_rows = (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buf[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect::<String>()
        })
        .collect::<Vec<_>>();

    assert!(
        !rendered_rows.iter().any(|row| row.contains('…')),
        "expected no wrapped-ellipsis row for URL-like token, got rows: {rendered_rows:?}"
    );
}

fn render_one_pending_steer() {
    let queue = preview(&["Please continue."], &[]);
    assert_snapshot!("render_one_pending_steer", render_debug(&queue, 48));
}

fn render_pending_steers_above_queued_messages() {
    let queue = preview(
        &["Please continue.", "Check the last command output."],
        &["Queued follow-up question"],
    );
    assert_snapshot!(
        "render_pending_steers_above_queued_messages",
        render_debug(&queue, 52)
    );
}

fn render_multiline_pending_steer_uses_single_prefix_and_truncates() {
    let queue = preview(&["First line\nSecond line\nThird line\nFourth line"], &[]);
    assert_snapshot!(
        "render_multiline_pending_steer_uses_single_prefix_and_truncates",
        render_debug(&queue, 48)
    );
}
