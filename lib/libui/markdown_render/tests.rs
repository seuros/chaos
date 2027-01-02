use super::*;
use crate::test_support::plain_line_strings;
use pretty_assertions::assert_eq;

pub(crate) fn markdown_render_suite() {
    super::literal_tests::literal_block_suite();
    super::backport_tests::backport_suite();
    super::markdown_render_tests::markdown_render_suite();

    wraps_plain_text_when_width_provided();
    wraps_list_items_preserving_indent();
    wraps_nested_lists();
    wraps_ordered_lists();
    wraps_blockquotes();
    wraps_blockquotes_inside_lists();
    wraps_list_items_containing_blockquotes();
    does_not_wrap_code_blocks();
    does_not_split_long_url_like_token_without_scheme();
    fenced_code_info_string_with_metadata_highlights();
    crlf_code_block_no_extra_blank_lines();
}
#[cfg(test)]
#[track_caller]
fn assert_wrapped_lines(markdown: &str, width: usize, expected: &[&str]) {
    let rendered = render_markdown_text_with_width(markdown, Some(width));
    assert_eq!(plain_line_strings(&rendered.lines), expected);
}

#[cfg(test)]
fn wraps_plain_text_when_width_provided() {
    let markdown = "This is a simple sentence that should wrap.";
    assert_wrapped_lines(
        markdown,
        16,
        &["This is a simple", "sentence that", "should wrap."],
    );
}

#[cfg(test)]
fn wraps_list_items_preserving_indent() {
    let markdown = "- first second third fourth";
    assert_wrapped_lines(markdown, 14, &["- first second", "  third fourth"]);
}

#[cfg(test)]
fn wraps_nested_lists() {
    let markdown =
        "- outer item with several words to wrap\n  - inner item that also needs wrapping";
    assert_wrapped_lines(
        markdown,
        20,
        &[
            "- outer item with",
            "  several words to",
            "  wrap",
            "    - inner item",
            "      that also",
            "      needs wrapping",
        ],
    );
}

#[cfg(test)]
fn wraps_ordered_lists() {
    let markdown = "1. ordered item contains many words for wrapping";
    assert_wrapped_lines(
        markdown,
        18,
        &[
            "1. ordered item",
            "   contains many",
            "   words for",
            "   wrapping",
        ],
    );
}

#[cfg(test)]
fn wraps_blockquotes() {
    let markdown = "> block quote with content that should wrap nicely";
    assert_wrapped_lines(
        markdown,
        22,
        &[
            "> block quote with",
            "> content that should",
            "> wrap nicely",
        ],
    );
}

#[cfg(test)]
fn wraps_blockquotes_inside_lists() {
    let markdown = "- list item\n  > block quote inside list that wraps";
    assert_wrapped_lines(
        markdown,
        24,
        &[
            "- list item",
            "  > block quote inside",
            "  > list that wraps",
        ],
    );
}

#[cfg(test)]
fn wraps_list_items_containing_blockquotes() {
    let markdown = "1. item with quote\n   > quoted text that should wrap";
    assert_wrapped_lines(
        markdown,
        24,
        &[
            "1. item with quote",
            "   > quoted text that",
            "   > should wrap",
        ],
    );
}

#[cfg(test)]
fn does_not_wrap_code_blocks() {
    let markdown = "````\nfn main() { println!(\"hi from a long line\"); }\n````";
    assert_wrapped_lines(
        markdown,
        10,
        &["fn main() { println!(\"hi from a long line\"); }"],
    );
}

#[cfg(test)]
fn does_not_split_long_url_like_token_without_scheme() {
    let url_like = "example.test/api/v1/projects/alpha-team/releases/2026-02-17/builds/1234567890";
    let rendered = render_markdown_text_with_width(url_like, Some(24));
    let lines = plain_line_strings(&rendered.lines);

    assert_eq!(
        lines.iter().filter(|line| line.contains(url_like)).count(),
        1,
        "expected full URL-like token in one rendered line, got: {lines:?}"
    );
}

#[cfg(test)]
fn fenced_code_info_string_with_metadata_highlights() {
    for info in &["rust,no_run", "rust no_run", "rust title=\"demo\""] {
        let markdown = format!("```{info}\nfn main() {{}}\n```\n");
        let rendered = render_markdown_text(&markdown);
        let has_rgb = rendered.lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|s| matches!(s.style.fg, Some(ratatui::style::Color::Rgb(..))))
        });
        assert!(
            has_rgb,
            "info string \"{info}\" should still produce syntax highlighting"
        );
    }
}

#[cfg(test)]
fn crlf_code_block_no_extra_blank_lines() {
    let markdown = "```rust\r\nfn main() {}\r\n    line2\r\n```\r\n";
    let rendered = render_markdown_text(markdown);
    let lines = plain_line_strings(&rendered.lines);
    assert_eq!(
        lines,
        vec!["fn main() {}".to_string(), "    line2".to_string()],
        "CRLF code block should not produce extra blank lines: {lines:?}"
    );
}
