use super::dialog_common::{
    self, DialogLayout, Footer, FooterKey, SyncMode, SyncModeInfo, TargetWorkspace,
};
use super::dialog_info::Diagram;
use crate::jujutsu::OpHeadId;
use crate::{commands, jj_utils, jujutsu, operations};
use crossterm::event::KeyCode;
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear};
use std::collections::HashMap;

const NAME_W: usize = 20;

pub(crate) struct SyncDialog {
    pub source_name: String,
    pub source_path: std::path::PathBuf,
    pub targets: Vec<TargetWorkspace>,
    target_index: usize,
    /// The anchored repository, carried so every recomputation this dialog
    /// makes is re-validated against the repository the session anchored to.
    ctx: crate::workspace_link::RepoContext,
    sync_info: Option<SyncModeInfo>,
    shortest_ids: HashMap<String, String>,
    /// Config workspace-path template (for singular-bookmark identification).
    workspace_path_template: String,
    /// Repository display name (for singular-bookmark identification).
    repo_name: String,
    /// The bookmark plan for the current target, produced by the same
    /// `commands::plan_bookmarks` execution consumes. `None` means planning
    /// failed; the notice carries why and the execute gate refuses.
    bookmark_plan: Option<commands::BookmarkPlan>,
    /// Transient notices rendered at the top of the dialog (stale-refresh
    /// banner, snapshot failures). Cleared on target cycle.
    pub(crate) notice: Vec<String>,
    /// Op head at the last point the dialog's data was made fresh (open or an
    /// in-place stale refresh, both preceded by a snapshot). The execute gate
    /// compares the *current* op head against this, not `sync_info.op_head`:
    /// `recompute()` re-stamps the latter to "now" on every target change,
    /// which would otherwise mask external movement from the gate.
    ///
    /// `None` means there is no baseline to compare against, and the execute
    /// gate refuses on it. A placeholder such as `""` would compare unequal to
    /// every real head and read as "the repository moved", causing a refresh
    /// loop rather than a refusal.
    pub(crate) freshness_baseline: Option<OpHeadId>,
}

impl SyncDialog {
    pub(crate) fn new(
        source_name: String,
        source_path: std::path::PathBuf,
        targets: Vec<TargetWorkspace>,
        default_target_idx: usize,
        ctx: crate::workspace_link::RepoContext,
        workspace_path_template: String,
        repo_name: String,
    ) -> Self {
        let mut dialog = Self {
            source_name,
            source_path,
            targets,
            target_index: default_target_idx,
            ctx,
            sync_info: None,
            shortest_ids: HashMap::new(),
            workspace_path_template,
            repo_name,
            bookmark_plan: None,
            notice: Vec::new(),
            freshness_baseline: None,
        };
        dialog.recompute();
        // Baseline = op head when this dialog's data was first made fresh
        // (the open handler snapshotted via refresh() immediately before).
        dialog.freshness_baseline = dialog.sync_info.as_ref().map(|i| i.op_head.clone());
        dialog
    }

    /// Re-anchor the freshness baseline (call after an in-place refresh, whose
    /// snapshot makes the data current again).
    pub(crate) fn set_freshness_baseline(&mut self, op_head: Option<OpHeadId>) {
        self.freshness_baseline = op_head;
    }

    pub(crate) fn selected_target(&self) -> Option<&TargetWorkspace> {
        self.targets.get(self.target_index)
    }

    /// Return the cached sync mode info (if computed).
    pub(crate) fn sync_info(&self) -> Option<&SyncModeInfo> {
        self.sync_info.as_ref()
    }

    /// Replace the cached sync mode info (execute-gate Equivalent path:
    /// identical plan, newer op head).
    pub(crate) fn set_sync_info(&mut self, info: SyncModeInfo) {
        self.sync_info = Some(info);
    }

    /// Re-resolve executable inputs from fresh workspace data after a stale
    /// gate detection: replace the target list (preserving the selection by
    /// name) and update the source path. Returns notices for anything that
    /// could not be preserved. Caller runs `recompute()` afterwards.
    pub(crate) fn refresh_entries(
        &mut self,
        source_path: Option<std::path::PathBuf>,
        targets: Vec<TargetWorkspace>,
    ) -> Vec<String> {
        let mut notices = Vec::new();
        let prev = self.selected_target().map(|t| t.name.clone());
        self.targets = targets;
        self.target_index = match prev
            .as_deref()
            .and_then(|name| self.targets.iter().position(|t| t.name == name))
        {
            Some(idx) => idx,
            None => {
                if prev.is_some() {
                    notices.push("previous target no longer exists — selection reset".to_string());
                }
                0
            }
        };
        match source_path {
            Some(p) => self.source_path = p,
            None => notices.push(format!(
                "source workspace {} no longer exists",
                self.source_name
            )),
        }
        notices
    }

    pub(crate) fn handle_key(&mut self, key: KeyCode) {
        let len = self.targets.len();
        // With 0 or 1 target there is nothing to cycle, so return before the
        // cycle branches so a single-target dialog's stale-refresh banner is
        // not cleared by a no-op Left/Right.
        if len <= 1 {
            return;
        }
        match key {
            KeyCode::Char('k') | KeyCode::Left => {
                // Clear the stale-refresh banner only when the target actually
                // cycles (matches close/transfer's cycle_target behavior); a
                // stray key must not erase the warning before re-confirmation.
                self.notice.clear();
                self.target_index = if self.target_index == 0 {
                    len - 1
                } else {
                    self.target_index - 1
                };
            }
            KeyCode::Char('j') | KeyCode::Right => {
                self.notice.clear();
                self.target_index = if self.target_index >= len - 1 {
                    0
                } else {
                    self.target_index + 1
                };
            }
            _ => {}
        }
    }

    /// Recompute cached mode info for the current target.
    /// Called on construction and after target changes.
    pub(crate) fn recompute(&mut self) {
        let Some(target) = self.selected_target() else {
            self.sync_info = None;
            self.shortest_ids.clear();
            return;
        };
        let tgt_owned = target.name.clone();
        let ctx = &self.ctx;

        // A failed op-head read is not a sync mode, so it cannot be carried as
        // `SyncMode::Error`: that variant still names a *baseline*, and there
        // isn't one. No cached info means the execute gate refuses.
        let info = match commands::detect_sync_mode(ctx, &self.source_name, &tgt_owned) {
            Ok(info) => info,
            Err(e) => {
                self.notice
                    .push(format!("could not read repository state: {e:#}"));
                self.sync_info = None;
                self.shortest_ids.clear();
                return;
            }
        };

        // Plan the bookmark placements from the same producer execution uses,
        // so the preview names the revisions the placement will use. A planning
        // failure is surfaced and blocks confirmation; it is never read as "this
        // workspace has no bookmark", which would omit a line the executor
        // still acts on.
        self.bookmark_plan = if matches!(info.mode, SyncMode::Error(_)) {
            // Nothing to plan, and the preview already names the error.
            None
        } else {
            match commands::plan_bookmarks(
                ctx,
                commands::ResolvedOperation::Sync,
                &info,
                &self.source_name,
                &tgt_owned,
                &self.workspace_path_template,
                &self.repo_name,
            ) {
                Ok(plan) => Some(plan),
                Err(e) => {
                    self.notice.push(format!("bookmark planning failed: {e:#}"));
                    None
                }
            }
        };

        // Batch-resolve shortest prefixes for display, including every planned
        // destination: a preview must name a destination by a prefix jj proved
        // unique, or in full.
        let mut all_ids: Vec<&str> = vec![&info.src_effective_head, &info.tgt_effective_head];
        all_ids.push(&info.src_actual_head);
        all_ids.push(&info.tgt_actual_head);
        if let Some(id) = &info.src_trivial_id {
            all_ids.push(id);
        }
        if let Some(id) = &info.tgt_trivial_id {
            all_ids.push(id);
        }
        if let Some(plan) = &self.bookmark_plan {
            all_ids.extend(
                plan.fingerprint
                    .destinations
                    .iter()
                    .map(crate::commands::ChangeId::as_str),
            );
        }
        self.shortest_ids = match jujutsu::shortest_change_ids(ctx, &all_ids) {
            Ok(map) => map,
            Err(e) => {
                self.notice
                    .push(format!("could not shorten change ids: {e:#}"));
                HashMap::new()
            }
        };

        self.sync_info = Some(info);
    }

    /// The plan the preview renders and the deferred execution consumes.
    pub(crate) fn bookmark_plan(&self) -> Option<&commands::BookmarkPlan> {
        self.bookmark_plan.as_ref()
    }

    /// The shortest prefix jj proved unique, or the full id.
    fn shortest<'a>(&'a self, id: &'a str) -> &'a str {
        dialog_common::prefix_or_full(&self.shortest_ids, id)
    }

    /// Whether the current target has an actionable sync operation (not InSync/Error).
    /// `y`/`Enter` runs the operation the sync mode calls for; it is dim when
    /// there is none.
    pub(crate) fn footer(&self) -> Footer<'static> {
        Footer::new(vec![
            accept_key(self.sync_info.as_ref().map(|info| &info.mode)),
            FooterKey::secondary("Esc", "cancel"),
        ])
    }

    pub(crate) fn has_operation(&self) -> bool {
        self.sync_info
            .as_ref()
            .is_some_and(|info| !matches!(info.mode, SyncMode::InSync | SyncMode::Error(_)))
    }

    /// Build the list of jj commands that will be executed (styled for display).
    pub(crate) fn planned_commands(&self) -> Vec<Line<'static>> {
        use super::cmd_spans::{in_workspace, lit, quoted_msg, rev};

        let Some(target) = self.selected_target() else {
            return vec![];
        };
        let Some(info) = &self.sync_info else {
            return vec![];
        };
        let src = &self.source_name;
        let tgt = &target.name;
        let s = |id: &str| -> String { self.shortest(id).to_string() };

        let src_short = s(&info.src_effective_head);
        let tgt_short = s(&info.tgt_effective_head);

        let step_msg_text = jj_utils::make_desc(jj_utils::Op::Step, None);
        let mut cmds: Vec<Line<'static>> = Vec::new();

        match info.mode {
            SyncMode::InSync => {
                cmds.push(Line::from(vec![lit("already in sync")]));
            }
            SyncMode::Error(ref e) => {
                cmds.push(Line::from(vec![lit(&format!("error: {e}"))]));
            }
            _ if !jujutsu::portable_shell_name(src) || !jujutsu::portable_shell_name(tgt) => {
                cmds.push(Line::from(format!(
                    "sync workspace {} with {}",
                    crate::approvals::render_line(src),
                    crate::approvals::render_line(tgt)
                )));
            }
            SyncMode::SourceOnly => {
                // Source has new work: fast-forward target.
                let detail = format!("{tgt}@ to {src}@{src_short}");
                let msg_text = jj_utils::make_desc(jj_utils::Op::FastForward, Some(&detail));
                cmds.push(Line::from(vec![
                    in_workspace(tgt, "jj new "),
                    rev(&src_short),
                    lit(" -m "),
                    quoted_msg(&msg_text),
                ]));
                if info.src_trivial_id.is_none() {
                    cmds.push(Line::from(vec![
                        in_workspace(src, "jj new -m "),
                        quoted_msg(&step_msg_text),
                    ]));
                }
                if let Some(id) = &info.tgt_trivial_id {
                    cmds.push(Line::from(vec![
                        in_workspace(tgt, "jj abandon "),
                        rev(&s(id)),
                    ]));
                }
            }
            SyncMode::TargetOnly => {
                // Target has new work: fast-forward source.
                let detail = format!("{src}@ to {tgt}@{tgt_short}");
                let msg_text = jj_utils::make_desc(jj_utils::Op::FastForward, Some(&detail));
                cmds.push(Line::from(vec![
                    in_workspace(src, "jj new "),
                    rev(&tgt_short),
                    lit(" -m "),
                    quoted_msg(&msg_text),
                ]));
                if info.tgt_trivial_id.is_none() {
                    cmds.push(Line::from(vec![
                        in_workspace(tgt, "jj new -m "),
                        quoted_msg(&step_msg_text),
                    ]));
                }
                if let Some(id) = &info.src_trivial_id {
                    cmds.push(Line::from(vec![
                        in_workspace(src, "jj abandon "),
                        rev(&s(id)),
                    ]));
                }
            }
            SyncMode::Diverged => {
                // `operations::merge` merges the *effective* heads and labels
                // the merge with `merge_detail`'s shape. Rendering the actual
                // heads and `merge_abandon_parents_old`'s "X into Y" wording
                // described a different operation than sync runs.
                let detail = operations::merge_detail(
                    src,
                    &info.src_effective_head,
                    tgt,
                    &info.tgt_effective_head,
                );
                let msg_text = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));
                cmds.push(Line::from(vec![
                    lit("jj new "),
                    rev(&src_short),
                    lit(" "),
                    rev(&tgt_short),
                    lit(" -m "),
                    quoted_msg(&msg_text),
                ]));
                // The source's step runs in the workspace the merge was
                // created in, so `jj new` takes no parent argument; only the
                // target's names the merge explicitly.
                cmds.push(Line::from(vec![
                    in_workspace(src, "jj new -m "),
                    quoted_msg(&step_msg_text),
                ]));
                cmds.push(Line::from(vec![
                    in_workspace(tgt, "jj new <merge> -m "),
                    quoted_msg(&step_msg_text),
                ]));
                // Abandon trivial tips last.
                for (opt, ws) in [
                    (&info.src_trivial_id, src.as_str()),
                    (&info.tgt_trivial_id, tgt.as_str()),
                ] {
                    if let Some(id) = opt {
                        cmds.push(Line::from(vec![
                            in_workspace(ws, "jj abandon "),
                            rev(&s(id)),
                        ]));
                    }
                }
            }
        }

        // Singular bookmark placements, rendered from the plan execution
        // consumes. Printing `"<ws>"@` would name the workspace's *actual*
        // head after the operation, which after a sync is the trivial
        // step-forward revision, not where the bookmark lands. Gating each
        // line on the sync mode would drop the source line in `SourceOnly` and
        // the target line in `TargetOnly`, even though both bookmarks move.
        if let Some(plan) = &self.bookmark_plan {
            cmds.extend(dialog_common::bookmark_plan_commands(
                plan,
                &self.shortest_ids,
            ));
        }

        cmds
    }

    pub(crate) fn draw(&self, frame: &mut Frame, area: Rect) {
        frame.render_widget(Clear, area);

        let target_name = self
            .selected_target()
            .map(|t| t.name.as_str())
            .unwrap_or("?");
        let Some(mi) = &self.sync_info else {
            return;
        };

        let title = match mi.mode {
            SyncMode::InSync => format!(" @{} and @{target_name} in sync ", self.source_name),
            SyncMode::SourceOnly => {
                format!(" Fast-forward @{target_name} to @{} ", self.source_name)
            }
            SyncMode::TargetOnly => {
                format!(" Fast-forward @{} to @{target_name} ", self.source_name)
            }
            SyncMode::Diverged => {
                format!(" Merge @{} and @{target_name} ", self.source_name)
            }
            SyncMode::Error(_) => " Sync error ".to_string(),
        };

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().dim())
            .title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.height < 4 || inner.width < 20 {
            return;
        }

        // Compute info for current mode.
        let diagram_info = match mi.mode {
            SyncMode::Diverged => Some(Diagram::Merge.info()),
            SyncMode::SourceOnly | SyncMode::TargetOnly => Some(Diagram::FastForward.info()),
            _ => None,
        };

        // Compute bottom section size (help + commands + info).
        let cmds = self.planned_commands();
        let cmd_lines = cmds.len() as u16;
        let bottom_h =
            dialog_common::bottom_section_height(cmd_lines, diagram_info.as_ref(), inner.width);
        // Notices, including a stale refusal's two rows, take priority over
        // the preview when the pane is short.
        let top_h = inner
            .height
            .saturating_sub(bottom_h)
            .max(self.notice.len() as u16)
            .min(inner.height);

        let mut layout = DialogLayout::new(inner, top_h);

        // --- TOP SECTION ---

        // Transient notices (stale-refresh banner, snapshot failures).
        if !self.notice.is_empty() {
            for n in &self.notice {
                layout.draw_line(
                    frame,
                    &[Span::styled(
                        format!(" \u{26a0} {n}"),
                        Style::default().fg(Color::Yellow),
                    )],
                );
            }
            layout.skip(1);
        }

        // Target workspace
        if let Some(target) = self.selected_target() {
            layout.draw_target_row(frame, target, self.targets.len() > 1, Some(NAME_W));
        }

        layout.skip(1);

        // Mode description
        let mode_desc = match mi.mode {
            SyncMode::InSync => "already in sync \u{2014} nothing to do".to_string(),
            SyncMode::SourceOnly => {
                format!("fast-forward {target_name} to {}", self.source_name)
            }
            SyncMode::TargetOnly => {
                format!("fast-forward {} to {target_name}", self.source_name)
            }
            SyncMode::Diverged => {
                format!("merge {} and {target_name}", self.source_name)
            }
            SyncMode::Error(ref msg) => msg.clone(),
        };
        layout.draw_line(
            frame,
            &[Span::styled(
                format!("  {mode_desc}"),
                Style::default().dim(),
            )],
        );

        layout.gap();

        layout.draw_help_box(frame, &self.footer());

        // --- BOTTOM: command preview + info diagram ---
        dialog_common::draw_command_preview(
            frame,
            inner,
            layout.y_offset(),
            &cmds,
            diagram_info.as_ref(),
        );
    }
}

/// Sync's main key, labelled with the operation it would run and available
/// only when there is one.
fn accept_key(mode: Option<&SyncMode>) -> FooterKey<'static> {
    let (label, available) = match mode {
        Some(SyncMode::SourceOnly | SyncMode::TargetOnly) => ("fast-forward", true),
        Some(SyncMode::Diverged) => ("merge", true),
        Some(SyncMode::InSync | SyncMode::Error(_)) | None => ("accept", false),
    };
    FooterKey::proceed("y/Enter", label).available(available)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialog_common::KeyRole;

    #[test]
    fn sync_footer_dims_when_in_sync() {
        let cases = [
            (None, "accept", false),
            (Some(SyncMode::InSync), "accept", false),
            (Some(SyncMode::Error("boom".to_string())), "accept", false),
            (Some(SyncMode::SourceOnly), "fast-forward", true),
            (Some(SyncMode::TargetOnly), "fast-forward", true),
            (Some(SyncMode::Diverged), "merge", true),
        ];
        for (mode, label, available) in cases {
            let key = accept_key(mode.as_ref());
            assert_eq!(key.keys, "y/Enter", "{label}");
            assert_eq!(key.label, label, "{label}");
            assert_eq!(key.role, KeyRole::Proceed, "{label}");
            assert_eq!(key.available, available, "{label}");
        }
    }
}
