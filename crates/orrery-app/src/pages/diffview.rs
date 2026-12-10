//! A unified line diff of two YAML texts, highlighted like the YAML tab, with
//! long unchanged runs collapsed into a row that opens them. Used by the
//! Compare tab (one object in two clusters) and the Revisions tab (a
//! workload's pod template between two revisions).

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::component::highlighter::{HighlightTheme, SyntaxHighlighter};
use gpui_kit::component::{ActiveTheme as _, Rope, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::compare::TextDiff;
use orrery_core::diff::{Edit, Row, rows};

use crate::theme::*;

/// Syntax-highlighting theme handle captured on the UI thread so tree-sitter
/// YAML highlighting can run on a background thread.
pub type DiffTheme = Arc<HighlightTheme>;

/// Unchanged lines kept around each change.
const CONTEXT: usize = 3;
pub const ROW_H: f32 = 20.;

type Styles = Vec<(Range<usize>, HighlightStyle)>;

pub struct DiffView {
    pub diff: TextDiff,
    left: Vec<Styles>,
    right: Vec<Styles>,
    /// Collapsed runs the user opened, by their first old line.
    expanded: HashSet<usize>,
    rows: Vec<Row>,
}

impl DiffView {
    /// Captures the active syntax-highlighting theme on the UI thread.
    pub fn theme(cx: &App) -> DiffTheme {
        cx.theme().highlight_theme.clone()
    }

    /// Parses and highlights both sides of `diff` using a pre-captured theme.
    /// Safe to run on a background thread.
    pub fn with_theme(diff: TextDiff, theme: &DiffTheme) -> Self {
        let left = highlight(&diff.left, theme);
        let right = highlight(&diff.right, theme);
        let mut this = Self {
            diff,
            left,
            right,
            expanded: HashSet::new(),
            rows: Vec::new(),
        };
        this.rebuild();
        this
    }

    fn rebuild(&mut self) {
        let expanded = &self.expanded;
        self.rows = rows(&self.diff.edits, CONTEXT, &|old| expanded.contains(&old));
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// Keeps the runs opened in `old`, the view this one replaces after a
    /// refetch, when the text is the same (see
    /// [`orrery_core::compare::carry_expanded`]).
    pub fn carry_from(&mut self, old: &DiffView) {
        self.expanded = orrery_core::compare::carry_expanded(&old.diff, &old.expanded, &self.diff);
        self.rebuild();
    }

    /// Opens the collapsed run starting at old line `old`.
    pub fn expand(&mut self, old: usize) {
        self.expanded.insert(old);
        self.rebuild();
    }

    /// Row `ix`; a collapsed row calls `on_expand` with its first old line.
    pub fn render_row(
        &self,
        id: &str,
        ix: usize,
        on_expand: impl Fn(usize, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let Some(row) = self.rows.get(ix) else {
            return div().h(px(ROW_H)).into_any_element();
        };
        let gutter = |n: Option<usize>| {
            div()
                .w(px(44.))
                .flex_none()
                .pr(px(8.))
                .text_right()
                .text_color(c(DISABLED))
                .child(n.map(|n| (n + 1).to_string()).unwrap_or_default())
        };
        let line = h_flex()
            .id(SharedString::from(format!("{id}-{ix}")))
            .w_full()
            .h(px(ROW_H))
            .font_family(MONO_FONT)
            .text_size(px(12.))
            .line_height(px(ROW_H))
            .whitespace_nowrap();
        match *row {
            Row::Collapsed { old, count, .. } => line
                .bg(c(NEUTRAL_BG))
                .text_color(c(MUTED))
                .cursor_pointer()
                .hover(|s| s.text_color(c(TEXT)))
                .child(div().w(px(102.)).flex_none())
                .child(format!(
                    "{count} unchanged line{}",
                    if count == 1 { "" } else { "s" }
                ))
                .on_click(move |_, window, cx| on_expand(old, window, cx))
                .into_any_element(),
            Row::Line(edit) => {
                let (old, new, marker, bg, fg) = match edit {
                    Edit::Equal(i, j) => (Some(i), Some(j), " ", None, FAINT),
                    Edit::Delete(i) => (Some(i), None, "−", Some(DANGER_BG), DANGER_TEXT),
                    Edit::Insert(j) => (None, Some(j), "+", Some(OK_BG), OK),
                };
                let (text, styles) = match edit {
                    Edit::Equal(i, _) | Edit::Delete(i) => (&self.diff.left[i], &self.left[i]),
                    Edit::Insert(j) => (&self.diff.right[j], &self.right[j]),
                };
                line.when_some(bg, |d, bg| d.bg(c(bg)))
                    .child(gutter(old))
                    .child(gutter(new))
                    .child(div().w(px(14.)).flex_none().text_color(c(fg)).child(marker))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_color(c(TEXT_SOFT))
                            .child(
                                StyledText::new(SharedString::from(text.clone()))
                                    .with_highlights(styles.iter().cloned()),
                            ),
                    )
                    .into_any_element()
            }
        }
    }
}

/// Highlight styles per line, relative to the line, from one parse of the
/// whole text (the YAML tab's grammar and theme).
fn highlight(lines: &[String], theme: &DiffTheme) -> Vec<Styles> {
    let text = lines.join("\n");
    let rope = Rope::from(text.as_str());
    let mut h = SyntaxHighlighter::new("yaml");
    h.update(None, &rope, None);
    let mut out = Vec::with_capacity(lines.len());
    let mut start = 0;
    for line in lines {
        let range = start..start + line.len();
        let styles = h
            .styles(&range, &**theme)
            .into_iter()
            .filter(|(r, _)| r.start >= range.start && r.end <= range.end && r.start < r.end)
            .map(|(r, s)| (r.start - start..r.end - start, s))
            .collect();
        out.push(styles);
        start = range.end + 1;
    }
    out
}
