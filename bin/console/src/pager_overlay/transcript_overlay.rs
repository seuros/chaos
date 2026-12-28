use std::io::Result;
use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Text};
use ratatui::widgets::{Paragraph, Widget, Wrap};

use crate::chatwidget::ActiveCellTranscriptKey;
use crate::history_cell::{HistoryCell, UserHistoryCell};
use crate::key_hint::KeyBinding;
use crate::render::renderable::Renderable;
use crate::style::user_message_style;
use crate::tui::{self, TuiEvent};

use super::pager_view::PagerView;
use super::{
    KEY_CTRL_C, KEY_CTRL_T, KEY_ENTER, KEY_ESC, KEY_LEFT, KEY_Q, KEY_RIGHT, PAGER_KEY_HINTS,
    PagerOverlay, render_key_hints, render_offset_content,
};

enum Content {
    Cell(Arc<dyn HistoryCell>, Style),
    Paragraph(Box<Paragraph<'static>>),
    Generic(Box<dyn Renderable>),
}

/// Keep paragraph content typed so scrolling need not rasterize skipped rows.
pub(super) struct CachedRenderable {
    content: Content,
    top_padding: u16,
    measurement: std::cell::Cell<Option<(u16, u16)>>,
}

impl CachedRenderable {
    fn new(content: Content, top_padding: u16) -> Self {
        Self {
            content,
            top_padding,
            measurement: std::cell::Cell::new(None),
        }
    }

    pub(super) fn generic(renderable: Box<dyn Renderable>) -> Self {
        Self::new(Content::Generic(renderable), 0)
    }

    pub(super) fn paragraph(paragraph: Paragraph<'static>, top_padding: u16) -> Self {
        Self::new(Content::Paragraph(Box::new(paragraph)), top_padding)
    }

    pub(super) fn desired_height(&self, width: u16) -> u16 {
        if let Some((w, height)) = self.measurement.get()
            && w == width
        {
            return height.saturating_add(self.top_padding);
        }
        let height = match &self.content {
            Content::Generic(r) => return r.desired_height(width),
            Content::Cell(cell, _) => cell.desired_transcript_height(width),
            Content::Paragraph(p) => p.desired_height(width),
        };
        self.measurement.set(Some((width, height)));
        height.saturating_add(self.top_padding)
    }

    pub(super) fn render_rows(&mut self, mut area: Rect, buf: &mut Buffer, skip: u16) {
        let padding = self.top_padding.saturating_sub(skip).min(area.height);
        area.y += padding;
        area.height -= padding;
        let offset = skip.saturating_sub(self.top_padding);
        if area.is_empty() {
            return;
        }

        match &mut self.content {
            Content::Cell(cell, style) => {
                Paragraph::new(Text::from(cell.transcript_lines(area.width)))
                    .style(*style)
                    .wrap(Wrap { trim: false })
                    .scroll((offset, 0))
                    .render(area, buf)
            }
            Content::Paragraph(p) => {
                // scroll consumes the paragraph; reuse its text across frames.
                **p = std::mem::take(&mut **p).scroll((offset, 0));
                Widget::render(&**p, area, buf);
            }
            Content::Generic(r) if offset == 0 => r.render(area, buf),
            Content::Generic(r) => {
                render_offset_content(area, buf, &**r, offset);
            }
        }
    }
}

/// Cache key for the active-cell "live tail" appended to the transcript overlay.
///
/// Changing any field implies a different rendered tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LiveTailKey {
    /// Current terminal width, which affects wrapping.
    pub(super) width: u16,
    /// Revision that changes on in-place active cell transcript updates.
    pub(super) revision: u64,
    /// Whether the tail should be treated as a continuation for spacing.
    pub(super) is_stream_continuation: bool,
    /// Optional animation tick to refresh spinners/progress indicators.
    pub(super) animation_tick: Option<u64>,
}

pub(crate) struct TranscriptOverlay {
    /// Pager UI state and the renderables currently displayed.
    pub(super) view: PagerView,
    /// Committed transcript cells (does not include the live tail).
    cells: Vec<Arc<dyn HistoryCell>>,
    highlight_cell: Option<usize>,
    /// Cache key for the render-only live tail appended after committed cells.
    live_tail_key: Option<LiveTailKey>,
    is_done: bool,
}

impl TranscriptOverlay {
    /// Creates a transcript overlay for a fixed set of committed cells.
    pub(crate) fn new(transcript_cells: Vec<Arc<dyn HistoryCell>>) -> Self {
        Self {
            view: PagerView::with_chunks(
                Self::render_cells(&transcript_cells, /*highlight_cell*/ None),
                "T R A N S C R I P T".to_string(),
                usize::MAX,
            ),
            cells: transcript_cells,
            highlight_cell: None,
            live_tail_key: None,
            is_done: false,
        }
    }

    fn render_cells(
        cells: &[Arc<dyn HistoryCell>],
        highlight_cell: Option<usize>,
    ) -> Vec<CachedRenderable> {
        cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let style = if !c.as_any().is::<UserHistoryCell>() {
                    Style::default()
                } else if highlight_cell == Some(i) {
                    user_message_style().reversed()
                } else {
                    user_message_style()
                };
                let padding = u16::from(i > 0 && !c.is_stream_continuation());
                CachedRenderable::new(Content::Cell(c.clone(), style), padding)
            })
            .collect()
    }

    /// Insert a committed history cell while keeping any cached live tail.
    pub(crate) fn insert_cell(&mut self, cell: Arc<dyn HistoryCell>) {
        let follow_bottom = self.view.is_scrolled_to_bottom();
        let had_prior_cells = !self.cells.is_empty();
        let tail_renderable = self.take_live_tail_renderable();
        self.cells.push(cell);
        self.view.renderables = Self::render_cells(&self.cells, self.highlight_cell);
        if let Some(mut tail) = tail_renderable {
            if !had_prior_cells
                && self
                    .live_tail_key
                    .is_some_and(|key| !key.is_stream_continuation)
            {
                tail.top_padding = 1;
            }
            self.view.renderables.push(tail);
        }
        if follow_bottom {
            self.view.scroll_offset = usize::MAX;
        }
    }

    /// Replace committed transcript cells while keeping any cached in-progress output.
    pub(crate) fn replace_cells(&mut self, cells: Vec<Arc<dyn HistoryCell>>) {
        let follow_bottom = self.view.is_scrolled_to_bottom();
        self.cells = cells;
        if self
            .highlight_cell
            .is_some_and(|idx| idx >= self.cells.len())
        {
            self.highlight_cell = None;
        }
        self.rebuild_renderables();
        if follow_bottom {
            self.view.scroll_offset = usize::MAX;
        }
    }

    /// Sync the active-cell live tail with the current width and cell state.
    pub(crate) fn sync_live_tail(
        &mut self,
        width: u16,
        active_key: Option<ActiveCellTranscriptKey>,
        compute_lines: impl FnOnce(u16) -> Option<Vec<Line<'static>>>,
    ) {
        let next_key = active_key.map(|key| LiveTailKey {
            width,
            revision: key.revision,
            is_stream_continuation: key.is_stream_continuation,
            animation_tick: key.animation_tick,
        });

        if self.live_tail_key == next_key {
            return;
        }
        let follow_bottom = self.view.is_scrolled_to_bottom();

        self.take_live_tail_renderable();
        self.live_tail_key = next_key;

        if let Some(key) = next_key {
            let lines = compute_lines(width).unwrap_or_default();
            if !lines.is_empty() {
                self.view.renderables.push(Self::live_tail_renderable(
                    lines,
                    !self.cells.is_empty(),
                    key.is_stream_continuation,
                ));
            }
        }
        if follow_bottom {
            self.view.scroll_offset = usize::MAX;
        }
    }

    pub(crate) fn set_highlight_cell(&mut self, cell: Option<usize>) {
        self.highlight_cell = cell;
        self.rebuild_renderables();
        if let Some(idx) = self.highlight_cell {
            self.view.scroll_chunk_into_view(idx);
        }
    }

    /// Returns whether the underlying pager view is currently pinned to the bottom.
    pub(crate) fn is_scrolled_to_bottom(&self) -> bool {
        self.view.is_scrolled_to_bottom()
    }

    fn rebuild_renderables(&mut self) {
        let tail_renderable = self.take_live_tail_renderable();
        self.view.renderables = Self::render_cells(&self.cells, self.highlight_cell);
        if let Some(tail) = tail_renderable {
            self.view.renderables.push(tail);
        }
    }

    /// Removes and returns the cached live-tail renderable, if present.
    fn take_live_tail_renderable(&mut self) -> Option<CachedRenderable> {
        (self.view.renderables.len() > self.cells.len()).then(|| self.view.renderables.pop())?
    }

    fn live_tail_renderable(
        lines: Vec<Line<'static>>,
        has_prior_cells: bool,
        is_stream_continuation: bool,
    ) -> CachedRenderable {
        let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
        CachedRenderable::paragraph(
            paragraph,
            u16::from(has_prior_cells && !is_stream_continuation),
        )
    }

    pub(crate) fn handle_event(&mut self, tui: &mut tui::Tui, event: TuiEvent) -> Result<()> {
        match event {
            TuiEvent::Key(key_event) => match key_event {
                e if KEY_Q.is_press(e) || KEY_CTRL_C.is_press(e) || KEY_CTRL_T.is_press(e) => {
                    self.is_done = true;
                    Ok(())
                }
                other => self.view.handle_key_event(tui, other),
            },
            TuiEvent::Mouse(mouse_event) => self.view.handle_mouse_event(tui, mouse_event),
            TuiEvent::Draw => {
                tui.draw(u16::MAX, |frame| {
                    self.render(frame.area(), frame.buffer);
                })?;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        self.is_done
    }

    #[cfg(test)]
    pub(crate) fn committed_cell_count(&self) -> usize {
        self.cells.len()
    }
}

impl PagerOverlay for TranscriptOverlay {
    fn view(&mut self) -> &mut PagerView {
        &mut self.view
    }

    fn render_hints(&self, area: Rect, buf: &mut Buffer) {
        let line1 = Rect::new(area.x, area.y, area.width, 1);
        let line2 = Rect::new(area.x, area.y.saturating_add(1), area.width, 1);
        render_key_hints(line1, buf, PAGER_KEY_HINTS);

        let mut pairs: Vec<(&[KeyBinding], &str)> = vec![(&[KEY_Q], "to quit")];
        if self.highlight_cell.is_some() {
            pairs.push((&[KEY_ESC, KEY_LEFT], "to edit prev"));
            pairs.push((&[KEY_RIGHT], "to edit next"));
            pairs.push((&[KEY_ENTER], "to edit message"));
        } else {
            pairs.push((&[KEY_ESC], "to edit prev"));
        }
        render_key_hints(line2, buf, &pairs);
    }
}
