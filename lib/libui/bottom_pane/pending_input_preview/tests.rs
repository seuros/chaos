use super::*;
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

fn render_debug(queue: &PendingInputPreview, width: u16) -> String {
    let height = queue.desired_height(width);
    let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
    queue.render(Rect::new(0, 0, width, height), &mut buf);
    format!("{buf:?}")
}

fn desired_height_empty() {
    let queue = PendingInputPreview::new();
    assert_eq!(queue.desired_height(40), 0);
}

fn desired_height_one_message() {
    let mut queue = PendingInputPreview::new();
    queue.queued_messages.push("Hello, world!".to_string());
    assert_eq!(queue.desired_height(40), 3);
}

fn render_one_message() {
    let mut queue = PendingInputPreview::new();
    queue.queued_messages.push("Hello, world!".to_string());
    assert_snapshot!("render_one_message", render_debug(&queue, 40));
}

fn render_two_messages() {
    let mut queue = PendingInputPreview::new();
    queue.queued_messages.push("Hello, world!".to_string());
    queue
        .queued_messages
        .push("This is another message".to_string());
    assert_snapshot!("render_two_messages", render_debug(&queue, 40));
}

fn render_more_than_three_messages() {
    let mut queue = PendingInputPreview::new();
    queue.queued_messages.push("Hello, world!".to_string());
    queue
        .queued_messages
        .push("This is another message".to_string());
    queue
        .queued_messages
        .push("This is a third message".to_string());
    queue
        .queued_messages
        .push("This is a fourth message".to_string());
    assert_snapshot!("render_more_than_three_messages", render_debug(&queue, 40));
}

fn render_wrapped_message() {
    let mut queue = PendingInputPreview::new();
    queue
        .queued_messages
        .push("This is a longer message that should be wrapped".to_string());
    queue
        .queued_messages
        .push("This is another message".to_string());
    assert_snapshot!("render_wrapped_message", render_debug(&queue, 40));
}

fn render_many_line_message() {
    let mut queue = PendingInputPreview::new();
    queue
        .queued_messages
        .push("This is\na message\nwith many\nlines".to_string());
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

    let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
    queue.render(Rect::new(0, 0, width, height), &mut buf);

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
    let mut queue = PendingInputPreview::new();
    queue.pending_steers.push("Please continue.".to_string());
    assert_snapshot!("render_one_pending_steer", render_debug(&queue, 48));
}

fn render_pending_steers_above_queued_messages() {
    let mut queue = PendingInputPreview::new();
    queue.pending_steers.push("Please continue.".to_string());
    queue
        .pending_steers
        .push("Check the last command output.".to_string());
    queue
        .queued_messages
        .push("Queued follow-up question".to_string());
    assert_snapshot!(
        "render_pending_steers_above_queued_messages",
        render_debug(&queue, 52)
    );
}

fn render_multiline_pending_steer_uses_single_prefix_and_truncates() {
    let mut queue = PendingInputPreview::new();
    queue
        .pending_steers
        .push("First line\nSecond line\nThird line\nFourth line".to_string());
    assert_snapshot!(
        "render_multiline_pending_steer_uses_single_prefix_and_truncates",
        render_debug(&queue, 48)
    );
}
