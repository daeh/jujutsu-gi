use std::collections::HashSet;

use ansi_to_tui::IntoText;
use ratatui::prelude::*;
use ratatui::widgets::{
    Block, BorderType, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};

pub(crate) struct GraphPane {
    original_text: Text<'static>,
    text: Text<'static>,
    scroll: u16,
    line_count: u16,
    /// Per-line `change_id` map, including each node's following connectors.
    line_heads: Vec<Option<String>>,
    /// Custom border title override (e.g. " Log @ <`op_id`> ").
    title_override: Option<String>,
}

impl GraphPane {
    pub(crate) fn new(ansi_output: &str, line_heads: Vec<Option<String>>) -> Self {
        let text = ansi_output
            .into_text()
            .unwrap_or_else(|_| Text::from("failed to parse graph"));
        let line_count = text.lines.len() as u16;
        Self {
            original_text: text.clone(),
            text,
            scroll: 0,
            line_count,
            line_heads,
            title_override: None,
        }
    }

    /// Scroll the graph to center the first line matching the given `change_id`.
    pub(crate) fn scroll_to_change_id(&mut self, change_id: &str, visible_height: u16) {
        if let Some(line) = self
            .line_heads
            .iter()
            .position(|h| h.as_deref().is_some_and(|id| change_id == id))
        {
            let line = line as u16;
            let half = visible_height / 2;
            let max = self.line_count.saturating_sub(visible_height);
            self.scroll = line.saturating_sub(half).min(max);
        }
    }

    /// Apply dim styling based on `change_id` membership.
    ///
    /// When `dim_matched` is false, dims lines whose `change_id` is not in `ids`.
    /// When `dim_matched` is true, dims lines whose `change_id` is in `ids`.
    /// Lines before the first node, or a render with corrupt markers, stay undimmed.
    pub(crate) fn highlight(&mut self, ids: &HashSet<&str>, dim_matched: bool) {
        let mut text = self.original_text.clone();
        for (i, line) in text.lines.iter_mut().enumerate() {
            let dim = self
                .line_heads
                .get(i)
                .and_then(|h| h.as_deref())
                .is_some_and(|id| ids.contains(id) == dim_matched);
            if dim {
                for span in &mut line.spans {
                    span.style = span.style.add_modifier(Modifier::DIM);
                }
            }
        }
        self.text = text;
    }

    /// Return the `change_id` at the given visual row (0-based, relative to inner content area),
    /// accounting for the current scroll offset. Connectors select the node above.
    pub(crate) fn change_id_at_row(&self, visual_row: u16) -> Option<&str> {
        let line = self.scroll as usize + visual_row as usize;
        self.line_heads.get(line)?.as_deref()
    }

    pub(crate) fn scroll_up(&mut self) {
        self.scroll = self.scroll.saturating_sub(1);
    }

    pub(crate) fn scroll_down(&mut self, visible_height: u16) {
        let max = self.line_count.saturating_sub(visible_height);
        if self.scroll < max {
            self.scroll += 1;
        }
    }

    pub(crate) fn scroll_up_half(&mut self, visible_height: u16) {
        self.scroll = self.scroll.saturating_sub(visible_height / 2);
    }

    pub(crate) fn scroll_down_half(&mut self, visible_height: u16) {
        let max = self.line_count.saturating_sub(visible_height);
        self.scroll = (self.scroll + visible_height / 2).min(max);
    }

    pub(crate) fn set_title(&mut self, title: Option<String>) {
        self.title_override = title;
    }

    pub(crate) fn draw(&self, frame: &mut Frame, area: Rect, focused: bool) {
        let border_style = if focused {
            Style::default().fg(Color::White).bold()
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let title = self.title_override.as_deref().unwrap_or(" Log ");
        let block = Block::bordered()
            .title(title)
            .border_type(BorderType::Rounded)
            .border_style(border_style);
        let inner = block.inner(area);

        let paragraph = Paragraph::new(self.text.clone())
            .block(block)
            .scroll((self.scroll, 0));
        frame.render_widget(paragraph, area);

        // Scrollbar
        if self.line_count > inner.height {
            let mut scrollbar_state = ScrollbarState::default()
                .content_length(self.line_count as usize)
                .position(self.scroll as usize);
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight);
            frame.render_stateful_widget(scrollbar, area, &mut scrollbar_state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{jujutsu, workspace_link::RepoContext};

    fn graph_fixture(template: Option<&str>, config: &str) -> (String, Vec<Option<String>>) {
        let result = graph_fixture_with_forgery(template, config, None);
        assert!(
            !result.0.contains(r#"{"ji_"#),
            "transport marker reached the pane"
        );
        result
    }

    fn graph_fixture_with_forgery(
        template: Option<&str>,
        config: &str,
        forgery: Option<&str>,
    ) -> (String, Vec<Option<String>>) {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["describe", "--message", "base"]);
        env.jj(&root, &["new", "--message", "head"]);
        let ids = ["@", "@-"].map(|rev| {
            env.jj(
                &root,
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    rev,
                    "--template",
                    "change_id",
                ],
            )
        });
        for (index, rev) in ["@", "@-"].into_iter().enumerate() {
            let id = &ids[index];
            let forged = forgery.unwrap_or("").replace("OTHER", &ids[1 - index]);
            env.jj(
                &root,
                &[
                    "describe",
                    rev,
                    "--message",
                    &format!("NODE {id}\n{forged}\nCONT {id}\nCONT {id}"),
                ],
            );
        }
        env.add_config("revsets.log = '@ | @-'\ntemplates.log_node = '\"{\"'\n");
        env.add_config(config);
        let mut vars = env.env_map().clone();
        vars.insert("COLUMNS".into(), "20".into());
        let ctx = RepoContext::discover_from_with_env(
            &root,
            jujutsu::JjEnv::exact(vars, env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        jujutsu::log_graph_with_heads(&ctx, template).unwrap()
    }

    fn assert_graph_mapping(graph: &str, heads: Vec<Option<String>>) {
        let pane = GraphPane::new(graph, heads);
        assert_eq!(pane.original_text.lines.len(), pane.line_heads.len());
        let mut expected = None;
        let mut nodes = 0;
        for (row, line) in pane.original_text.lines.iter().enumerate() {
            let text = line.to_string();
            if let Some((_, rest)) = text.split_once("NODE ") {
                expected = Some(rest[..32].to_string());
                nodes += 1;
            }
            if let Some((_, rest)) = text.split_once("CONT ") {
                assert_eq!(expected.as_deref(), Some(&rest[..32]));
            }
            // Connector lines select the node immediately above them too.
            assert_eq!(
                pane.change_id_at_row(row as u16),
                expected.as_deref(),
                "row {row}: {text}"
            );
        }
        assert_eq!(nodes, 2);
    }

    #[test]
    fn graph_mapping_with_a_brace_node() {
        let (graph, heads) = graph_fixture(Some(r#""NODE " ++ change_id ++ "\n""#), "");
        assert_graph_mapping(&graph, heads);
    }

    #[test]
    fn graph_mapping_with_conditional_newlines() {
        let (graph, heads) = graph_fixture(
            Some(
                r#""NODE " ++ change_id ++ if(!current_working_copy, "\n" ++ "CONT " ++ change_id ++ "\n" ++ "CONT " ++ change_id) ++ "\n""#,
            ),
            "",
        );
        assert_graph_mapping(&graph, heads);
    }

    #[test]
    fn graph_mapping_with_multiline_descriptions() {
        let (graph, heads) = graph_fixture(Some("description"), "");
        assert_graph_mapping(&graph, heads);
    }

    #[test]
    fn graph_mapping_with_configured_default_template() {
        let (graph, heads) = graph_fixture(None, "templates.log = 'description'\n");
        assert_graph_mapping(&graph, heads);
    }

    #[test]
    fn graph_mapping_overrides_word_wrap_at_narrow_width() {
        let (graph, heads) = graph_fixture(
            Some(r#""NODE " ++ change_id ++ " long line that must stay on one row\n""#),
            "ui.log-word-wrap = true\n",
        );
        assert_graph_mapping(&graph, heads);
    }

    #[test]
    fn graph_description_cannot_forge_a_marker_with_a_real_change_id() {
        let (graph, heads) = graph_fixture_with_forgery(
            Some("description"),
            "",
            Some(r#"{"ji_change_id":"OTHER"}"#),
        );
        assert_graph_mapping(&graph, heads);
        // Each description names the other real revision. Both forged objects
        // remain visible, and neither changes the row's revision identity.
        let pane = GraphPane::new(&graph, Vec::new());
        let ids: Vec<String> = pane
            .original_text
            .lines
            .iter()
            .filter_map(|line| {
                let text = line.to_string();
                text.split_once("NODE ").map(|(_, id)| id[..32].to_string())
            })
            .collect();
        for id in ids {
            assert!(graph.contains(&format!(r#"{{"ji_change_id":"{id}"}}"#)));
        }
        assert_eq!(graph.matches(r#"{"ji_"#).count(), 2);
    }

    #[test]
    fn graph_description_with_a_malformed_forged_marker_keeps_its_mapping() {
        let forged = "{\"ji_change_id\":\"broken\"}\n{\"ji_0000000000000000\":";
        let (graph, heads) = graph_fixture_with_forgery(Some("description"), "", Some(forged));
        assert_graph_mapping(&graph, heads);
        for line in forged.lines() {
            assert_eq!(
                graph.matches(line).count(),
                2,
                "forged text must stay visible"
            );
        }
        assert_eq!(graph.matches(r#"{"ji_"#).count(), 4);
    }

    #[test]
    fn graph_template_with_a_malformed_lookalike_keeps_its_mapping() {
        let (graph, heads) = graph_fixture_with_forgery(
            Some(r#""NODE " ++ change_id ++ "\n{\"ji_change_id\":\"broken\"}still displayed\n""#),
            "",
            None,
        );
        assert!(graph.contains("still displayed"));
        assert_eq!(graph.lines().count(), heads.len());
        assert_graph_mapping(&graph, heads);
    }
}
