use super::dialog_common::{Footer, FooterKey};
use super::field_view::{FieldStyles, FieldView};
use super::line_edit::LineEditor;
use crate::hooks::{self, HookVars};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use std::cell::Cell;

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Bookmark,
    Revision,
    Path,
    Msg,
}

const FIELDS: [Field; 4] = [Field::Path, Field::Revision, Field::Bookmark, Field::Msg];
const LABEL_WIDTH: u16 = 12;
/// Shown for an empty Path: there is no bookmark for the template to use yet.
const PATH_PLACEHOLDER: &str = "follows the bookmark";
/// Shown under a focused Path, which has no cursor and takes no typing.
const PATH_HINT: &str = "set by the workspace-path template · ←/→ scroll";

pub(crate) struct CreateDialogValues {
    pub(crate) bookmark: String,
    pub(crate) revision: String,
    pub(crate) path: String,
    pub(crate) msg: String,
}

/// The Create dialog's form.
///
/// Path is read-only: it is always the `workspace-path` template expanded for
/// the current bookmark (`ji new --path` is the override). It can be focused
/// and scrolled, but nothing edits it.
pub(crate) struct CreateDialog {
    bookmark: String,
    revision: String,
    msg: String,
    active_field: Field,
    cursor_pos: usize,
    /// Selection anchor (byte offset). Selection spans from anchor to `cursor_pos`.
    selection_anchor: Option<usize>,
    default_path_template: String,
    repo_name: String,
    home: String,
    default_workspace_path: String,
    /// Change IDs available for cycling (newest-first).
    revision_choices: Vec<String>,
    /// Current index into `revision_choices` when cycling; None for free-text mode.
    revision_index: Option<usize>,
    /// A required field a confirmation found empty, marked until the next
    /// edit.
    missing: Option<Field>,
    /// The focused field's window onto its value, as last drawn. `draw`
    /// resolves and stores it; keys move the cursor (or scroll Path), and the
    /// next draw moves the window no further than it must.
    view: Cell<FieldView>,
}

impl CreateDialog {
    pub(crate) fn new() -> Self {
        Self {
            bookmark: String::new(),
            revision: "@".to_string(),
            msg: String::new(),
            active_field: Field::Bookmark,
            cursor_pos: 0,
            selection_anchor: None,
            default_path_template: String::new(),
            repo_name: String::new(),
            home: String::new(),
            default_workspace_path: String::new(),
            revision_choices: Vec::new(),
            revision_index: None,
            missing: None,
            view: Cell::new(FieldView::start()),
        }
    }

    pub(crate) fn reset(
        &mut self,
        path_template: &str,
        repo_name: &str,
        revision: &str,
        home: &str,
        default_workspace_path: &str,
    ) {
        self.bookmark.clear();
        self.revision = revision.to_string();
        self.msg.clear();
        self.active_field = Field::Bookmark;
        self.cursor_pos = 0;
        self.selection_anchor = None;
        self.default_path_template = path_template.to_string();
        self.repo_name = repo_name.to_string();
        self.home = home.to_string();
        self.default_workspace_path = default_workspace_path.to_string();
        self.revision_choices.clear();
        self.revision_index = None;
        self.view.set(FieldView::start());
    }

    /// The focused field's label, for tests that check focus survives.
    #[cfg(test)]
    pub(crate) fn focus_label(&self) -> &'static str {
        match self.active_field {
            Field::Path => "Path",
            Field::Revision => "Revision",
            Field::Bookmark => "Bookmark",
            Field::Msg => "Message",
        }
    }

    /// Where revision cycling stands, for tests that check it survives.
    #[cfg(test)]
    pub(crate) fn revision_cycle_index(&self) -> Option<usize> {
        self.revision_index
    }

    /// `Enter` creates the workspace; it is dim until there is a bookmark.
    pub(crate) fn footer(&self) -> Footer<'static> {
        Footer::new(vec![
            FooterKey::proceed("Enter", "create").available(!self.bookmark.is_empty()),
            FooterKey::secondary("Tab", "switch"),
            FooterKey::secondary("Esc", "cancel"),
        ])
    }

    pub(crate) fn values(&self) -> CreateDialogValues {
        CreateDialogValues {
            bookmark: self.bookmark.clone(),
            revision: self.revision.clone(),
            path: self.computed_default_path(),
            msg: self.msg.clone(),
        }
    }

    /// The first required field that is empty, marked inline and focused, as
    /// the name a refusal can give it; `None` when the form is complete. Path
    /// follows the bookmark, so the bookmark is the only one.
    pub(crate) fn mark_missing(&mut self) -> Option<&'static str> {
        if !self.bookmark.is_empty() {
            return None;
        }
        self.missing = Some(Field::Bookmark);
        self.focus(Field::Bookmark);
        Some("a bookmark name")
    }

    /// Set the revision choices available for left/right cycling.
    pub(crate) fn set_revision_choices(&mut self, choices: Vec<String>) {
        self.revision_index = choices.iter().position(|id| id == &self.revision);
        self.revision_choices = choices;
    }

    /// Whether the Revision field is currently active.
    pub(crate) fn active_is_revision(&self) -> bool {
        self.active_field == Field::Revision
    }

    /// Cycle through revision choices by `delta` (+1 = older, -1 = newer).
    /// Returns the new `change_id` if cycling occurred, None if no choices available.
    pub(crate) fn cycle_revision(&mut self, delta: isize) -> Option<&str> {
        if self.revision_choices.is_empty() {
            return None;
        }
        let len = self.revision_choices.len();
        let current = self.revision_index.unwrap_or(0);
        let next = (current as isize + delta).rem_euclid(len as isize) as usize;
        self.revision_index = Some(next);
        self.revision = self.revision_choices[next].clone();
        self.cursor_pos = self.revision.len();
        self.clear_selection();
        Some(&self.revision)
    }

    /// Exit revision cycling mode (called when the user edits the field manually).
    fn exit_revision_cycle(&mut self) {
        if self.active_field == Field::Revision {
            self.revision_index = None;
        }
    }

    fn computed_default_path(&self) -> String {
        if self.bookmark.is_empty() {
            return String::new();
        }
        let sanitized = self.bookmark.replace('/', "-");
        let mut vars = HookVars::new();
        vars.insert("home".into(), self.home.clone());
        vars.insert("repo".into(), self.repo_name.clone());
        vars.insert("bookmark".into(), sanitized);
        vars.insert(
            "default_workspace_path".into(),
            self.default_workspace_path.clone(),
        );
        hooks::expand(&self.default_path_template, &vars)
    }

    // -- Selection helpers --

    fn selection_range(&self) -> Option<(usize, usize)> {
        self.selection_anchor.map(|anchor| {
            if anchor <= self.cursor_pos {
                (anchor, self.cursor_pos)
            } else {
                (self.cursor_pos, anchor)
            }
        })
    }

    fn delete_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection_range() else {
            return false;
        };
        let Some(text) = self.active_text_mut() else {
            return false;
        };
        text.drain(start..end);
        self.cursor_pos = start;
        self.selection_anchor = None;
        true
    }

    fn clear_selection(&mut self) {
        self.selection_anchor = None;
    }

    // -- Key handling --

    /// Dialog-internal key handling: field navigation, cursor movement, and
    /// text editing. Enter/Esc and revision cycling (which drives the graph
    /// pane) stay with the App. Arm order is semantic: the bare `Char(c)`
    /// insert arm has no modifier guard, so the guarded Ctrl/Alt arms must
    /// stay physically ahead of it (an unhandled modifier combo inserts the
    /// plain character).
    pub(crate) fn handle_key(&mut self, key: KeyEvent) {
        self.missing = None;
        match key.code {
            KeyCode::Tab | KeyCode::Down => {
                self.next_field();
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.prev_field();
            }
            _ if self.active_field == Field::Path => {
                self.handle_path_key(key);
            }
            KeyCode::Left => {
                self.move_left();
            }
            KeyCode::Right => {
                self.move_right();
            }
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.move_home();
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.move_end();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.delete_to_start();
            }
            KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.delete_to_end();
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.delete_word_backward();
            }
            KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::ALT) => {
                self.move_word_backward();
            }
            KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::ALT) => {
                self.move_word_forward();
            }
            KeyCode::Char(c) => {
                self.insert_char(c);
            }
            KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
                self.delete_word_backward();
            }
            KeyCode::Backspace => {
                self.delete_char();
            }
            _ => {}
        }
    }

    /// Path's keys scroll its window; nothing edits it.
    fn handle_path_key(&self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let view = match key.code {
            KeyCode::Left => self.path_view().scrolled(-1),
            KeyCode::Right => self.path_view().scrolled(1),
            KeyCode::Char('a') if ctrl => FieldView::start(),
            KeyCode::Char('e') if ctrl => FieldView::end(),
            _ => return,
        };
        self.view.set(view);
    }

    /// Path's window as drawn, resolved against the current path.
    fn path_view(&self) -> FieldView {
        self.view.get().resolve(&self.computed_default_path(), None)
    }

    // -- Field navigation --

    pub(crate) fn next_field(&mut self) {
        let idx = FIELDS
            .iter()
            .position(|f| *f == self.active_field)
            .unwrap_or(0);
        self.focus(FIELDS[(idx + 1) % FIELDS.len()]);
    }

    pub(crate) fn prev_field(&mut self) {
        let idx = FIELDS
            .iter()
            .position(|f| *f == self.active_field)
            .unwrap_or(0);
        self.focus(FIELDS[(idx + FIELDS.len() - 1) % FIELDS.len()]);
    }

    /// Keyboard focus: the cursor goes to the end of the value, and the window
    /// starts from the field's unfocused one, so the next draw scrolls only as
    /// far as the cursor needs.
    fn focus(&mut self, field: Field) {
        self.active_field = field;
        self.cursor_pos = self.active_ref().len();
        self.clear_selection();
        self.view.set(Self::unfocused_view(field));
    }

    /// The window a field shows while unfocused: Path its end, where it
    /// differs from other workspaces' paths; an editable field its start.
    fn unfocused_view(field: Field) -> FieldView {
        if field == Field::Path {
            FieldView::end()
        } else {
            FieldView::start()
        }
    }

    // -- Editing --
    //
    // Text/cursor mutation delegates to `LineEditor` (grapheme-aware);
    // the dialog layers its field-specific semantics on top: the bookmark
    // space ban, revision-cycle exits, and selection handling. With Path
    // focused there is no editor, so every edit is a no-op.

    pub(crate) fn insert_char(&mut self, c: char) {
        if self.active_field == Field::Bookmark && c == ' ' {
            return;
        }
        self.exit_revision_cycle();
        self.delete_selection();
        if let Some(mut editor) = self.editor() {
            editor.insert_char(c);
        }
    }

    pub(crate) fn delete_char(&mut self) {
        self.exit_revision_cycle();
        if self.delete_selection() {
            return;
        }
        if let Some(mut editor) = self.editor() {
            editor.backspace();
        }
    }

    pub(crate) fn delete_to_start(&mut self) {
        self.exit_revision_cycle();
        if self.delete_selection() {
            return;
        }
        if let Some(mut editor) = self.editor() {
            editor.delete_to_start();
        }
    }

    pub(crate) fn delete_to_end(&mut self) {
        self.exit_revision_cycle();
        if self.delete_selection() {
            return;
        }
        if let Some(mut editor) = self.editor() {
            editor.delete_to_end();
        }
    }

    pub(crate) fn delete_word_backward(&mut self) {
        self.exit_revision_cycle();
        if self.delete_selection() {
            return;
        }
        if let Some(mut editor) = self.editor() {
            editor.delete_word_backward();
        }
    }

    // -- Cursor movement --

    pub(crate) fn move_left(&mut self) {
        self.clear_selection();
        if let Some(mut editor) = self.editor() {
            editor.move_left();
        }
    }

    pub(crate) fn move_right(&mut self) {
        self.clear_selection();
        if let Some(mut editor) = self.editor() {
            editor.move_right();
        }
    }

    pub(crate) fn move_word_backward(&mut self) {
        self.clear_selection();
        if let Some(mut editor) = self.editor() {
            editor.move_word_backward();
        }
    }

    pub(crate) fn move_word_forward(&mut self) {
        self.clear_selection();
        if let Some(mut editor) = self.editor() {
            editor.move_word_forward();
        }
    }

    pub(crate) fn move_home(&mut self) {
        self.clear_selection();
        if let Some(mut editor) = self.editor() {
            editor.move_home();
        }
    }

    pub(crate) fn move_end(&mut self) {
        self.clear_selection();
        if let Some(mut editor) = self.editor() {
            editor.move_end();
        }
    }

    // -- Mouse --

    /// Returns (`field_index`, `byte_offset`) if the position hits a field value
    /// area. Columns map through the window each field is drawn with, so the
    /// offset is the grapheme under the pointer.
    pub(crate) fn hit_test(&self, area: Rect, col: u16, row: u16) -> Option<(usize, usize)> {
        let (inner, _) = self.layout(area);
        let value_x_start = inner.x + LABEL_WIDTH;
        let width = usize::from(inner.width.saturating_sub(LABEL_WIDTH));

        for (i, field) in FIELDS.iter().enumerate() {
            let field_y = inner.y + 1 + (i as u16 * 2);
            if row == field_y && col >= value_x_start {
                let Some(text) = self.text(*field) else {
                    return Some((i, 0));
                };
                let active = self.active_field == *field;
                let view = if active {
                    self.view.get()
                } else {
                    Self::unfocused_view(*field)
                };
                let caret = active.then_some(self.cursor_pos);
                let offset =
                    view.with_width(width)
                        .offset_at(text, caret, usize::from(col - value_x_start));
                return Some((i, offset));
            }
        }
        None
    }

    /// Mouse focus keeps the clicked offset and adopts the window the click
    /// was mapped through, so nothing moves under the pointer.
    pub(crate) fn click_at(&mut self, field_index: usize, byte_offset: usize) {
        let Some(&field) = FIELDS.get(field_index) else {
            return;
        };
        if field != self.active_field {
            self.view.set(Self::unfocused_view(field));
        }
        self.active_field = field;
        self.cursor_pos = byte_offset.min(self.active_ref().len());
        self.selection_anchor = None;
    }

    pub(crate) fn drag_to(&mut self, field_index: usize, byte_offset: usize) {
        if self.active_field != Field::Path && FIELDS.get(field_index) == Some(&self.active_field) {
            let clamped = byte_offset.min(self.active_ref().len());
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor_pos);
            }
            self.cursor_pos = clamped;
        }
    }

    // -- Field text --

    /// An editable field's text; `None` for Path, which has no stored text.
    fn text(&self, field: Field) -> Option<&str> {
        match field {
            Field::Bookmark => Some(&self.bookmark),
            Field::Revision => Some(&self.revision),
            Field::Path => None,
            Field::Msg => Some(&self.msg),
        }
    }

    fn active_ref(&self) -> &str {
        self.text(self.active_field).unwrap_or("")
    }

    fn active_text_mut(&mut self) -> Option<&mut String> {
        match self.active_field {
            Field::Bookmark => Some(&mut self.bookmark),
            Field::Revision => Some(&mut self.revision),
            Field::Path => None,
            Field::Msg => Some(&mut self.msg),
        }
    }

    /// Line-editor view over the active field and the shared cursor; `None`
    /// while Path is focused.
    fn editor(&mut self) -> Option<LineEditor<'_>> {
        let text = match self.active_field {
            Field::Bookmark => &mut self.bookmark,
            Field::Revision => &mut self.revision,
            Field::Path => return None,
            Field::Msg => &mut self.msg,
        };
        Some(LineEditor {
            text,
            cursor: &mut self.cursor_pos,
        })
    }

    /// Compute dialog inner area. Used by both `draw()` and `hit_test()`.
    fn layout(&self, area: Rect) -> (Rect, Rect) {
        let width = 64.min(area.width.saturating_sub(4));
        let height = 14.min(area.height.saturating_sub(2));
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);
        let inner = Rect::new(
            dialog_area.x + 1,
            dialog_area.y + 1,
            dialog_area.width.saturating_sub(2),
            dialog_area.height.saturating_sub(2),
        );
        (inner, dialog_area)
    }

    // -- Rendering --

    /// The value spans of one field row.
    fn value_spans<'a>(&'a self, field: Field, path: &'a str, width: usize) -> Vec<Span<'a>> {
        let active = self.active_field == field;
        let styles = FieldStyles::dialog(active);
        let placeholder = Style::default().dim().italic();
        let Some(text) = self.text(field) else {
            if path.is_empty() {
                return vec![Span::styled(PATH_PLACEHOLDER, placeholder)];
            }
            let view = if active {
                let view = self.view.get().with_width(width).resolve(path, None);
                self.view.set(view);
                view
            } else {
                Self::unfocused_view(field).with_width(width)
            };
            return view.spans(path, None, None, &styles);
        };
        if text.is_empty() && self.missing == Some(field) {
            let mut spans = Vec::new();
            if active {
                spans.push(Span::styled(" ", styles.caret));
            }
            spans.push(Span::styled("required", placeholder));
            return spans;
        }
        if !active {
            return Self::unfocused_view(field)
                .with_width(width)
                .spans(text, None, None, &styles);
        }
        let caret = Some(self.cursor_pos);
        let view = self.view.get().with_width(width).resolve(text, caret);
        self.view.set(view);
        let selection = self.selection_range().map(|(start, end)| start..end);
        view.spans(text, caret, selection, &styles)
    }

    pub(crate) fn draw(&self, frame: &mut Frame, area: Rect) {
        let (inner, dialog_area) = self.layout(area);

        frame.render_widget(Clear, dialog_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().dim())
            .title(" Create Workspace ");
        frame.render_widget(block, dialog_area);

        if inner.height < 8 || inner.width < 20 {
            return;
        }

        let width = usize::from(inner.width.saturating_sub(LABEL_WIDTH));
        let path = self.computed_default_path();
        let labels = [
            (Field::Path, "  Path:     "),
            (Field::Revision, "  Revision: "),
            (Field::Bookmark, "  Bookmark: "),
            (Field::Msg, "  Message:  "),
        ];
        for (i, (field, label)) in labels.iter().enumerate() {
            let label_style = if self.missing == Some(*field) {
                Style::default().fg(Color::Red)
            } else {
                Style::default().dim()
            };
            let mut spans = vec![Span::styled(*label, label_style)];
            spans.extend(self.value_spans(*field, &path, width));
            frame.render_widget(
                Paragraph::new(Line::from(spans)),
                Rect::new(inner.x, inner.y + 1 + (i as u16 * 2), inner.width, 1),
            );
        }

        // A focused field's hint, in the blank row the field loop leaves
        // beneath it. A separate line rather than a longer label: LABEL_WIDTH
        // is what hit_test and cursor placement measure from.
        let hint = match self.active_field {
            // Path is FIELDS[0], so its row is inner.y + 1.
            Field::Path => Some((inner.y + 2, PATH_HINT)),
            // Revision is FIELDS[1], so its row is inner.y + 1 + 2.
            Field::Revision => Some((
                inner.y + 4,
                "sets the parent; a trivial head uses its parent",
            )),
            Field::Bookmark | Field::Msg => None,
        };
        if let Some((hint_y, hint)) = hint
            && hint_y < inner.y + inner.height.saturating_sub(1)
            && inner.width > LABEL_WIDTH + 8
        {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    hint,
                    Style::default().dim().italic(),
                ))),
                Rect::new(inner.x + LABEL_WIDTH, hint_y, inner.width - LABEL_WIDTH, 1),
            );
        }

        frame.render_widget(
            Paragraph::new(self.footer().line()),
            Rect::new(
                inner.x,
                inner.y + inner.height.saturating_sub(1),
                inner.width,
                1,
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialog_common::KeyRole;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn reset_dialog(dialog: &mut CreateDialog) {
        dialog.reset(
            "{{ default_workspace_path }}/{{ bookmark }}",
            "repo",
            "@",
            "/home/user",
            "/workspaces/repo",
        );
    }

    #[test]
    fn starts_focused_on_bookmark_and_typing_updates_bookmark() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);

        assert!(dialog.active_field == Field::Bookmark);

        dialog.insert_char('x');
        let values = dialog.values();

        assert_eq!(values.bookmark, "x");
        assert_eq!(values.path, "/workspaces/repo/x");
    }

    #[test]
    fn field_navigation_follows_visual_order_from_bookmark() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);

        dialog.next_field();
        assert!(dialog.active_field == Field::Msg);

        reset_dialog(&mut dialog);
        dialog.prev_field();
        assert!(dialog.active_field == Field::Revision);
    }

    #[test]
    fn hit_test_uses_visual_field_order() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);
        let area = Rect::new(0, 0, 80, 24);
        let (inner, _) = dialog.layout(area);
        let value_col = inner.x + LABEL_WIDTH;

        let expected = [Field::Path, Field::Revision, Field::Bookmark, Field::Msg];

        for (i, expected_field) in expected.iter().enumerate() {
            let row = inner.y + 1 + (i as u16 * 2);
            let (field_index, offset) = dialog
                .hit_test(area, value_col, row)
                .expect("row should hit a field");

            assert!(FIELDS[field_index] == *expected_field);
            assert_eq!(offset, 0);
        }
    }

    #[test]
    fn draw_renders_labels_in_visual_order() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| dialog.draw(frame, frame.area()))
            .unwrap();

        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();

        let positions = ["Path:", "Revision:", "Bookmark:", "Message:"]
            .map(|label| rendered.find(label).expect("label should be rendered"));

        assert!(positions.windows(2).all(|window| window[0] < window[1]));
    }

    /// Renders the dialog and returns the flattened buffer text.
    fn rendered_text(dialog: &CreateDialog, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| dialog.draw(frame, frame.area()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>()
    }

    #[test]
    fn revision_hint_states_the_parent_relationship_when_focused() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);
        dialog.active_field = Field::Revision;

        // The point of the hint is that `--revision` selects a *parent*; a hint
        // that renders but no longer says so would leave the defect in place.
        let rendered = rendered_text(&dialog, 80, 24);
        assert!(
            rendered.contains("parent"),
            "hint should mention the parent"
        );

        // At the narrowest supported width the hint is dropped rather than
        // truncated into something that says nothing.
        let narrow = rendered_text(&dialog, 22, 24);
        assert!(!narrow.contains("sets the parent"));
    }

    #[test]
    fn revision_hint_is_absent_on_other_fields() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);
        assert!(dialog.active_field == Field::Bookmark);

        assert!(!rendered_text(&dialog, 80, 24).contains("sets the parent"));
    }

    #[test]
    fn revision_hint_does_not_displace_the_value_column() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);
        let area = Rect::new(0, 0, 80, 24);
        let (inner, _) = dialog.layout(area);

        // hit_test measures from LABEL_WIDTH; the hint must not change that.
        dialog.active_field = Field::Revision;
        let value_col = inner.x + LABEL_WIDTH;
        let (field_index, offset) = dialog
            .hit_test(area, value_col, inner.y + 3)
            .expect("the Revision row should still hit its field");
        assert!(FIELDS[field_index] == Field::Revision);
        assert_eq!(offset, 0);

        // The hint row itself is not a field.
        assert!(dialog.hit_test(area, value_col, inner.y + 4).is_none());
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// Focus the Path field from the initial Bookmark focus.
    fn focus_path(dialog: &mut CreateDialog) {
        dialog.prev_field();
        dialog.prev_field();
        assert!(dialog.active_field == Field::Path);
    }

    /// A dialog whose Path is longer than an 80-column screen's value area.
    fn long_path_dialog() -> CreateDialog {
        let mut dialog = CreateDialog::new();
        let base = format!("/workspaces/{}", "d".repeat(60));
        dialog.reset(
            "{{ default_workspace_path }}/{{ bookmark }}",
            "repo",
            "@",
            "/home/user",
            &base,
        );
        for c in "feat".chars() {
            dialog.insert_char(c);
        }
        dialog
    }

    /// The value area of `field`'s row, exactly as drawn: every cell from the
    /// end of the label to the end of the dialog's inner area.
    fn value_text(dialog: &CreateDialog, width: u16, height: u16, field: Field) -> String {
        let area = Rect::new(0, 0, width, height);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| dialog.draw(frame, frame.area()))
            .unwrap();
        let (inner, _) = dialog.layout(area);
        let index = FIELDS.iter().position(|f| *f == field).unwrap() as u16;
        let row = inner.y + 1 + index * 2;
        let buffer = terminal.backend().buffer();
        (inner.x + LABEL_WIDTH..inner.x + inner.width)
            .map(|x| buffer[(x, row)].symbol())
            .collect()
    }

    /// Eighty characters, the alphabet's first ten letters repeated.
    fn long_message() -> String {
        "abcdefghij".repeat(8)
    }

    fn type_message(dialog: &mut CreateDialog, text: &str) {
        dialog.next_field();
        assert!(dialog.active_field == Field::Msg);
        for c in text.chars() {
            dialog.insert_char(c);
        }
    }

    #[test]
    fn path_ignores_typing_and_editing_keys() {
        let mut dialog = long_path_dialog();
        let before = dialog.values().path;
        focus_path(&mut dialog);
        for event in [
            key(KeyCode::Char('x')),
            key(KeyCode::Backspace),
            ctrl('u'),
            ctrl('w'),
            ctrl('k'),
        ] {
            dialog.handle_key(event);
            assert_eq!(dialog.values().path, before, "after {event:?}");
        }
    }

    #[test]
    fn path_shows_its_end_when_unfocused() {
        let dialog = long_path_dialog();
        let value = value_text(&dialog, 80, 24, Field::Path);
        assert!(value.starts_with('…'), "{value:?}");
        assert!(value.trim_end().ends_with("/feat"), "{value:?}");
        assert!(!value.contains("/workspaces"), "{value:?}");
    }

    #[test]
    fn path_scrolls_and_jumps() {
        let mut dialog = long_path_dialog();
        focus_path(&mut dialog);
        let tail = value_text(&dialog, 80, 24, Field::Path);
        assert!(tail.trim_end().ends_with("/feat"), "{tail:?}");

        for _ in 0..5 {
            dialog.handle_key(key(KeyCode::Left));
            value_text(&dialog, 80, 24, Field::Path);
        }
        let middle = value_text(&dialog, 80, 24, Field::Path);
        assert!(middle.starts_with('…'), "{middle:?}");
        assert!(middle.ends_with('…'), "{middle:?}");

        dialog.handle_key(ctrl('a'));
        let head = value_text(&dialog, 80, 24, Field::Path);
        assert!(head.starts_with("/workspaces/"), "{head:?}");
        assert!(head.ends_with('…'), "{head:?}");

        dialog.handle_key(ctrl('e'));
        let tail = value_text(&dialog, 80, 24, Field::Path);
        assert!(tail.starts_with('…'), "{tail:?}");
        assert!(tail.trim_end().ends_with("/feat"), "{tail:?}");
    }

    #[test]
    fn empty_bookmark_path_says_it_follows_the_bookmark() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);
        let value = value_text(&dialog, 80, 24, Field::Path);
        assert!(value.contains("follows the bookmark"), "{value:?}");
    }

    #[test]
    fn focused_path_shows_the_scroll_hint() {
        let mut dialog = long_path_dialog();
        assert!(!rendered_text(&dialog, 80, 24).contains("←/→ scroll"));
        focus_path(&mut dialog);
        assert!(rendered_text(&dialog, 80, 24).contains("←/→ scroll"));
    }

    #[test]
    fn a_long_message_keeps_the_cursor_visible() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);
        let message = long_message();
        type_message(&mut dialog, &message);
        // 50 value columns: the marker, the last 48 characters, the caret cell.
        let tail = value_text(&dialog, 80, 24, Field::Msg);
        assert_eq!(tail, format!("…{} ", &message[32..]));

        dialog.handle_key(ctrl('a'));
        let head = value_text(&dialog, 80, 24, Field::Msg);
        assert_eq!(head, format!("{}…", &message[..49]));
    }

    #[test]
    fn clicking_a_scrolled_field_places_the_cursor_under_the_pointer() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);
        let message = long_message();
        type_message(&mut dialog, &message);
        value_text(&dialog, 80, 24, Field::Msg);

        let area = Rect::new(0, 0, 80, 24);
        let (inner, _) = dialog.layout(area);
        let row = inner.y + 1 + 3 * 2;
        // The tail view starts at column 31, so value column 3 is byte 34.
        let (field, offset) = dialog
            .hit_test(area, inner.x + LABEL_WIDTH + 3, row)
            .expect("the Message row");
        dialog.click_at(field, offset);
        dialog.insert_char('X');
        assert_eq!(dialog.values().msg.find('X'), Some(34));
    }

    #[test]
    fn clicking_an_unfocused_long_field_keeps_the_text_under_the_pointer() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);
        let message = long_message();
        type_message(&mut dialog, &message);
        dialog.next_field();
        let unfocused = value_text(&dialog, 80, 24, Field::Msg);
        assert_eq!(unfocused, format!("{}…", &message[..49]));

        let area = Rect::new(0, 0, 80, 24);
        let (inner, _) = dialog.layout(area);
        let row = inner.y + 1 + 3 * 2;
        let (field, offset) = dialog
            .hit_test(area, inner.x + LABEL_WIDTH + 5, row)
            .expect("the Message row");
        dialog.click_at(field, offset);
        assert!(dialog.active_field == Field::Msg);
        assert_eq!(dialog.cursor_pos, 5);
        assert_eq!(value_text(&dialog, 80, 24, Field::Msg), unfocused);
    }

    #[test]
    fn resizing_narrower_keeps_the_cursor_visible() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);
        let message = long_message();
        type_message(&mut dialog, &message);
        value_text(&dialog, 80, 24, Field::Msg);
        // A 40-column screen leaves 22 value columns.
        let narrow = value_text(&dialog, 40, 24, Field::Msg);
        assert_eq!(narrow, format!("…{} ", &message[60..]));
    }

    #[test]
    fn typing_after_a_resize_scrolls_from_the_drawn_view() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);
        let mut message = long_message();
        type_message(&mut dialog, &message);
        value_text(&dialog, 80, 24, Field::Msg);
        value_text(&dialog, 40, 24, Field::Msg);
        dialog.insert_char('k');
        message.push('k');
        let moved = value_text(&dialog, 40, 24, Field::Msg);
        assert_eq!(moved, format!("…{} ", &message[61..]));
    }

    #[test]
    fn create_footer_dims_enter_until_a_bookmark_is_typed() {
        let mut dialog = CreateDialog::new();
        reset_dialog(&mut dialog);
        let footer = dialog.footer();
        assert_eq!(footer.text(), "  Enter  create   Tab  switch   Esc  cancel");
        assert_eq!(footer.main().role, KeyRole::Proceed);
        assert!(!footer.main().available);
        dialog.insert_char('x');
        assert!(dialog.footer().main().available);
    }
}
