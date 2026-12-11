//! Shared helpers for Orrery's YAML editors (Detail YAML and Apply) and
//! full-pane `gpui-kit` diff surfaces (Detail YAML review and Compare).

use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::diff::{
    Diff, DiffChangeIndicator, DiffFile, DiffHunkSeparator, DiffMode, DiffState,
};
use gpui_kit::component::h_flex;
use gpui_kit::component::input::{
    EditorState, LineDecoration, LineDecorationCollection, LineDecorationProvider, RopeExt as _,
    TabSize,
};
use gpui_kit::component::scroll::ScrollbarMode;
use gpui_kit::*;
use orrery_core::compare::TextDiff;
use orrery_core::edit::SourceLocation;

use crate::theme::*;

/// Standard 2-space soft tabs for Kubernetes YAML.
pub const YAML_TAB_SIZE: TabSize = TabSize {
    tab_size: 2,
    hard_tabs: false,
};

/// Pause between edits that starts a fresh undo transaction.
pub const YAML_UNDO_GROUP_INTERVAL: Duration = Duration::from_millis(500);

/// Debounce delay for live YAML syntax checks while typing.
pub const SYNTAX_CHECK_DEBOUNCE: Duration = Duration::from_millis(250);

/// Caret and selection ranges as returned by [`EditorState::selections`].
pub type SavedSelections = Vec<(Range<usize>, bool)>;

/// Applies Orrery's standard YAML editing settings (syntax highlighting, line
/// numbers, search, 2-space Tab indentation, and timed undo grouping).
pub fn configure_yaml_editor(state: EditorState) -> EditorState {
    state
        .language("yaml")
        .line_number(true)
        .searchable(true)
        .indent_with_tab(true)
        .tab_size(YAML_TAB_SIZE)
        .undo_group_interval(YAML_UNDO_GROUP_INTERVAL)
}

/// Highlights a single 0-based buffer row with an error tint and gutter icon.
struct ErrorLineDecoration {
    row: usize,
}

impl LineDecorationProvider for ErrorLineDecoration {
    fn line_decorations(&self, rows: Range<usize>, _cx: &App) -> Vec<LineDecoration> {
        if rows.contains(&self.row) {
            vec![
                LineDecoration::new(self.row)
                    .with_background(c(DANGER_BG))
                    .with_gutter_icon(IconName::CircleAlert.path(), c(DANGER)),
            ]
        } else {
            Vec::new()
        }
    }

    fn has_gutter_icons(&self) -> bool {
        true
    }
}

struct EmptyLineDecorations;

impl LineDecorationProvider for EmptyLineDecorations {
    fn line_decorations(&self, _rows: Range<usize>, _cx: &App) -> Vec<LineDecoration> {
        Vec::new()
    }
}

/// Creates a line decoration collection on `editor` ready to receive syntax
/// error highlights without reserving a gutter icon column while clear.
pub fn create_error_decorations(
    editor: &Entity<EditorState>,
    cx: &mut App,
) -> LineDecorationCollection {
    let collection = editor.update(cx, |e, cx| {
        e.create_line_decorations_collection(Rc::new(EmptyLineDecorations), cx)
    });
    collection.clear(cx);
    collection
}

/// Shows or clears the inline error highlight on `editor` for `location`.
pub fn set_error_location(
    collection: &LineDecorationCollection,
    editor: &Entity<EditorState>,
    location: Option<SourceLocation>,
    cx: &mut App,
) {
    match location {
        Some(loc) => {
            let last_row = editor.read(cx).text().lines_len().saturating_sub(1);
            let row = loc.row().min(last_row);
            collection.set_provider(Rc::new(ErrorLineDecoration { row }), cx);
        }
        None => collection.clear(cx),
    }
}

/// Replaces `editor`'s text while preserving caret/selection offsets when the
/// editor already held content (e.g. YAML reload or managedFields toggle).
pub fn set_value_preserving_selections(
    editor: &Entity<EditorState>,
    text: String,
    window: &mut Window,
    cx: &mut App,
) {
    editor.update(cx, |e, cx| {
        let had_text = e.text().len() > 0;
        let selections = had_text.then(|| e.selections());
        e.set_value(text, window, cx);
        if let Some(selections) = selections {
            e.set_selections(selections, cx);
        }
    });
}

/// Converts an `orrery_core` [`TextDiff`] into a `gpui-kit` [`DiffFile`]
/// highlighted as YAML.
pub fn diff_file_from_text_diff(path: &str, diff: &TextDiff) -> DiffFile {
    if diff.changes() == 0 {
        return DiffFile::unchanged(path.to_string(), &diff.right.join("\n")).with_language("yaml");
    }
    let patch = diff.to_unified_patch(path);
    DiffFile::parse(&patch)
        .ok()
        .and_then(|mut files| (!files.is_empty()).then(|| files.remove(0)))
        .unwrap_or_else(|| DiffFile::unchanged(path.to_string(), &diff.right.join("\n")))
        .with_language("yaml")
}

/// Renders a full-pane `gpui-kit` [`Diff`] styled to match Orrery's code surface.
pub fn render_diff_surface(state: &Entity<DiffState>) -> AnyElement {
    Diff::new(state)
        .header_visible(false)
        .horizontal_scrollbar_mode(ScrollbarMode::Hover)
        .change_indicator(DiffChangeIndicator::Signs)
        .hunk_separator(DiffHunkSeparator::LineInfo)
        .bg(c(CODE))
        .rounded(px(10.))
        .border_color(c(BORDER))
        .into_any_element()
}

/// Compact segmented toggle between Unified and Side-by-side diff modes.
pub fn diff_mode_toggle(
    id_prefix: &'static str,
    mode: DiffMode,
    on_change: impl Fn(DiffMode, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_change = Rc::new(on_change);
    let item = |suffix: &'static str, label: &'static str, target: DiffMode| {
        let active = mode == target;
        let on_change = on_change.clone();
        h_flex()
            .id(SharedString::from(format!("{id_prefix}-{suffix}")))
            .role(Role::Button)
            .aria_label(label)
            .aria_selected(active)
            .h(px(28.))
            .px(px(10.))
            .rounded(px(6.))
            .bg(c(if active { SELECTED_BG } else { CONTROL_BG }))
            .text_size(px(12.))
            .text_color(c(if active { TEXT } else { MUTED }))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(c(if active {
                    SELECTED_BG
                } else {
                    CONTROL_HOVER_BG
                }))
                .text_color(c(TEXT))
            })
            .on_click(move |_, window, cx| on_change(target, window, cx))
            .child(label)
    };
    h_flex()
        .id(SharedString::from(format!("{id_prefix}-mode")))
        .role(Role::Group)
        .aria_label("Diff display mode")
        .flex_none()
        .p(px(1.))
        .gap(px(2.))
        .rounded(px(8.))
        .border_1()
        .border_color(c(CONTROL_BORDER))
        .bg(c(CONTROL_BG))
        .child(item("unified", "Unified", DiffMode::Unified))
        .child(item("split", "Side by side", DiffMode::Split))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::diff::DiffFileStatus;
    use orrery_core::diff::Edit;
    use serde_json::json;
    use std::prelude::rust_2024::test;

    #[test]
    fn text_diff_converts_to_yaml_diff_file_across_all_shapes() {
        let modified = TextDiff::of(
            &json!({"apiVersion": "v1", "kind": "ConfigMap", "data": {"a": "1"}}),
            &json!({"apiVersion": "v1", "kind": "ConfigMap", "data": {"a": "2", "b": "3"}}),
        );
        let file = diff_file_from_text_diff("configmap.yaml", &modified);
        assert_eq!(file.language().as_ref(), "yaml");
        assert_eq!(file.status(), DiffFileStatus::Modified);
        assert!(file.has_changes());
        assert_eq!(file.additions(), 2);
        assert_eq!(file.deletions(), 1);

        let unchanged = TextDiff::of(
            &json!({"apiVersion": "v1", "kind": "ConfigMap"}),
            &json!({"apiVersion": "v1", "kind": "ConfigMap"}),
        );
        let file = diff_file_from_text_diff("same.yaml", &unchanged);
        assert_eq!(file.status(), DiffFileStatus::Unchanged);
        assert!(!file.has_changes());

        let created = TextDiff {
            left: Vec::new(),
            right: vec!["apiVersion: v1".into(), "kind: Namespace".into()],
            edits: vec![Edit::Insert(0), Edit::Insert(1)],
        };
        let file = diff_file_from_text_diff("new.yaml", &created);
        assert_eq!(file.status(), DiffFileStatus::Added);
        assert_eq!(file.additions(), 2);

        let deleted = TextDiff {
            left: vec!["apiVersion: v1".into()],
            right: Vec::new(),
            edits: vec![Edit::Delete(0)],
        };
        let file = diff_file_from_text_diff("old.yaml", &deleted);
        assert_eq!(file.status(), DiffFileStatus::Deleted);
        assert_eq!(file.deletions(), 1);

        // Blank lines inside multi-line YAML scalars remain valid patch lines.
        let multiline = TextDiff::of(
            &json!({"data": {"script": "echo hi\n\necho old\n"}}),
            &json!({"data": {"script": "echo hi\n\necho new\n"}}),
        );
        let file = diff_file_from_text_diff("multiline.yaml", &multiline);
        assert_eq!(file.status(), DiffFileStatus::Modified);
        assert_eq!(file.additions(), 1);
        assert_eq!(file.deletions(), 1);
    }
}
