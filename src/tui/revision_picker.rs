use super::dialog_common::{Footer, FooterKey};
use crate::jujutsu::RevisionInfo;
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

pub(crate) struct RevisionPicker {
    workspace_name: String,
    revisions: Vec<RevisionInfo>,
    selected: usize,
    /// Where the visible window starts. Adjusted while drawing, the only time
    /// the window's height is known, so it is a render-time cache that
    /// `draw` updates through `&self`.
    scroll_offset: std::cell::Cell<usize>,
}

impl RevisionPicker {
    pub(crate) fn new(workspace_name: String, revisions: Vec<RevisionInfo>) -> Self {
        Self {
            workspace_name,
            revisions,
            selected: 0,
            scroll_offset: std::cell::Cell::new(0),
        }
    }

    pub(crate) fn up(&mut self) {
        if !self.revisions.is_empty() {
            self.selected = if self.selected == 0 {
                self.revisions.len() - 1
            } else {
                self.selected - 1
            };
        }
    }

    pub(crate) fn down(&mut self) {
        if !self.revisions.is_empty() {
            self.selected = if self.selected >= self.revisions.len() - 1 {
                0
            } else {
                self.selected + 1
            };
        }
    }

    /// `Enter` splits the selected revision; it is dim with none selected.
    pub(crate) fn footer(&self) -> Footer<'static> {
        Footer::new(vec![
            FooterKey::proceed("Enter", "split").available(self.selected_revision().is_some()),
            FooterKey::secondary("Esc", "cancel"),
        ])
    }

    pub(crate) fn selected_revision(&self) -> Option<&RevisionInfo> {
        self.revisions.get(self.selected)
    }

    pub(crate) fn draw(&self, frame: &mut Frame, area: Rect) {
        let rev_lines = self.revisions.len().min(12);
        let height = (rev_lines as u16 + 6).min(area.height.saturating_sub(2));
        let width = 60.min(area.width.saturating_sub(4));
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);

        let title = format!(" Split: {} ", self.workspace_name);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().dim())
            .title(title);
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        if inner.height < 3 || inner.width < 20 {
            return;
        }

        let max_revs = (inner.height as usize).saturating_sub(3);

        // Adjust scroll to keep selection visible
        if self.selected < self.scroll_offset.get() {
            self.scroll_offset.set(self.selected);
        } else if self.selected >= self.scroll_offset.get() + max_revs {
            self.scroll_offset.set(self.selected + 1 - max_revs);
        }

        let visible = self
            .revisions
            .iter()
            .enumerate()
            .skip(self.scroll_offset.get())
            .take(max_revs);
        let mut y_offset = 0u16;

        for (i, rev) in visible {
            let is_selected = i == self.selected;
            let is_head = i == 0;
            let pointer = if is_selected { ">" } else { " " };
            let marker = if is_head { "@" } else { " " };

            let pointer_style = if is_selected {
                Style::default().fg(Color::Cyan).bold()
            } else {
                Style::default()
            };
            let id_style = if is_selected {
                Style::default().fg(Color::Yellow).bold()
            } else {
                Style::default().fg(Color::Yellow)
            };
            let desc_style = if is_selected {
                Style::default()
            } else {
                Style::default().dim()
            };

            let line = Line::from(vec![
                Span::styled(format!(" {pointer}"), pointer_style),
                Span::styled(marker.to_string(), Style::default().fg(Color::Green)),
                Span::styled(format!(" {} ", rev.change_id), id_style),
                Span::styled(
                    crate::text_utils::description_first_line(&rev.description),
                    desc_style,
                ),
            ]);
            frame.render_widget(
                Paragraph::new(line),
                Rect::new(inner.x, inner.y + y_offset, inner.width, 1),
            );
            y_offset += 1;
        }

        let hidden_below = self
            .revisions
            .len()
            .saturating_sub(self.scroll_offset.get() + max_revs);
        if hidden_below > 0 {
            let more = format!("  ... and {hidden_below} more below");
            frame.render_widget(
                Paragraph::new(Span::styled(more, Style::default().dim())),
                Rect::new(inner.x, inner.y + y_offset, inner.width, 1),
            );
            y_offset += 1;
        }

        // Help line
        if y_offset + 1 < inner.height {
            y_offset = inner.height - 1;
        }
        frame.render_widget(
            Paragraph::new(self.footer().line()),
            Rect::new(inner.x, inner.y + y_offset, inner.width, 1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn rendered_rows(picker: &RevisionPicker) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|frame| picker.draw(frame, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    /// The workspace list's rendering: the first line, with control characters
    /// made visible rather than silently dropped by the terminal backend.
    #[test]
    fn a_description_renders_its_first_line_escaped() {
        let picker = RevisionPicker::new(
            "ws".into(),
            vec![RevisionInfo {
                change_id: "abc".into(),
                description: "first\u{1e}sep\u{1b}[31m\nsecond line".into(),
            }],
        );
        let rows = rendered_rows(&picker);
        let row = rows
            .iter()
            .find(|row| row.contains(" abc "))
            .expect("the revision row is drawn");
        assert!(row.contains(r"first\u{1e}sep\u{1b}[31m"), "{row}");
        assert!(
            !rows.iter().any(|row| row.contains("second line")),
            "{rows:#?}"
        );
    }

    #[test]
    fn split_footer_dims_without_a_selection() {
        let empty = RevisionPicker::new("default".to_string(), Vec::new());
        let footer = empty.footer();
        assert_eq!(footer.text(), "  Enter  split   Esc  cancel");
        assert!(!footer.main().available);
        let one = RevisionPicker::new(
            "default".to_string(),
            vec![RevisionInfo {
                change_id: "rev-0".to_string(),
                description: "head".to_string(),
            }],
        );
        assert!(one.footer().main().available);
    }
}
