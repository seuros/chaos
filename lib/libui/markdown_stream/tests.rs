use super::*;
use crate::history_cell::{AgentMessageCell, HistoryCell};

async fn no_commit_until_newline() {
    let mut c = super::MarkdownStreamCollector::new(None, &super::test_cwd());
    c.push_delta("Hello, world");
    let out = c.commit_complete_lines();
    assert!(out.is_empty(), "should not commit without newline");
    c.push_delta("!\n");
    let out2 = c.commit_complete_lines();
    assert!(
        out2.is_empty(),
        "a paragraph may still become a definition-list term"
    );
    c.push_delta("\n# Next\n");
    assert_eq!(
        lines_to_plain_strings(&c.commit_complete_lines()),
        ["Hello, world!", "", "# Next"]
    );
}

pub(crate) async fn markdown_stream_suite() {
    super::metadata_tests::metadata_streaming_suite();
    super::reference_tests::reference_streaming_suite();
    extensions_stream_like_full_render();
    Box::pin(no_commit_until_newline()).await;
    Box::pin(finalize_commits_partial_line()).await;
    Box::pin(e2e_stream_blockquote_simple_uses_success_color()).await;
    Box::pin(e2e_stream_blockquote_nested_uses_success_color()).await;
    Box::pin(e2e_stream_blockquote_with_list_items_uses_success_color()).await;
    Box::pin(e2e_stream_nested_mixed_lists_ordered_marker_is_light_blue()).await;
    Box::pin(e2e_stream_blockquote_wrap_preserves_success_style()).await;
    Box::pin(heading_starts_on_new_line_when_following_paragraph()).await;
    Box::pin(heading_not_inlined_when_split_across_chunks()).await;
    Box::pin(lists_and_fences_commit_without_duplication()).await;
    Box::pin(growing_table_is_withheld_until_it_closes()).await;
    Box::pin(utf8_boundary_safety_and_wide_chars()).await;
    Box::pin(e2e_stream_deep_nested_third_level_marker_is_light_blue()).await;
    Box::pin(empty_fenced_block_is_dropped_and_separator_preserved_before_heading()).await;
    Box::pin(paragraph_then_empty_fence_then_heading_keeps_heading_on_new_line()).await;
    Box::pin(loose_list_with_split_dashes_matches_full_render()).await;
    Box::pin(loose_vs_tight_list_items_streaming_matches_full()).await;
    Box::pin(fuzz_class_bullet_duplication_variant_1()).await;
    Box::pin(fuzz_class_bullet_duplication_variant_2()).await;
    Box::pin(streaming_html_block_then_text_matches_full()).await;
}

fn extensions_stream_like_full_render() {
    let sources = [
        "Hello.\nWorld.\n\n# Next\n",
        "intro\n| A | B |\n| - | -: |\n| short | x |\n| much longer text | y |\n\nAfter\n",
        "| A | B |\n| - | - |\npipe-free body row\n\nAfter\n",
        "> - | H |\n>   | --- |\n>   | 👩‍💻e\u{301}界 |\n\nAfter\n",
        "| A |\n| --- |\n| first |\n\n| B |\n| --- |\n| second |\n",
        "Claim[^n].\n\nOther paragraph.\n\n[^n]: Evidence.\n",
        "[^n]: Evidence.\n\nClaim[^n].\n",
        "Undefined[^n].\n",
        "Term\n: First\n\n  Second paragraph.\n\nNext\n: Another\n",
        "> Term\n> : Description\n\nAfter\n",
        "- Term\n  : Description\n\nAfter\n",
        "- [file](/work/src/lib.rs#L12)\n  : description\n",
        "Before ![**diagram**\n`code`](d.png) after.\n\n# Next\n",
        "---\ntitle: Demo\n---\n\nBody\n",
        "+++\ntitle = \"Demo\"\n+++\n\nBody\n",
        "---\n\nA rule, not closed front matter.\n",
        "> ```rust,no_run\n> fn main() {}\n> ```\n\nAfter\n",
        "```markdown\n| H |\n| --- |\n| [^literal] |\n```\n",
    ];
    for source in sources {
        for width in [None, Some(12), Some(40)] {
            let cwd = super::test_cwd();
            let mut collector = MarkdownStreamCollector::new(width, &cwd);
            let mut streamed = Vec::new();
            // Try every UTF-8-safe character boundary, including boundaries
            // inside links, delimiters, front matter, and combining sequences.
            for character in source.chars() {
                let mut bytes = [0; 4];
                collector.push_delta(character.encode_utf8(&mut bytes));
                streamed.extend(collector.commit_complete_lines());
            }
            streamed.extend(collector.finalize_and_drain());
            let mut full = Vec::new();
            markdown::append_markdown(source, width, Some(&cwd), &mut full);
            assert_eq!(streamed, full, "width={width:?}, source={source:?}");
        }
    }
}
#[cfg(test)]
async fn finalize_commits_partial_line() {
    let mut c = super::MarkdownStreamCollector::new(None, &super::test_cwd());
    c.push_delta("Line without newline");
    let out = c.finalize_and_drain();
    assert_eq!(out.len(), 1);
}

#[cfg(test)]
async fn e2e_stream_blockquote_simple_uses_success_color() {
    let out = super::simulate_stream_markdown_for_tests(&["> Hello\n"], true);
    assert_eq!(out.len(), 1);
    let l = &out[0];
    assert_eq!(
        l.style.fg,
        Some(crate::theme::success_color()),
        "expected blockquote line fg success color, got {:?}",
        l.style.fg
    );
}

#[cfg(test)]
async fn e2e_stream_blockquote_nested_uses_success_color() {
    let out = super::simulate_stream_markdown_for_tests(&["> Level 1\n>> Level 2\n"], true);
    // Filter out any blank lines that may be inserted at paragraph starts.
    let non_blank: Vec<_> = out
        .into_iter()
        .filter(|l| {
            let s = l
                .spans
                .iter()
                .map(|sp| sp.content.clone())
                .collect::<Vec<_>>()
                .join("");
            let t = s.trim();
            // Ignore quote-only blank lines like ">" inserted at paragraph boundaries.
            !(t.is_empty() || t == ">")
        })
        .collect();
    assert_eq!(non_blank.len(), 2);
    assert_eq!(non_blank[0].style.fg, Some(crate::theme::success_color()));
    assert_eq!(non_blank[1].style.fg, Some(crate::theme::success_color()));
}

#[cfg(test)]
async fn e2e_stream_blockquote_with_list_items_uses_success_color() {
    let out = super::simulate_stream_markdown_for_tests(&["> - item 1\n> - item 2\n"], true);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].style.fg, Some(crate::theme::success_color()));
    assert_eq!(out[1].style.fg, Some(crate::theme::success_color()));
}

#[cfg(test)]
async fn e2e_stream_nested_mixed_lists_ordered_marker_is_light_blue() {
    let md = [
        "1. First\n",
        "   - Second level\n",
        "     1. Third level (ordered)\n",
        "        - Fourth level (bullet)\n",
        "          - Fifth level to test indent consistency\n",
    ];
    let out = super::simulate_stream_markdown_for_tests(&md, true);
    // Find the line that contains the third-level ordered text
    let find_idx = out.iter().position(|l| {
        l.spans
            .iter()
            .map(|s| s.content.clone())
            .collect::<String>()
            .contains("Third level (ordered)")
    });
    let idx = find_idx.expect("expected third-level ordered line");
    let line = &out[idx];
    // Expect at least one span on this line to carry the ordered-list
    // marker colour. The phosphor palette maps `ordered_list_marker` to
    // `palette().dim = Color::Green` (the "dim" variant of the primary
    // phosphor green). Older versions used LightBlue; the current palette
    // is intentionally all-green.
    let marker_color = crate::theme::dim_color(); // palette().dim on PHOSPHOR
    let has_marker_color = line.spans.iter().any(|s| s.style.fg == Some(marker_color));
    assert!(
        has_marker_color,
        "expected an ordered-list marker span with fg {marker_color:?} on: {line:?}",
    );
}

#[cfg(test)]
async fn e2e_stream_blockquote_wrap_preserves_success_style() {
    let long = "> This is a very long quoted line that should wrap across multiple columns \
                to verify style preservation.";
    let out = super::simulate_stream_markdown_for_tests(&[long, "\n"], true);
    // Wrap to a narrow width to force multiple output lines.
    let wrapped = crate::wrapping::word_wrap_lines(out.iter(), crate::wrapping::RtOptions::new(24));
    // Filter out purely blank lines
    let non_blank: Vec<_> = wrapped
        .into_iter()
        .filter(|l| {
            let s = l
                .spans
                .iter()
                .map(|sp| sp.content.clone())
                .collect::<Vec<_>>()
                .join("");
            !s.trim().is_empty()
        })
        .collect();
    assert!(
        non_blank.len() >= 2,
        "expected wrapped blockquote to span multiple lines"
    );
    for (i, l) in non_blank.iter().enumerate() {
        assert_eq!(
            l.spans[0].style.fg,
            Some(crate::theme::success_color()),
            "wrapped line {} should preserve success style, got {:?}",
            i,
            l.spans[0].style.fg
        );
    }
}

#[cfg(test)]
async fn heading_starts_on_new_line_when_following_paragraph() {
    // Stream a paragraph line, then a heading on the next line.
    // Expect two distinct rendered lines: "Hello." and "Heading".
    let mut c = super::MarkdownStreamCollector::new(None, &super::test_cwd());
    c.push_delta("Hello.\n");
    let out1 = c.commit_complete_lines();
    let s1: Vec<String> = out1
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert!(
        out1.is_empty(),
        "trailing paragraph remains mutable: {s1:?}"
    );

    c.push_delta("## Heading\n");
    let out2 = c.commit_complete_lines();
    let s2: Vec<String> = out2
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert_eq!(
        s2,
        vec!["Hello.", "", "## Heading"],
        "the next block closes the preceding paragraph"
    );

    let line_to_string = |l: &ratatui::text::Line<'_>| -> String {
        l.spans
            .iter()
            .map(|s| s.content.clone())
            .collect::<Vec<_>>()
            .join("")
    };

    assert_eq!(line_to_string(&out2[0]), "Hello.");
    assert_eq!(line_to_string(&out2[2]), "## Heading");
}

#[cfg(test)]
async fn heading_not_inlined_when_split_across_chunks() {
    // Paragraph without trailing newline, then a chunk that starts with the newline
    // and the heading text, then a final newline. The collector should first commit
    // only the paragraph line, and later commit the heading as its own line.
    let mut c = super::MarkdownStreamCollector::new(None, &super::test_cwd());
    c.push_delta("Sounds good!");
    // No commit yet
    assert!(c.commit_complete_lines().is_empty());

    // Introduce the newline that completes the paragraph and the start of the heading.
    c.push_delta("\n## Adding Bird subcommand");
    let out1 = c.commit_complete_lines();
    let s1: Vec<String> = out1
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert_eq!(
        s1,
        Vec::<String>::new(),
        "wait for the next complete block line"
    );

    // Now finish the heading line with the trailing newline.
    c.push_delta("\n");
    let out2 = c.commit_complete_lines();
    let s2: Vec<String> = out2
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert_eq!(
        s2,
        vec!["Sounds good!", "", "## Adding Bird subcommand"],
        "expected paragraph and heading once the heading is complete"
    );

    // Sanity check raw markdown rendering for a simple line does not produce spurious extras.
    let mut rendered: Vec<ratatui::text::Line<'static>> = Vec::new();
    let test_cwd = super::test_cwd();
    crate::markdown::append_markdown("Hello.\n", None, Some(test_cwd.as_path()), &mut rendered);
    let rendered_strings: Vec<String> = rendered
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert_eq!(
        rendered_strings,
        vec!["Hello."],
        "unexpected markdown lines: {rendered_strings:?}"
    );
}

fn lines_to_plain_strings(lines: &[ratatui::text::Line<'_>]) -> Vec<String> {
    lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<Vec<_>>()
                .join("")
        })
        .collect()
}

#[cfg(test)]
async fn lists_and_fences_commit_without_duplication() {
    // List case
    assert_streamed_equals_full(&["- a\n- ", "b\n- c\n"]).await;

    // Fenced code case: stream in small chunks
    assert_streamed_equals_full(&["```", "\nco", "de 1\ncode 2\n", "```\n"]).await;
}

/// A table that is still gaining rows must not reach scrollback one row at
/// a time, because each new row can change the column widths of the rows
/// above it. Nothing commits until the table closes, and what finally
/// commits matches a single render of the whole source.
#[cfg(test)]
async fn growing_table_is_withheld_until_it_closes() {
    // A GFM body row can omit the remaining cells and contain no pipe at all.
    let mut pipe_free = super::MarkdownStreamCollector::new(None, &super::test_cwd());
    pipe_free.push_delta("A | B\r\n--- | ---\r\nfirst cell only\r\n");
    assert!(pipe_free.commit_complete_lines().is_empty());
    pipe_free.push_delta("\r\n");
    assert!(!pipe_free.commit_complete_lines().is_empty());

    let mut collector = super::MarkdownStreamCollector::new(None, &super::test_cwd());

    collector.push_delta("intro\n");
    assert!(collector.commit_complete_lines().is_empty());

    // The header alone could still turn into a table, so it waits for the
    // delimiter rather than committing as prose.
    collector.push_delta("| Col | Wider column |\n");
    assert!(
        collector.commit_complete_lines().is_empty(),
        "a trailing header waits for its delimiter row"
    );

    collector.push_delta("| --- | --- |\n| a | b |\n");
    assert_eq!(
        lines_to_plain_strings(&collector.commit_complete_lines()),
        ["intro"],
        "confirmed table closes the preceding paragraph but stays mutable"
    );

    // This row is wider than every cell above it, which is exactly the case
    // that would have left a seam had the earlier rows already committed.
    collector.push_delta("| a much longer cell | b |\n\n");
    let committed = lines_to_plain_strings(&collector.commit_complete_lines());
    assert!(
        committed.iter().any(|line| line.contains("much longer")),
        "the closed table commits in one piece, got {committed:?}"
    );

    assert_streamed_equals_full(&[
        "intro\n",
        "| Col | Wider column |\n",
        "| --- | --- |\n| a | b |\n",
        "| a much longer cell | b |\n\n",
    ])
    .await;

    // A stream ending mid-table still emits the table on finalize.
    assert_streamed_equals_full(&["| A | B |\n", "| --- | --- |\n", "| 1 | 2 |\n"]).await;
}

#[cfg(test)]
async fn utf8_boundary_safety_and_wide_chars() {
    // Emoji (wide), CJK, control char, digit + combining macron sequences
    let input = "🙂🙂🙂\n汉字漢字\nA\u{0003}0\u{0304}\n";
    let deltas = vec![
        "🙂",
        "🙂",
        "🙂\n汉",
        "字漢",
        "字\nA",
        "\u{0003}",
        "0",
        "\u{0304}",
        "\n",
    ];

    let streamed = simulate_stream_markdown_for_tests(&deltas, true);
    let streamed_str = lines_to_plain_strings(&streamed);

    let mut rendered_all: Vec<ratatui::text::Line<'static>> = Vec::new();
    let test_cwd = super::test_cwd();
    crate::markdown::append_markdown(input, None, Some(test_cwd.as_path()), &mut rendered_all);
    let rendered_all_str = lines_to_plain_strings(&rendered_all);

    assert_eq!(
        streamed_str, rendered_all_str,
        "utf8/wide-char streaming should equal full render without duplication or truncation"
    );
}

#[cfg(test)]
async fn e2e_stream_deep_nested_third_level_marker_is_light_blue() {
    let md = concat!(
        "1. First\n   - Second level\n     1. Third level (ordered)\n",
        "        - Fourth level (bullet)\n          - Fifth level to test indent consistency\n",
    );
    let streamed = super::simulate_stream_markdown_for_tests(&[md], true);
    let streamed_strs = lines_to_plain_strings(&streamed);

    // Locate the third-level line in the streamed output; avoid relying on exact indent.
    let target_suffix = "1. Third level (ordered)";
    let mut found = None;
    for line in &streamed {
        let s: String = line.spans.iter().map(|sp| sp.content.clone()).collect();
        if s.contains(target_suffix) {
            found = Some(line.clone());
            break;
        }
    }
    let line = found.unwrap_or_else(|| {
        panic!("expected to find the third-level ordered list line; got: {streamed_strs:?}")
    });

    // The marker (including indent and "1.") is expected to be in the first span
    // and colored with the ordered-list-marker colour from the palette.
    // The phosphor palette uses Color::Green (palette().dim) for this role;
    // LightBlue was the pre-palette era value.
    assert!(
        !line.spans.is_empty(),
        "expected non-empty spans for the third-level line"
    );
    let marker_span = &line.spans[0];
    let expected_marker_color = crate::theme::dim_color(); // palette().dim
    assert_eq!(
        marker_span.style.fg,
        Some(expected_marker_color),
        "expected ordered-list marker color {:?}, got {:?}",
        expected_marker_color,
        marker_span.style.fg
    );
    // Find the first non-empty non-space content span and verify it is default color.
    let mut content_fg = None;
    for sp in &line.spans[1..] {
        let t = sp.content.trim();
        if !t.is_empty() {
            content_fg = Some(sp.style.fg);
            break;
        }
    }
    assert_eq!(
        content_fg.flatten(),
        None,
        "expected default color for 3rd-level content, got {content_fg:?}"
    );
}

#[cfg(test)]
async fn empty_fenced_block_is_dropped_and_separator_preserved_before_heading() {
    // An empty fenced code block followed by a heading should not render the fence,
    // but should preserve a blank separator line so the heading starts on a new line.
    let deltas = vec!["```bash\n```\n", "## Heading\n"]; // empty block and close in same commit
    let streamed = simulate_stream_markdown_for_tests(&deltas, true);
    let texts = lines_to_plain_strings(&streamed);
    assert!(
        texts.iter().all(|s| !s.contains("```")),
        "no fence markers expected: {texts:?}"
    );
    // Expect the heading and no fence markers. A blank separator may or may not be rendered at start.
    assert!(
        texts.iter().any(|s| s == "## Heading"),
        "expected heading line: {texts:?}"
    );
}

#[cfg(test)]
async fn paragraph_then_empty_fence_then_heading_keeps_heading_on_new_line() {
    let deltas = vec!["Para.\n", "```\n```\n", "## Title\n"]; // empty fence block in one commit
    let streamed = simulate_stream_markdown_for_tests(&deltas, true);
    let texts = lines_to_plain_strings(&streamed);
    let para_idx = match texts.iter().position(|s| s == "Para.") {
        Some(i) => i,
        None => panic!("para present"),
    };
    let head_idx = match texts.iter().position(|s| s == "## Title") {
        Some(i) => i,
        None => panic!("heading present"),
    };
    assert!(
        head_idx > para_idx,
        "heading should not merge with paragraph: {texts:?}"
    );
}

#[cfg(test)]
async fn loose_list_with_split_dashes_matches_full_render() {
    // Minimized failing sequence discovered by the helper: two chunks
    // that still reproduce the mismatch.
    let deltas = vec!["- item.\n\n", "-"];

    let streamed = simulate_stream_markdown_for_tests(&deltas, true);
    let streamed_strs = lines_to_plain_strings(&streamed);

    let full: String = deltas.iter().copied().collect();
    let mut rendered_all: Vec<ratatui::text::Line<'static>> = Vec::new();
    let test_cwd = super::test_cwd();
    crate::markdown::append_markdown(&full, None, Some(test_cwd.as_path()), &mut rendered_all);
    let rendered_all_strs = lines_to_plain_strings(&rendered_all);

    assert_eq!(
        streamed_strs, rendered_all_strs,
        "streamed output should match full render without dangling '-' lines"
    );
}

#[cfg(test)]
async fn loose_vs_tight_list_items_streaming_matches_full() {
    // Deltas extracted from the session log around 2025-08-27T00:33:18.216Z
    let deltas = vec![
        "\n\n",
        "Loose",
        " vs",
        ".",
        " tight",
        " list",
        " items",
        ":\n",
        "1",
        ".",
        " Tight",
        " item",
        "\n",
        "2",
        ".",
        " Another",
        " tight",
        " item",
        "\n\n",
        "1",
        ".",
        " Loose",
        " item",
        " with",
        " its",
        " own",
        " paragraph",
        ".\n\n",
        "  ",
        " This",
        " paragraph",
        " belongs",
        " to",
        " the",
        " same",
        " list",
        " item",
        ".\n\n",
        "2",
        ".",
        " Second",
        " loose",
        " item",
        " with",
        " a",
        " nested",
        " list",
        " after",
        " a",
        " blank",
        " line",
        ".\n\n",
        "  ",
        " -",
        " Nested",
        " bullet",
        " under",
        " a",
        " loose",
        " item",
        "\n",
        "  ",
        " -",
        " Another",
        " nested",
        " bullet",
        "\n\n",
    ];

    let streamed = simulate_stream_markdown_for_tests(&deltas, true);
    let streamed_strs = lines_to_plain_strings(&streamed);

    // Compute a full render for diagnostics only.
    let full: String = deltas.iter().copied().collect();
    let mut rendered_all: Vec<ratatui::text::Line<'static>> = Vec::new();
    let test_cwd = super::test_cwd();
    crate::markdown::append_markdown(&full, None, Some(test_cwd.as_path()), &mut rendered_all);

    // Also assert exact expected plain strings for clarity.
    let expected = vec![
        "Loose vs. tight list items:".to_string(),
        "".to_string(),
        "1. Tight item".to_string(),
        "2. Another tight item".to_string(),
        "3. Loose item with its own paragraph.".to_string(),
        "".to_string(),
        "   This paragraph belongs to the same list item.".to_string(),
        "4. Second loose item with a nested list after a blank line.".to_string(),
        "    - Nested bullet under a loose item".to_string(),
        "    - Another nested bullet".to_string(),
    ];
    assert_eq!(
        streamed_strs, expected,
        "expected exact rendered lines for loose/tight section"
    );
}

// Targeted tests derived from fuzz findings. Each asserts streamed == full render.
async fn assert_streamed_equals_full(deltas: &[&str]) {
    let streamed = simulate_stream_markdown_for_tests(deltas, true);
    let streamed_strs = lines_to_plain_strings(&streamed);
    let full: String = deltas.iter().copied().collect();
    let mut rendered: Vec<ratatui::text::Line<'static>> = Vec::new();
    let test_cwd = super::test_cwd();
    crate::markdown::append_markdown(&full, None, Some(test_cwd.as_path()), &mut rendered);
    let rendered_strs = lines_to_plain_strings(&rendered);
    assert_eq!(streamed_strs, rendered_strs, "full:\n---\n{full}\n---");
}

#[cfg(test)]
async fn fuzz_class_bullet_duplication_variant_1() {
    assert_streamed_equals_full(&["aph.\n- let one\n- bull", "et two\n\n  second paragraph \n"])
        .await;
}

#[cfg(test)]
async fn fuzz_class_bullet_duplication_variant_2() {
    assert_streamed_equals_full(&[
        "- e\n  c",
        "e\n- bullet two\n\n  second paragraph in bullet two\n",
    ])
    .await;
}

#[cfg(test)]
async fn streaming_html_block_then_text_matches_full() {
    assert_streamed_equals_full(&["HTML block:\n", "<div>inline block</div>\n", "more stuff\n"])
        .await;
}

pub(crate) fn mermaid_stream_suite() {
    // Exercise our Markdown/stream representation with literal diagram source.
    for fence in ["```", "~~~~"] {
        let source = format!("Before\n\n{fence}mermaid\nA --> B\n{fence}\n\nAfter\n");
        for split in 0..=source.len() {
            let mut collector = MarkdownStreamCollector::new(Some(60), &test_cwd());
            collector.push_delta(&source[..split]);
            let mut parts = collector.commit_complete_parts();
            collector.push_delta(&source[split..]);
            parts.extend(collector.commit_complete_parts());
            parts.extend(collector.finalize_parts());
            assert_eq!(
                parts
                    .iter()
                    .filter(|part| matches!(part, MarkdownPart::Mermaid { .. }))
                    .count(),
                1
            );
            let cell = AgentMessageCell::from_parts(parts, true);
            let lines = cell.transcript_lines(80);
            let text = lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(text.matches("A --> B").count(), 1);
            assert!(text.find("Before") < text.find("A --> B"));
            assert!(text.find("A --> B") < text.find("After"));
            assert!(!text.contains('\x1b'));
        }
    }

    let mut collector = MarkdownStreamCollector::new(None, &test_cwd());
    collector.push_delta("```mermaid\nA --> B\n");
    assert!(collector.commit_complete_parts().is_empty());
    let parts = collector.finalize_parts();
    assert!(
        parts
            .iter()
            .all(|part| matches!(part, MarkdownPart::Line(_)))
    );
    let text = parts
        .into_iter()
        .flat_map(MarkdownPart::into_lines)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("A --> B"));

    for source in [
        "```rust\nmermaid\n```\n",
        "````text\n```mermaid\nA --> B\n```\n````\n",
        "> ```mermaid\n> A --> B\n> ```\n",
        "- item\n\n  ```mermaid\n  A --> B\n  ```\n",
        "```mermaid\nA --> B\n    ```\n",
    ] {
        let mut collector = MarkdownStreamCollector::new(None, &test_cwd());
        collector.push_delta(source);
        assert!(
            collector
                .finalize_parts()
                .iter()
                .all(|part| matches!(part, MarkdownPart::Line(_)))
        );
    }

    let mut controller = crate::streaming::controller::StreamController::new(None, &test_cwd());
    controller.push("Before\n\n```mermaid\nA --> B\nB --> C\n```\n\nAfter\n");
    let mut cells = Vec::new();
    while controller.queued_lines() > 0 {
        if let (Some(cell), _) = controller.on_commit_tick_batch(1) {
            cells.push(cell);
        }
    }
    cells.extend(controller.finalize());
    assert_eq!(cells.iter().filter(|cell| cell.has_mermaid()).count(), 1);
    let diagram = cells
        .iter()
        .find(|cell| cell.has_mermaid())
        .expect("diagram cell");
    assert!(diagram.is_stream_continuation());
    let text = diagram
        .display_lines(80)
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("A --> B"));
    assert!(text.contains("B --> C"));
}
