use super::dialog_common::{Footer, FooterKey};
use crate::jujutsu::Workspace;
use crossterm::event::KeyCode;
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState};

const CHANGE_ID_ROW: usize = 1;

pub(crate) struct CopyDialog {
    items: Vec<(String, String)>, // (label, value)
    state: ListState,
    /// The workspace's head and revisions as they were when the dialog
    /// opened. The change-ID row cycles through these with its own cursor
    /// rather than through the live list, which a background rebuild can
    /// change underneath an open dialog.
    head: String,
    revisions: Vec<String>,
    /// Index into `revisions`; `None` is the workspace head.
    cursor: Option<usize>,
}

impl CopyDialog {
    /// Open on `cursor`, the list's revision cursor at the time; one that no
    /// longer names a revision opens on the head.
    pub(crate) fn new(ws: &Workspace, cursor: Option<usize>) -> Self {
        let cursor = cursor.filter(|&i| i < ws.revisions.len());
        let change_id = cursor.map_or_else(
            || ws.change_id.clone(),
            |i| ws.revisions[i].change_id.clone(),
        );
        let mut items = vec![
            ("Workspace".to_string(), ws.name.clone()),
            ("Change ID".to_string(), change_id),
            ("Path".to_string(), {
                let p = ws.path.display().to_string();
                if p.is_empty() {
                    "(unavailable)".to_string()
                } else {
                    p
                }
            }),
        ];

        let mut first_bookmark = true;
        for (bm, bm_id) in &ws.bookmarks_at_head {
            let ann = super::bookmark_annotation(bm_id, true, &ws.change_id, &ws.revisions);
            let label = if first_bookmark {
                first_bookmark = false;
                "Bookmark".to_string()
            } else {
                String::new()
            };
            items.push((format!("{label:<10}{ann}"), bm.clone()));
        }
        for (bm, bm_id) in &ws.bookmarks_behind {
            let ann = super::bookmark_annotation(bm_id, false, &ws.change_id, &ws.revisions);
            let label = if first_bookmark {
                first_bookmark = false;
                "Bookmark".to_string()
            } else {
                String::new()
            };
            items.push((format!("{label:<10}{ann}"), bm.clone()));
        }

        let mut state = ListState::default();
        state.select(Some(CHANGE_ID_ROW));
        Self {
            items,
            state,
            head: ws.change_id.clone(),
            revisions: ws.revisions.iter().map(|r| r.change_id.clone()).collect(),
            cursor,
        }
    }

    pub(crate) fn selected_value(&self) -> Option<&str> {
        self.state
            .selected()
            .and_then(|i| self.items.get(i))
            .map(|(_, v)| v.as_str())
    }

    /// `Enter` copies the selected row; it is dim with nothing selected.
    pub(crate) fn footer(&self) -> Footer<'static> {
        Footer::new(vec![
            FooterKey::proceed("Enter", "copy").available(self.selected_value().is_some()),
            FooterKey::secondary("Esc", "cancel"),
        ])
    }

    pub(crate) fn selected_is_change_id(&self) -> bool {
        self.state.selected() == Some(CHANGE_ID_ROW)
    }

    /// Move the change-ID row one revision back from the head (`older`) or
    /// toward it. Returns the change ID now shown when the key moved it, with
    /// the list's rules: moving older from the oldest revision stays put but
    /// counts as a move, and moving newer from the head does nothing.
    pub(crate) fn cycle_revision(&mut self, older: bool) -> Option<&str> {
        let next = if older {
            let max = self.revisions.len().checked_sub(1)?;
            Some(self.cursor.map_or(0, |i| (i + 1).min(max)))
        } else {
            match self.cursor? {
                0 => None,
                i => Some(i - 1),
            }
        };
        self.cursor = next;
        let change_id = next.map_or_else(|| self.head.clone(), |i| self.revisions[i].clone());
        let (_, value) = self.items.get_mut(CHANGE_ID_ROW)?;
        *value = change_id;
        Some(value.as_str())
    }

    pub(crate) fn handle_key(&mut self, key: KeyCode) {
        let len = self.items.len();
        if len == 0 {
            return;
        }
        let current = self.state.selected().unwrap_or(0);
        match key {
            KeyCode::Up | KeyCode::Char('k') => {
                let next = if current == 0 { len - 1 } else { current - 1 };
                self.state.select(Some(next));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let next = if current >= len - 1 { 0 } else { current + 1 };
                self.state.select(Some(next));
            }
            _ => {}
        }
    }

    pub(crate) fn draw(&self, frame: &mut Frame, area: Rect) {
        frame.render_widget(Clear, area);
        let block = Block::bordered()
            .title(" Copy ")
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);

        let list_items: Vec<ListItem> = self
            .items
            .iter()
            .map(|(label, value)| {
                let line = Line::from(vec![
                    Span::styled(format!("{label:<20}"), Style::default().bold()),
                    Span::styled(value, Style::default().dim()),
                ]);
                ListItem::new(line)
            })
            .collect();

        let list = List::new(list_items).highlight_style(Style::default().bg(Color::DarkGray));
        frame.render_stateful_widget(list, chunks[0], &mut self.state.clone());

        frame.render_widget(self.footer().line(), chunks[1]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jujutsu::RevisionInfo;
    use crate::tui::dialog_common::KeyRole;
    use std::path::PathBuf;

    fn workspace() -> Workspace {
        Workspace {
            name: "feature".to_string(),
            change_id: "head-change".to_string(),
            description: "workspace head".to_string(),
            bookmarks_at_head: vec![],
            bookmarks_behind: vec![],
            is_current: true,
            path: PathBuf::from("/repo/feature"),
            root_diagnostic: None,
            revisions: vec![
                RevisionInfo {
                    change_id: "rev-0".to_string(),
                    description: "head".to_string(),
                },
                RevisionInfo {
                    change_id: "rev-1".to_string(),
                    description: "parent".to_string(),
                },
            ],
            last_modified: None,
        }
    }

    #[test]
    fn defaults_to_change_id_row() {
        let dialog = CopyDialog::new(&workspace(), Some(1));

        assert!(dialog.selected_is_change_id());
        assert_eq!(dialog.selected_value(), Some("rev-1"));
    }

    #[test]
    fn cycling_moves_the_change_id_row_through_the_captured_revisions() {
        let mut dialog = CopyDialog::new(&workspace(), None);

        assert_eq!(dialog.cycle_revision(true), Some("rev-0"));
        assert_eq!(dialog.cycle_revision(true), Some("rev-1"));
        assert_eq!(
            dialog.cycle_revision(true),
            Some("rev-1"),
            "the oldest stays"
        );
        assert_eq!(dialog.cycle_revision(false), Some("rev-0"));
        assert_eq!(dialog.cycle_revision(false), Some("head-change"));
        assert_eq!(dialog.cycle_revision(false), None, "the head is the newest");
        assert!(dialog.selected_is_change_id());
        assert_eq!(dialog.selected_value(), Some("head-change"));
    }

    #[test]
    fn a_cursor_past_the_revisions_opens_on_the_head() {
        let dialog = CopyDialog::new(&workspace(), Some(7));
        assert_eq!(dialog.selected_value(), Some("head-change"));
    }

    #[test]
    fn row_navigation_wraps() {
        let mut dialog = CopyDialog::new(&workspace(), Some(0));

        dialog.handle_key(KeyCode::Up);
        assert_eq!(dialog.selected_value(), Some("feature"));

        dialog.handle_key(KeyCode::Up);
        assert_eq!(dialog.selected_value(), Some("/repo/feature"));

        dialog.handle_key(KeyCode::Down);
        assert_eq!(dialog.selected_value(), Some("feature"));
    }

    #[test]
    fn copy_footer_dims_without_a_selection() {
        let mut dialog = CopyDialog::new(&workspace(), Some(1));
        let footer = dialog.footer();
        assert_eq!(footer.text(), "  Enter  copy   Esc  cancel");
        assert_eq!(footer.main().role, KeyRole::Proceed);
        assert!(footer.main().available);
        dialog.state.select(None);
        assert!(!dialog.footer().main().available);
    }
}
