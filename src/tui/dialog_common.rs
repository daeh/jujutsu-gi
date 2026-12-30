use super::dialog_info::DiagramInfo;
use crate::text_utils;
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Paragraph};

// Re-export from commands::types for existing TUI consumers.
pub(crate) use crate::commands::types::{SyncMode, SyncModeInfo, TargetWorkspace};

/// Height of the help box (top border + content + bottom border).
pub(crate) const HELP_BOX_HEIGHT: u16 = 3;
/// Maximum number of command lines shown in the preview.
const MAX_VISIBLE_CMDS: u16 = 6;

/// Preserve the typed stale refusal's diagnosis, repair and outer advisories
/// as separate rows. The original snapshot failure remains behind the refusal.
/// Other errors retain their existing formatting.
pub(crate) fn command_error_lines(error: &anyhow::Error) -> Vec<String> {
    let Some(refusal) = error.downcast_ref::<crate::commands::StaleInvolvedWorkspace>() else {
        return vec![format!("{error:#}")];
    };
    let mut lines = Vec::from(refusal.tui_lines());
    for context in error
        .chain()
        .take_while(|cause| !cause.is::<crate::commands::StaleInvolvedWorkspace>())
    {
        lines.extend(context.to_string().lines().map(str::to_owned));
    }
    lines
}

/// Truncate a change ID to 4 chars for display.
/// Assumes ASCII-only IDs (jj uses lowercase alpha change IDs).
///
/// For the *body* of a dialog only. A command preview must never truncate
/// blindly; see [`prefix_or_full`].
pub(crate) fn short(id: &str) -> &str {
    &id[..id.len().min(4)]
}

/// A change id as a command preview may show it: the shortest prefix jj proved
/// unique, or the full id when no such prefix is known.
///
/// Never a fixed-length truncation: when the shortest-id lookup fails, a short
/// prefix may be ambiguous, and the preview would no longer identify the
/// revision execution will use.
pub(crate) fn prefix_or_full<'a>(
    shortest: &'a std::collections::HashMap<String, String>,
    id: &'a str,
) -> &'a str {
    shortest.get(id).map_or(id, String::as_str)
}

/// Render a bookmark plan's ordered attempts as command-preview lines.
///
/// One renderer for both dialogs, reading the same plan execution consumes, so
/// a preview line and a placement cannot describe different revisions. The
/// merge destination shows as `<merge>` because its id does not exist yet,
/// the same convention the surrounding `jj new <merge>` lines already use.
pub(crate) fn bookmark_plan_commands(
    plan: &crate::commands::BookmarkPlan,
    shortest: &std::collections::HashMap<String, String>,
) -> Vec<Line<'static>> {
    use crate::commands::{BookmarkAction, BookmarkDestination};

    plan.mutations
        .iter()
        .map(|m| {
            let target = match &m.action {
                BookmarkAction::Delete => None,
                BookmarkAction::Set(BookmarkDestination::Existing(id)) => {
                    Some(prefix_or_full(shortest, id.as_str()))
                }
                BookmarkAction::Set(BookmarkDestination::NewMerge) => Some("<merge>"),
            };
            bookmark_command(&m.name, target)
        })
        .collect()
}

/// Shared with the manual bookmark actions on close.
pub(crate) fn bookmark_command(name: &str, target: Option<&str>) -> Line<'static> {
    use super::cmd_spans::{lit, rev};
    use crate::jujutsu::{
        bookmark_symbol, exact_bookmark_pattern, plain_bookmark, portable_shell_name,
        shell_quote_word,
    };

    if !portable_shell_name(name) {
        let action = if target.is_some() { "set" } else { "delete" };
        return Line::from(format!(
            "{action} bookmark {}",
            crate::approvals::render_line(name)
        ));
    }
    let word = if target.is_some() {
        shell_quote_word(&bookmark_symbol(name))
    } else if plain_bookmark(name) {
        shell_quote_word(name)
    } else {
        shell_quote_word(&exact_bookmark_pattern(name))
    };
    match target {
        None => Line::from(vec![lit(&format!("jj bookmark delete -- {word}"))]),
        Some(id) => Line::from(vec![
            lit("jj bookmark set --revision "),
            rev(id),
            lit(&format!(" -- {word}")),
        ]),
    }
}

/// Layout state for dialog rendering.
///
/// Tracks position within a dialog's inner area. All y-coordinates are
/// relative to `inner.y`: `y_offset` is the number of rows consumed
/// from the top, and `max_y` is the row budget (typically `inner.height`
/// minus space reserved for the bottom section).
pub(crate) struct DialogLayout {
    pub(crate) inner: Rect,
    y_offset: u16,
    max_y: u16,
}

impl DialogLayout {
    pub(crate) fn new(inner: Rect, max_y: u16) -> Self {
        Self {
            inner,
            y_offset: 0,
            max_y,
        }
    }

    /// Current `y_offset` (rows consumed from top).
    pub(crate) fn y_offset(&self) -> u16 {
        self.y_offset
    }

    /// Skip n blank rows.
    pub(crate) fn skip(&mut self, n: u16) {
        self.y_offset = (self.y_offset + n).min(self.max_y);
    }

    /// Skip one row only if there's room.
    pub(crate) fn gap(&mut self) {
        if self.y_offset < self.max_y {
            self.y_offset += 1;
        }
    }

    /// Render a single line of spans, advancing `y_offset`.
    pub(crate) fn draw_line(&mut self, frame: &mut Frame, spans: &[Span]) {
        if self.y_offset >= self.max_y {
            return;
        }
        let line = Line::from(spans.to_vec());
        frame.render_widget(
            Paragraph::new(line),
            Rect::new(
                self.inner.x,
                self.inner.y + self.y_offset,
                self.inner.width,
                1,
            ),
        );
        self.y_offset += 1;
    }

    /// Render the target workspace row: arrows, name, change ID.
    pub(crate) fn draw_target_row(
        &mut self,
        frame: &mut Frame,
        target: &TargetWorkspace,
        multi_target: bool,
        max_name_width: Option<usize>,
    ) {
        let arrows = if multi_target {
            "\u{2190}\u{2192}"
        } else {
            "  "
        };
        let name_display = match max_name_width {
            Some(w) => text_utils::truncate_end(&target.name, w),
            None => target.name.clone(),
        };
        self.draw_line(
            frame,
            &[
                Span::styled(format!(" {arrows}"), Style::default().dim()),
                Span::styled("  target: ", Style::default().dim()),
                Span::styled(name_display, Style::default()),
                Span::styled(
                    format!(" ({})", short(&target.change_id)),
                    Style::default().fg(Color::Yellow),
                ),
            ],
        );
    }

    /// Render a toggle line: key + description.
    pub(crate) fn draw_toggle(&mut self, frame: &mut Frame, key: &str, desc: &str, style: Style) {
        if self.y_offset >= self.max_y {
            return;
        }
        let line = Line::from(vec![
            Span::styled(format!("  {key}"), Style::default().bold()),
            Span::styled(format!("  {desc}"), style),
        ]);
        frame.render_widget(
            Paragraph::new(line),
            Rect::new(
                self.inner.x,
                self.inner.y + self.y_offset,
                self.inner.width,
                1,
            ),
        );
        self.y_offset += 1;
    }

    /// Render `footer` in a help bar bordered above and below.
    pub(crate) fn draw_help_box(&mut self, frame: &mut Frame, footer: &Footer<'_>) {
        if self.y_offset + 2 >= self.max_y {
            return;
        }
        let help_area = Rect::new(
            self.inner.x,
            self.inner.y + self.y_offset,
            self.inner.width,
            HELP_BOX_HEIGHT.min(self.max_y - self.y_offset),
        );
        let help_block = Block::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_style(Style::default().dim());
        frame.render_widget(Paragraph::new(footer.line()).block(help_block), help_area);
        self.y_offset += HELP_BOX_HEIGHT;
    }
}

/// What pressing a footer key does, which decides its default color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyRole {
    /// The dialog's main action: green.
    Proceed,
    /// A main action that is itself destructive, where nothing else in the
    /// dialog already marks it red: red.
    Destroy,
    /// Cancel, back, toggles and other commands: bold, default color.
    Secondary,
}

/// One key of a dialog footer: the key text (`"y/Enter"`), its label, what it
/// does, and whether it can act now. An unavailable key draws dim and, when
/// pressed, posts the notice that says why.
///
/// The two style fields override the defaults outright, availability
/// included; set them with struct-update syntax:
/// `FooterKey { key_style: Some(style), ..FooterKey::secondary("d", "diff") }`.
#[derive(Clone, Debug)]
pub(crate) struct FooterKey<'a> {
    pub(crate) keys: &'a str,
    pub(crate) label: &'a str,
    pub(crate) role: KeyRole,
    pub(crate) available: bool,
    pub(crate) key_style: Option<Style>,
    pub(crate) label_style: Option<Style>,
}

impl<'a> FooterKey<'a> {
    fn with_role(keys: &'a str, label: &'a str, role: KeyRole) -> Self {
        Self {
            keys,
            label,
            role,
            available: true,
            key_style: None,
            label_style: None,
        }
    }

    pub(crate) fn proceed(keys: &'a str, label: &'a str) -> Self {
        Self::with_role(keys, label, KeyRole::Proceed)
    }

    pub(crate) fn destroy(keys: &'a str, label: &'a str) -> Self {
        Self::with_role(keys, label, KeyRole::Destroy)
    }

    pub(crate) fn secondary(keys: &'a str, label: &'a str) -> Self {
        Self::with_role(keys, label, KeyRole::Secondary)
    }

    pub(crate) fn available(self, available: bool) -> Self {
        Self { available, ..self }
    }

    fn drawn_key_style(&self) -> Style {
        self.key_style
            .unwrap_or_else(|| match (self.available, self.role) {
                (false, _) => Style::default().dim(),
                (true, KeyRole::Proceed) => Style::default().fg(Color::Green).bold(),
                (true, KeyRole::Destroy) => Style::default().fg(Color::Red).bold(),
                (true, KeyRole::Secondary) => Style::default().bold(),
            })
    }

    fn drawn_label_style(&self) -> Style {
        self.label_style.unwrap_or_else(|| Style::default().dim())
    }
}

/// The gaps a footer leaves, in columns: before its first key, between a key
/// and its label, and between bindings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FooterSpacing {
    pub(crate) indent: usize,
    pub(crate) key_gap: usize,
    pub(crate) binding_gap: usize,
}

impl Default for FooterSpacing {
    fn default() -> Self {
        Self {
            indent: 2,
            key_gap: 2,
            binding_gap: 3,
        }
    }
}

/// A dialog footer: its keys, main action first and cancel or back last, and
/// the gaps between them. Every dialog draws its footer through this, so the
/// styles and spacing are the same everywhere; a dialog overrides a default by
/// setting the field.
pub(crate) struct Footer<'a> {
    pub(crate) keys: Vec<FooterKey<'a>>,
    pub(crate) spacing: FooterSpacing,
}

impl<'a> Footer<'a> {
    /// A footer with the default spacing. Exactly one key is the main action
    /// (`Proceed` or `Destroy`).
    pub(crate) fn new(keys: Vec<FooterKey<'a>>) -> Self {
        debug_assert_eq!(
            keys.iter()
                .filter(|key| key.role != KeyRole::Secondary)
                .count(),
            1,
            "a footer has exactly one main key: {keys:?}"
        );
        Self {
            keys,
            spacing: FooterSpacing::default(),
        }
    }

    pub(crate) fn line(&self) -> Line<'a> {
        let mut spans = Vec::with_capacity(self.keys.len() * 4);
        for (i, key) in self.keys.iter().enumerate() {
            let gap = if i == 0 {
                self.spacing.indent
            } else {
                self.spacing.binding_gap
            };
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(key.keys, key.drawn_key_style()));
            spans.push(Span::raw(" ".repeat(self.spacing.key_gap)));
            spans.push(Span::styled(key.label, key.drawn_label_style()));
        }
        Line::from(spans)
    }

    /// The main action's key.
    #[cfg(test)]
    pub(crate) fn main(&self) -> &FooterKey<'a> {
        self.keys
            .iter()
            .find(|key| key.role != KeyRole::Secondary)
            .expect("a footer has a main key")
    }

    /// The footer as plain text.
    #[cfg(test)]
    pub(crate) fn text(&self) -> String {
        self.line()
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }
}

/// Height needed for the bottom section: help box + commands + info diagram.
pub(crate) fn bottom_section_height(
    cmd_count: u16,
    info: Option<&DiagramInfo>,
    area_width: u16,
) -> u16 {
    let info_h = info.map_or(0u16, |i| i.height(area_width));
    HELP_BOX_HEIGHT + cmd_count.min(MAX_VISIBLE_CMDS) + info_h
}

/// Render command preview lines (with `$ ` prefix) and optional diagram below.
///
/// `y_start` is relative to `inner.y`. This renders into the bottom section
/// (below the `DialogLayout`'s `max_y` boundary) using the full `inner` height.
pub(crate) fn draw_command_preview(
    frame: &mut Frame,
    inner: Rect,
    y_start: u16,
    cmds: &[Line<'_>],
    info: Option<&DiagramInfo>,
) {
    let max_y = inner.y + inner.height;
    let cmd_y_start = inner.y + y_start;
    let remaining = max_y.saturating_sub(cmd_y_start) as usize;
    if remaining == 0 {
        return;
    }
    for (i, cmd_line) in cmds.iter().take(remaining).enumerate() {
        let cy = cmd_y_start + i as u16;
        if cy >= max_y {
            break;
        }
        let mut spans = vec![super::cmd_spans::lit("  $ ")];
        spans.extend(cmd_line.spans.iter().cloned());
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(inner.x, cy, inner.width, 1),
        );
    }
    if let Some(info) = info {
        let info_y = cmd_y_start + cmds.len().min(remaining) as u16 + 1;
        info.draw(frame, inner, info_y);
    }
}

#[cfg(test)]
mod tests {
    use crate::commands::types::Operation;
    use crate::commands::{
        BookmarkAction, BookmarkDestination, BookmarkMutation, BookmarkPlan,
        BookmarkPlanFingerprint, ChangeId, ResolvedOperation,
    };
    use std::collections::HashMap;

    fn plan_of(mutations: Vec<BookmarkMutation>) -> BookmarkPlan {
        BookmarkPlan {
            operation: ResolvedOperation::Concrete(Operation::Rebase),
            mutations,
            fingerprint: BookmarkPlanFingerprint {
                identities: Vec::new(),
                destinations: Vec::new(),
            },
            squash: None,
            detach_head: None,
        }
    }

    fn set(name: &str, id: &str) -> BookmarkMutation {
        BookmarkMutation {
            name: name.into(),
            action: BookmarkAction::Set(BookmarkDestination::Existing(ChangeId::new(id).unwrap())),
        }
    }

    fn rendered(plan: &BookmarkPlan, shortest: &HashMap<String, String>) -> Vec<String> {
        super::bookmark_plan_commands(plan, shortest)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn preview_delete_uses_an_exact_pattern_only_where_needed() {
        for name in [
            "qa*", "qa?", "qa[1]", "qa{a,b}", "glob:qa", "qa|alt", "café", "a++b", "a..b", "a.-b",
            "-qa", "qa+",
        ] {
            let line = super::bookmark_command(name, None).to_string();
            assert_eq!(line, format!("jj bookmark delete -- 'exact:\"{name}\"'"));
            let set = super::bookmark_command(name, Some("kk")).to_string();
            assert_eq!(
                set,
                format!("jj bookmark set --revision kk -- '\"{name}\"'")
            );
        }
        for name in ["plain", "feat/part--2.1+rev", "A_2---3"] {
            assert_eq!(
                super::bookmark_command(name, None).to_string(),
                format!("jj bookmark delete -- {name}")
            );
            assert_eq!(
                super::bookmark_command(name, Some("kk")).to_string(),
                format!("jj bookmark set --revision kk -- {name}")
            );
        }
    }

    #[test]
    fn a_destination_renders_as_a_proven_prefix_or_in_full() {
        let mut shortest = HashMap::new();
        shortest.insert("kkkkkkkkllllllll".to_string(), "kk".to_string());
        let plan = plan_of(vec![
            set("known", "kkkkkkkkllllllll"),
            set("unknown", "mmmmmmmmnnnnnnnn"),
        ]);
        assert_eq!(
            rendered(&plan, &shortest),
            vec![
                "jj bookmark set --revision kk -- known",
                // No proven prefix, so the full id, never a blind truncation,
                // which is exactly where a preview stops naming one revision.
                "jj bookmark set --revision mmmmmmmmnnnnnnnn -- unknown",
            ]
        );
    }

    #[test]
    fn the_merge_destination_renders_as_the_merge_the_operation_creates() {
        let plan = plan_of(vec![BookmarkMutation {
            name: "feat".into(),
            action: BookmarkAction::Set(BookmarkDestination::NewMerge),
        }]);
        assert_eq!(
            rendered(&plan, &HashMap::new()),
            vec!["jj bookmark set --revision <merge> -- feat"]
        );
    }

    #[test]
    fn bookmark_repair_commands_quote_the_name() {
        let plan = plan_of(vec![
            set("a$b", "kkkkkkkkllllllll"),
            set("it's", "kkkkkkkkllllllll"),
            BookmarkMutation {
                name: "two words".into(),
                action: BookmarkAction::Delete,
            },
        ]);
        assert_eq!(
            rendered(&plan, &HashMap::new()),
            [
                r#"jj bookmark set --revision kkkkkkkkllllllll -- '"a$b"'"#,
                r#"jj bookmark set --revision kkkkkkkkllllllll -- '"it'"'"'s"'"#,
                r#"jj bookmark delete -- 'exact:"two words"'"#,
            ]
        );
    }

    #[test]
    fn a_deletion_renders_as_a_deletion() {
        let plan = plan_of(vec![BookmarkMutation {
            name: "feat".into(),
            action: BookmarkAction::Delete,
        }]);
        assert_eq!(
            rendered(&plan, &HashMap::new()),
            vec!["jj bookmark delete -- feat"]
        );
    }

    #[test]
    fn two_intentions_on_one_bookmark_render_as_two_ordered_attempts() {
        // The preview shows what execution attempts, in order. It does not
        // collapse the pair, because execution does not either.
        let plan = plan_of(vec![
            set("shared", "ssssssssssssssss"),
            set("shared", "tttttttttttttttt"),
        ]);
        assert_eq!(
            rendered(&plan, &HashMap::new()),
            vec![
                "jj bookmark set --revision ssssssssssssssss -- shared",
                "jj bookmark set --revision tttttttttttttttt -- shared",
            ]
        );
    }
}

/// Acceptance test for defect #8: one plan, rendered and executed, must name
/// the same revisions in the same order.
///
/// In-crate because the renderer is `pub(crate)`. It drives a real jj repo, so
/// it needs `jj` on PATH like the integration suites.
#[cfg(test)]
mod parity_tests {
    use crate::commands::types::Operation;
    use crate::commands::{
        self, BookmarkAttempt, BookmarkDestination, BookmarkPlan, ChangeId, ResolvedOperation,
    };
    use crate::jujutsu;
    use ji_test_support::TestEnv;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    const TEMPLATE: &str = "{{ bookmark }}";

    /// A repo with a `feat` workspace holding its own work, a target with its
    /// own work, and a singular bookmark on each: the diverged state in which
    /// every operation has something to say.
    ///
    /// Owns its [`TestEnv`] for the whole test, not just construction: the
    /// isolation and its allocation sentinel have to outlive the workload.
    struct Repo {
        env: TestEnv,
        root: PathBuf,
        /// Anchored once, after the fixture is fully built: every ji call below
        /// goes through it, so these tests exercise the same guarded path
        /// production does.
        ctx: crate::workspace_link::RepoContext,
    }

    impl Repo {
        fn jj(&self, cwd: &Path, args: &[&str]) -> String {
            self.env.jj(cwd, args)
        }

        fn change_id(&self, root: &Path, revset: &str) -> String {
            self.jj(
                root,
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    revset,
                    "--template",
                    "change_id",
                ],
            )
        }
    }

    fn diverged_repo() -> Repo {
        let env = TestEnv::new();
        let root = env.path().join("repo").join("main");
        std::fs::create_dir_all(&root).unwrap();
        // Identity is JJ_USER/JJ_EMAIL from the recipe. It binds when each
        // commit below is created and allocates nothing outside the repository.
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::write(root.join("base.txt"), "base").unwrap();
        env.jj(&root, &["describe", "-m", "base revision"]);
        let base = env.jj(
            &root,
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                "change_id",
            ],
        );

        let feat = env.path().join("feat");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                &feat.to_string_lossy(),
                "--name",
                "feat",
                "--revision",
                &base,
                "-m",
                "feat start",
            ],
        );
        std::fs::write(feat.join("f.txt"), "f").unwrap();
        env.jj(&feat, &["describe", "-m", "feature work"]);

        env.jj(&root, &["new", "-m", "target work"]);
        std::fs::write(root.join("t.txt"), "t").unwrap();
        env.jj(&root, &["describe", "-m", "target work"]);

        for ws in ["feat", "default"] {
            let head = env.jj(
                &root,
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    &format!("\"{ws}\"@"),
                    "--template",
                    "change_id",
                ],
            );
            env.jj(&root, &["bookmark", "create", "-r", &head, "--", ws]);
        }
        let ctx = crate::workspace_link::RepoContext::discover_from_with_env(
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        Repo { env, root, ctx }
    }

    /// `(bookmark, revision-as-shown)` parsed out of the rendered lines: the
    /// text a user actually reads, not an internal structure.
    fn rendered_pairs(
        plan: &BookmarkPlan,
        shortest: &HashMap<String, String>,
    ) -> Vec<(String, String)> {
        super::bookmark_plan_commands(plan, shortest)
            .iter()
            .map(|line| {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                if let Some(rest) = text.strip_prefix("jj bookmark delete -- ") {
                    return (rest.to_string(), String::new());
                }
                let rest = text
                    .strip_prefix("jj bookmark set --revision ")
                    .unwrap_or_else(|| panic!("unrecognised preview line: {text}"));
                let (rev, name) = rest.split_once(" -- ").expect("preview line shape");
                (name.to_string(), rev.to_string())
            })
            .collect()
    }

    fn shortest_for(
        ctx: &crate::workspace_link::RepoContext,
        plan: &BookmarkPlan,
    ) -> HashMap<String, String> {
        let ids: Vec<&str> = plan
            .fingerprint
            .destinations
            .iter()
            .map(crate::commands::ChangeId::as_str)
            .collect();
        jujutsu::shortest_change_ids(ctx, &ids).unwrap()
    }

    /// The rendered revision must identify exactly one commit, and it must be
    /// the planned one. An ambiguous prefix fails here rather than being
    /// normalised away; that is the case where a preview stops naming a
    /// revision at all.
    fn assert_names_exactly(repo: &Repo, root: &Path, shown: &str, expected: &ChangeId) {
        let out = repo.jj(
            root,
            &[
                "log",
                "--no-graph",
                "--revision",
                shown,
                "--template",
                "change_id ++ \"\\n\"",
            ],
        );
        let lines: Vec<&str> = out.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(
            lines.len(),
            1,
            "preview shows `{shown}`, which names {} revisions",
            lines.len()
        );
        assert_eq!(
            lines[0],
            expected.as_str(),
            "preview names another revision"
        );
    }

    #[test]
    fn one_plan_renders_and_executes_the_same_ordered_destinations() {
        let repo = diverged_repo();
        let root = repo.root.as_path();
        let info =
            commands::detect_sync_mode(&repo.ctx, "feat", "default").expect("detect sync mode");

        // Rebase gives the two sides *different* concrete destinations, so an
        // ordering or side mix-up cannot pass by coincidence.
        let plan = commands::plan_bookmarks(
            &repo.ctx,
            ResolvedOperation::Concrete(Operation::Rebase),
            &info,
            "feat",
            "default",
            TEMPLATE,
            "repo",
        )
        .expect("planning should succeed");
        let shortest = shortest_for(&repo.ctx, &plan);

        // 1. the ordered rendered intentions
        let rendered = rendered_pairs(&plan, &shortest);
        for ((_, shown), mutation) in rendered.iter().zip(&plan.mutations) {
            let commands::BookmarkAction::Set(BookmarkDestination::Existing(id)) = &mutation.action
            else {
                unreachable!("rebase plans only concrete destinations")
            };
            assert_names_exactly(&repo, root, shown, id);
        }

        // 2. the ordered executor trace from the same plan
        let result = commands::apply_bookmark_plan(&repo.ctx, &plan, None, "feat", vec![]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let expected: Vec<BookmarkAttempt> = plan
            .mutations
            .iter()
            .map(|m| BookmarkAttempt {
                name: m.name.clone(),
                destination: match &m.action {
                    commands::BookmarkAction::Set(BookmarkDestination::Existing(id)) => {
                        Some(id.clone())
                    }
                    _ => unreachable!(),
                },
            })
            .collect();
        assert_eq!(result.attempts, expected);
        assert_eq!(
            rendered.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
            result
                .attempts
                .iter()
                .map(|a| a.name.clone())
                .collect::<Vec<_>>(),
            "preview and executor must agree on the order of attempts"
        );

        // 3. the final bookmark state
        for attempt in &result.attempts {
            let placed = repo.change_id(root, &format!("bookmarks(exact:\"{}\")", attempt.name));
            assert_eq!(
                placed,
                attempt.destination.as_ref().unwrap().as_str(),
                "bookmark {} did not land where the plan said",
                attempt.name
            );
        }
    }

    #[test]
    fn the_merge_destination_resolves_to_the_merge_the_operation_created() {
        let repo = diverged_repo();
        let root = repo.root.as_path();
        let info =
            commands::detect_sync_mode(&repo.ctx, "feat", "default").expect("detect sync mode");

        let plan = commands::plan_bookmarks(
            &repo.ctx,
            ResolvedOperation::Concrete(Operation::Merge),
            &info,
            "feat",
            "default",
            TEMPLATE,
            "repo",
        )
        .expect("planning should succeed");

        // Parity is semantic here, not concrete: the id does not exist while
        // the preview is on screen, so the preview says `<merge>` and the
        // trace carries whatever the operation read back.
        let rendered = rendered_pairs(&plan, &HashMap::new());
        assert!(
            rendered.iter().all(|(_, shown)| shown == "<merge>"),
            "a merge destination must be marked, not guessed: {rendered:?}"
        );

        // Stand in for the merge the operation would create.
        repo.jj(root, &["new", "-m", "stand-in merge"]);
        let merge = repo.change_id(root, "@");
        let result = commands::apply_bookmark_plan(&repo.ctx, &plan, Some(&merge), "feat", vec![]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(
            result
                .attempts
                .iter()
                .all(|a| a.destination.as_ref().map(ChangeId::as_str) == Some(merge.as_str())),
            "every `<merge>` must resolve to the one merge id: {:?}",
            result.attempts
        );
        for attempt in &result.attempts {
            let placed = repo.change_id(root, &format!("bookmarks(exact:\"{}\")", attempt.name));
            assert_eq!(placed, merge);
        }
    }
}

#[cfg(test)]
mod footer_tests {
    use super::*;

    fn close_like() -> Footer<'static> {
        Footer::new(vec![
            FooterKey::proceed("y/Enter", "accept"),
            FooterKey::secondary("c", "copy"),
            FooterKey::secondary("Esc", "cancel"),
        ])
    }

    fn style_of(footer: &Footer<'_>, content: &str) -> Style {
        footer
            .line()
            .spans
            .iter()
            .find(|span| span.content == content)
            .unwrap_or_else(|| panic!("{content:?} is not a span of {:?}", footer.text()))
            .style
    }

    #[test]
    fn footer_text_follows_the_default_spacing() {
        assert_eq!(
            close_like().text(),
            "  y/Enter  accept   c  copy   Esc  cancel"
        );
    }

    #[test]
    fn roles_pick_their_default_styles() {
        let footer = close_like();
        assert_eq!(
            style_of(&footer, "y/Enter"),
            Style::default().fg(Color::Green).bold()
        );
        assert_eq!(style_of(&footer, "c"), Style::default().bold());
        assert_eq!(style_of(&footer, "accept"), Style::default().dim());
        let destroy = Footer::new(vec![
            FooterKey::destroy("y", "remove"),
            FooterKey::secondary("n/Esc", "keep"),
        ]);
        assert_eq!(
            style_of(&destroy, "y"),
            Style::default().fg(Color::Red).bold()
        );
    }

    #[test]
    fn an_unavailable_key_is_dim() {
        let footer = Footer::new(vec![
            FooterKey::proceed("Enter", "create").available(false),
            FooterKey::secondary("Esc", "cancel"),
        ]);
        assert_eq!(style_of(&footer, "Enter"), Style::default().dim());
    }

    #[test]
    fn an_override_replaces_the_style_outright() {
        let cyan = Style::default().fg(Color::Cyan).bold();
        let footer = Footer::new(vec![
            FooterKey::proceed("y", "update"),
            FooterKey {
                key_style: Some(cyan),
                ..FooterKey::secondary("d", "diff").available(false)
            },
        ]);
        assert_eq!(style_of(&footer, "d"), cyan, "no dim modifier is added");
    }

    #[test]
    fn a_label_override_replaces_dim() {
        let footer = Footer::new(vec![FooterKey {
            label_style: Some(Style::default().italic()),
            ..FooterKey::proceed("Enter", "go")
        }]);
        assert_eq!(style_of(&footer, "go"), Style::default().italic());
    }

    #[test]
    fn spacing_can_be_overridden() {
        let footer = Footer {
            spacing: FooterSpacing {
                indent: 0,
                key_gap: 1,
                binding_gap: 2,
            },
            ..close_like()
        };
        assert_eq!(footer.text(), "y/Enter accept  c copy  Esc cancel");
    }

    #[test]
    #[should_panic(expected = "exactly one main key")]
    fn a_footer_needs_exactly_one_main_key() {
        Footer::new(vec![
            FooterKey::proceed("y", "go"),
            FooterKey::destroy("x", "delete"),
        ]);
    }
}
