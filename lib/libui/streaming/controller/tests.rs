use super::*;
use crate::test_support::full_markdown_render;
use crate::test_support::loose_vs_tight_deltas;
use crate::test_support::loose_vs_tight_rendered_lines;
use crate::test_support::plain_line_strings;
use crate::test_support::test_cwd;

pub(crate) async fn controller_loose_vs_tight_with_commit_ticks_matches_full() {
    let mut ctrl = StreamController::new(None, &test_cwd());
    let mut lines = Vec::new();

    // Exact deltas from the session log (section: Loose vs. tight list items)
    let deltas = loose_vs_tight_deltas();

    // Simulate streaming with a commit tick attempt after each delta.
    for d in deltas.iter() {
        ctrl.push(d);
        while let (Some(cell), idle) = ctrl.on_commit_tick() {
            lines.extend(cell.transcript_lines(u16::MAX));
            if idle {
                break;
            }
        }
    }
    // Finalize and flush remaining lines now.
    if let Some(cell) = ctrl.finalize() {
        lines.extend(cell.transcript_lines(u16::MAX));
    }

    let streamed: Vec<_> = plain_line_strings(&lines)
        .into_iter()
        // skip • and 2-space indentation
        .map(|s| s.chars().skip(2).collect::<String>())
        .collect();

    // Full render of the same source
    let source: String = deltas.iter().copied().collect();
    let rendered = full_markdown_render(&source);
    let rendered_strs = plain_line_strings(&rendered);

    assert_eq!(streamed, rendered_strs);

    // Also assert exact expected plain strings for clarity.
    let expected = loose_vs_tight_rendered_lines();
    assert_eq!(
        streamed, expected,
        "expected exact rendered lines for loose/tight section"
    );
}
