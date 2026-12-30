use super::dialog_common::{
    self, DialogLayout, Footer, FooterKey, SyncMode, SyncModeInfo, TargetWorkspace,
};
use super::dialog_info::Diagram;
use crate::commands::BookmarkPlan;
pub(crate) use crate::commands::types::{BookmarkAction, DialogIntent, Operation};
use crate::mutation_rev::MutationRev;
use crate::workspace_link::RepoContext;
use crate::{commands, graph, jj_utils, jujutsu, jujutsu::OpHeadId, jujutsu::RevisionInfo};
use crossterm::event::KeyCode;
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear};
use std::collections::HashMap;
use std::path::PathBuf;

pub(crate) struct CloseDialog {
    pub workspace_name: String,
    pub workspace_path: PathBuf,
    /// The source's chain, `default@..<source>@`.
    pub revisions: Vec<RevisionInfo>,
    /// Revisions unique to this workspace's chain, as selected by
    /// [`commands::close::abandonable_revisions`].
    pub abandon_revisions: Vec<RevisionInfo>,
    pub delete_files: bool,
    pub intent: DialogIntent,
    pub targets: Vec<TargetWorkspace>,
    pub target_index: usize,
    /// Index into `all_operations()` for the currently highlighted operation.
    pub selected_index: usize,
    /// The anchored repository, carried so every recomputation this dialog
    /// makes is re-validated against the repository the session anchored to.
    pub ctx: RepoContext,
    /// Mode info for transfer/close state detection.
    pub close_info: Option<SyncModeInfo>,
    /// Bookmark action to perform on close.
    pub bookmark_action: BookmarkAction,
    /// Non-singular bookmark names in the workspace's revision chain.
    pub bookmarks: Vec<String>,
    /// Bookmark plans keyed by the *resolved* operation, from the same
    /// `commands::plan_bookmarks` execution consumes. `None` records a
    /// planning failure, which blocks confirmation.
    ///
    /// Populated lazily: planning costs jj calls, so an operation is planned
    /// the first time the selection lands on it and reused afterwards. Always
    /// from a key handler, never from a render, so nothing shells out mid-draw.
    bookmark_plans: HashMap<Operation, Option<BookmarkPlan>>,
    /// Config workspace-path template (for target singular-bookmark identification).
    workspace_path_template: String,
    /// Repository display name (for target singular-bookmark identification).
    repo_name: String,
    /// Cached shortest-prefix forms of change IDs (full → shortest).
    shortest_ids: HashMap<String, String>,
    /// What a squash combines, when squash is offered: the source has commits of
    /// its own and they are effectively linear. Recomputed when target cycles.
    squash_range: Option<jj_utils::SquashRange>,
    /// Transient notices rendered at the top of the dialog (stale-refresh
    /// banner, restored-selection notes). Cleared on target cycle.
    pub notice: Vec<String>,
    /// Set when the selected target cannot back a target-consuming operation
    /// (e.g. it vanished during a stale refresh). While set, only disposal
    /// operations (Detach/Abandon) are offered. Cleared on target cycle.
    pub target_unavailable: Option<String>,
    /// Set when the source workspace vanished during a stale refresh: every
    /// close/transfer operation consumes the source, so no operations are
    /// offered while this is set (Enter inert).
    pub source_missing: bool,
    /// Op head at the last point the dialog's data was made fresh (open or an
    /// in-place stale refresh). The execute gate compares the current op head
    /// against this, not `close_info.op_head`: `recompute_close_mode()`
    /// re-stamps the latter to "now" on every target cycle, which would
    /// otherwise mask external movement (stale revisions/bookmarks/target ids)
    /// from the gate.
    ///
    /// `None` means there is no baseline to compare against, and the execute
    /// gate refuses on it (see `SyncDialog::freshness_baseline`).
    pub freshness_baseline: Option<OpHeadId>,
}

impl CloseDialog {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        workspace_name: String,
        workspace_path: PathBuf,
        revisions: Vec<RevisionInfo>,
        abandon_revisions: Vec<RevisionInfo>,
        intent: DialogIntent,
        targets: Vec<TargetWorkspace>,
        default_target_idx: usize,
        ctx: RepoContext,
        bookmarks: Vec<String>,
        workspace_path_template: String,
        repo_name: String,
    ) -> Self {
        let mut dialog = Self {
            workspace_name,
            workspace_path,
            revisions,
            abandon_revisions,
            delete_files: matches!(intent, DialogIntent::Close),
            intent,
            targets,
            target_index: default_target_idx,
            selected_index: 0,
            ctx,
            close_info: None,
            bookmark_action: BookmarkAction::NoAction,
            bookmarks,
            bookmark_plans: HashMap::new(),
            workspace_path_template,
            repo_name,
            shortest_ids: HashMap::new(),
            squash_range: None,
            notice: Vec::new(),
            target_unavailable: None,
            source_missing: false,
            freshness_baseline: None,
        };
        dialog.recompute_close_mode();
        dialog.ensure_bookmark_plan();
        // Baseline = op head when this dialog's data was first made fresh
        // (the open handler snapshotted via refresh() immediately before).
        dialog.freshness_baseline = dialog.close_info.as_ref().map(|i| i.op_head.clone());
        dialog
    }

    /// Re-anchor the freshness baseline (call after an in-place refresh).
    pub(crate) fn set_freshness_baseline(&mut self, op_head: Option<OpHeadId>) {
        self.freshness_baseline = op_head;
    }

    pub(crate) fn toggle_delete_files(&mut self) {
        self.delete_files = !self.delete_files;
    }

    pub(crate) fn cycle_bookmark_action(&mut self) {
        self.bookmark_action = match self.bookmark_action {
            BookmarkAction::NoAction => BookmarkAction::Advance,
            BookmarkAction::Advance => BookmarkAction::Delete,
            BookmarkAction::Delete => BookmarkAction::NoAction,
        };
    }

    pub(crate) fn cycle_target(&mut self) {
        if !self.targets.is_empty() {
            self.target_index = (self.target_index + 1) % self.targets.len();
        }
        self.selected_index = 0;
        self.notice.clear();
        self.target_unavailable = None;
    }

    pub(crate) fn cycle_target_back(&mut self) {
        if !self.targets.is_empty() {
            self.target_index = (self.target_index + self.targets.len() - 1) % self.targets.len();
        }
        self.selected_index = 0;
        self.notice.clear();
        self.target_unavailable = None;
    }

    /// Recompute close-mode info for the current target.
    /// Always refreshes the shortest-ID cache (needed for both Transfer and Close).
    pub(crate) fn recompute_close_mode(&mut self) {
        // As in the sync dialog: a failed op-head read leaves no cached info,
        // which is what the execute gate refuses on.
        let target_name = self.selected_target().map(|t| t.name.clone());
        self.close_info = match target_name {
            None => None,
            Some(name) => match Self::detect_close_mode(&self.ctx, &self.workspace_name, &name) {
                Ok(info) => Some(info),
                Err(e) => {
                    self.notice
                        .push(format!("could not read repository state: {e:#}"));
                    None
                }
            },
        };
        // Every cached plan was built against the previous state.
        self.bookmark_plans.clear();
        self.squash_range = match self.offered_squash_range() {
            Ok(range) => range,
            Err(e) => {
                self.notice
                    .push(format!("could not check whether squash is possible: {e:#}"));
                None
            }
        };
        self.recompute_shortest_ids();
        self.ensure_bookmark_plan();
    }

    /// What a squash combines, if one can be offered.
    fn offered_squash_range(&self) -> anyhow::Result<Option<jj_utils::SquashRange>> {
        let Some(info) = &self.close_info else {
            return Ok(None);
        };
        // Same derivation planning and execution use, so the preview and the
        // revisions squashed cannot differ.
        let range = jj_utils::find_squash_range(
            &self.ctx,
            &self.workspace_name,
            &info.lca,
            &info.src_effective_head,
        )?;
        Ok(match range {
            Some(range) if graph::is_effectively_linear(&self.ctx, &range.revisions)? => {
                Some(range)
            }
            _ => None,
        })
    }

    /// Resolve an adaptive selection to the operation execution will actually
    /// run, through the same `commands` resolvers close and transfer use.
    fn resolve_operation(&self, op: Operation) -> Option<Operation> {
        let mode = &self.close_info.as_ref()?.mode;
        match op {
            Operation::AdaptiveMerge => commands::resolve_adaptive_transfer(mode).ok(),
            Operation::AdaptiveClose => commands::resolve_adaptive_close(mode).ok(),
            concrete => Some(concrete),
        }
    }

    /// Plan the selected operation's bookmark placements, unless already
    /// cached for it. A planning failure is recorded and surfaced; it must not
    /// read as "this workspace has no bookmark", which would drop a preview
    /// line the executor still acts on.
    pub(crate) fn ensure_bookmark_plan(&mut self) {
        let Some(resolved) = self.selected_op().and_then(|op| self.resolve_operation(op)) else {
            return;
        };
        if self.bookmark_plans.contains_key(&resolved) {
            return;
        }
        let (Some(info), Some(target_name)) = (
            self.close_info.clone(),
            self.selected_target().map(|t| t.name.clone()),
        ) else {
            return;
        };
        let planned = commands::plan_bookmarks(
            &self.ctx,
            commands::ResolvedOperation::Concrete(resolved),
            &info,
            &self.workspace_name,
            &target_name,
            &self.workspace_path_template,
            &self.repo_name,
        );
        let entry = match planned {
            Ok(plan) => {
                let ids: Vec<&str> = plan
                    .fingerprint
                    .destinations
                    .iter()
                    .map(crate::commands::ChangeId::as_str)
                    .collect();
                match jujutsu::shortest_change_ids(&self.ctx, &ids) {
                    Ok(extra) => self.shortest_ids.extend(extra),
                    Err(e) => self
                        .notice
                        .push(format!("could not shorten change ids: {e:#}")),
                }
                Some(plan)
            }
            Err(e) => {
                self.notice.push(format!("bookmark planning failed: {e:#}"));
                None
            }
        };
        self.bookmark_plans.insert(resolved, entry);
    }

    /// The plan for the selected operation, once planned. `None` covers both
    /// "not yet planned" and "planning failed"; [`Self::planning_failed`]
    /// distinguishes them for the execute gate.
    pub(crate) fn bookmark_plan(&self, operation: Operation) -> Option<&BookmarkPlan> {
        // Resolving first makes this idempotent for an already-concrete
        // operation, so callers need not know which they hold.
        let resolved = self.resolve_operation(operation)?;
        self.bookmark_plans.get(&resolved)?.as_ref()
    }

    /// Whether the selected operation could not be planned.
    pub(crate) fn planning_failed(&self) -> bool {
        self.selected_op()
            .and_then(|op| self.resolve_operation(op))
            .is_some_and(|resolved| matches!(self.bookmark_plans.get(&resolved), Some(None)))
    }

    /// Recompute shortest-prefix cache for all change IDs used in `planned_commands`.
    pub(crate) fn recompute_shortest_ids(&mut self) {
        let mut ids: Vec<&str> = Vec::new();
        // Target
        if let Some(t) = self.selected_target() {
            ids.push(&t.change_id);
        }
        // Revisions (for abandon display)
        for r in &self.abandon_revisions {
            ids.push(&r.change_id);
        }
        // Mode heads
        if let Some(info) = &self.close_info {
            ids.push(&info.src_effective_head);
            ids.push(&info.tgt_effective_head);
            ids.push(&info.src_actual_head);
            ids.push(&info.tgt_actual_head);
            if let Some(id) = &info.src_trivial_id {
                ids.push(id);
            }
            if let Some(id) = &info.tgt_trivial_id {
                ids.push(id);
            }
            if !info.lca.is_empty() {
                ids.push(&info.lca);
            }
        }
        if let Some(range) = &self.squash_range {
            ids.extend(range.revisions.iter().map(MutationRev::as_arg));
        }
        self.shortest_ids = match jujutsu::shortest_change_ids(&self.ctx, &ids) {
            Ok(map) => map,
            Err(e) => {
                self.notice
                    .push(format!("could not shorten change ids: {e:#}"));
                HashMap::new()
            }
        };
    }

    /// The shortest prefix jj proved unique, or the full id.
    fn shortest<'a>(&'a self, id: &'a str) -> &'a str {
        dialog_common::prefix_or_full(&self.shortest_ids, id)
    }

    /// Detect the sync state between source and target workspaces.
    fn detect_close_mode(
        ctx: &RepoContext,
        src_name: &str,
        tgt_name: &str,
    ) -> anyhow::Result<SyncModeInfo> {
        commands::detect_sync_mode(ctx, src_name, tgt_name)
    }

    /// Dialog-internal key handling: operation navigation, target cycling,
    /// and toggles. Returns true if the target selection changed (the caller
    /// resyncs the graph). Confirm/copy/Esc (and the freshness gate and
    /// deferred execution they trigger) stay with the App.
    pub(crate) fn handle_key(&mut self, key: KeyCode) -> bool {
        match key {
            // Navigate operations
            KeyCode::Up => {
                self.move_up();
            }
            KeyCode::Down => {
                self.move_down();
            }
            // Cycle target workspace
            KeyCode::Left if self.targets.len() > 1 => {
                self.cycle_target_back();
                self.recompute_close_mode();
                return true;
            }
            KeyCode::Right if self.targets.len() > 1 => {
                self.cycle_target();
                self.recompute_close_mode();
                return true;
            }
            // Key shortcuts to jump to operation
            KeyCode::Char('a') => {
                let op = match self.intent {
                    DialogIntent::Transfer => Operation::AdaptiveMerge,
                    DialogIntent::Close => Operation::AdaptiveClose,
                };
                self.jump_to(op);
            }
            KeyCode::Char(c @ '1'..='4') => {
                self.jump_to_key(c);
            }
            KeyCode::Char('d') if self.intent == DialogIntent::Close => {
                self.jump_to(Operation::Detach);
            }
            // Toggles
            KeyCode::Char('b')
                if self.intent == DialogIntent::Close && !self.bookmarks.is_empty() =>
            {
                self.cycle_bookmark_action();
            }
            KeyCode::Char('k') if self.intent == DialogIntent::Close => {
                self.toggle_delete_files();
            }
            _ => {}
        }
        false
    }

    pub(crate) fn move_up(&mut self) {
        self.selected_index = self.selected_index.saturating_sub(1);
        self.ensure_bookmark_plan();
    }

    pub(crate) fn move_down(&mut self) {
        let max = self.all_operations().len().saturating_sub(1);
        if self.selected_index < max {
            self.selected_index += 1;
        }
        self.ensure_bookmark_plan();
    }

    /// Jump selection to the given operation, if it exists in the list.
    pub(crate) fn jump_to(&mut self, op: Operation) {
        if let Some(idx) = self.all_operations().iter().position(|o| *o == op) {
            self.selected_index = idx;
            self.ensure_bookmark_plan();
        }
    }

    /// Jump selection to the operation matching a key character (e.g. '1', '2', 'a', 'd').
    pub(crate) fn jump_to_key(&mut self, key: char) {
        let ops = self.all_operations();
        let mut num_idx = 0usize;
        for (i, op) in ops.iter().enumerate() {
            let op_key = Self::op_key(*op, num_idx);
            if !matches!(
                op,
                Operation::AdaptiveMerge
                    | Operation::AdaptiveClose
                    | Operation::Detach
                    | Operation::Abandon
            ) {
                num_idx += 1;
            }
            if op_key == key.to_string() {
                self.selected_index = i;
                self.ensure_bookmark_plan();
                return;
            }
        }
    }

    /// The currently highlighted operation.
    /// `y`/`Enter` runs the selected operation, `c` copies its commands.
    pub(crate) fn footer(&self) -> Footer<'static> {
        Footer::new(vec![
            accept_key(self.selected_op(), !self.all_operations().is_empty()),
            FooterKey::secondary("c", "copy"),
            FooterKey::secondary("Esc", "cancel"),
        ])
    }

    pub(crate) fn selected_op(&self) -> Option<Operation> {
        self.all_operations().get(self.selected_index).copied()
    }

    pub(crate) fn selected_target(&self) -> Option<&TargetWorkspace> {
        self.targets.get(self.target_index)
    }

    /// All navigable operations for the current direction and intent.
    pub(crate) fn all_operations(&self) -> Vec<Operation> {
        // Every operation consumes the source workspace.
        if self.source_missing {
            return Vec::new();
        }
        // Target-consuming operations need a usable target; disposal ops
        // (Detach/Abandon) never consume one and stay offered.
        let mut ops = if self.target_unavailable.is_some() {
            Vec::new()
        } else {
            self.available_operations()
        };
        if self.intent == DialogIntent::Close {
            ops.extend([Operation::Detach, Operation::Abandon]);
        }
        ops
    }

    /// Merge/sync operations available for the current state.
    ///
    /// `Operation::MergeAbandonOld` ("merge (old)") is deliberately not offered:
    /// it is disabled at both entry points (here and the CLI `TransferMethod`
    /// value enum), leaving its execution path intact but unreachable.
    fn available_operations(&self) -> Vec<Operation> {
        let mode = self.close_info.as_ref().map(|i| &i.mode);
        let squashable = || self.squash_range.is_some();
        match self.intent {
            DialogIntent::Transfer => match mode {
                Some(SyncMode::SourceOnly) => {
                    let mut ops = vec![
                        Operation::AdaptiveMerge,
                        Operation::FastForwardTarget,
                        Operation::Merge,
                    ];
                    if squashable() {
                        ops.push(Operation::Squash);
                    }
                    ops
                }
                Some(SyncMode::TargetOnly) => vec![
                    Operation::AdaptiveMerge,
                    Operation::FastForwardSource,
                    Operation::Merge,
                ],
                Some(SyncMode::Diverged) => {
                    let mut ops = vec![
                        Operation::AdaptiveMerge,
                        Operation::Merge,
                        Operation::Rebase,
                    ];
                    if squashable() {
                        ops.push(Operation::Squash);
                    }
                    ops
                }
                _ => vec![],
            },
            DialogIntent::Close => match mode {
                Some(SyncMode::SourceOnly) => {
                    let mut ops = vec![
                        Operation::AdaptiveClose,
                        Operation::FastForwardTargetClose,
                        Operation::MergeClose,
                    ];
                    if squashable() {
                        ops.push(Operation::SquashClose);
                    }
                    ops
                }
                Some(SyncMode::Diverged) => {
                    let mut ops = vec![Operation::AdaptiveClose, Operation::MergeClose];
                    if squashable() {
                        ops.push(Operation::SquashClose);
                    }
                    ops
                }
                // TargetOnly / InSync: source has no unique work, just disposal
                _ => vec![],
            },
        }
    }

    fn op_label(op: Operation) -> &'static str {
        match op {
            Operation::Merge => "merge",
            Operation::AdaptiveMerge => "adaptive",
            Operation::FastForwardTarget | Operation::FastForwardSource => "fast forward",
            Operation::MergeAbandonOld => "merge (old)",
            Operation::Rebase => "rebase",
            Operation::Squash => "squash",
            Operation::AdaptiveClose => "adaptive",
            Operation::MergeClose => "merge",
            Operation::SquashClose => "squash",
            Operation::FastForwardTargetClose => "fast forward",
            Operation::Detach => "detach",
            Operation::Abandon => "abandon",
        }
    }

    /// Build description spans for an operation. Dynamic names are italic.
    fn op_desc_spans(&self, op: Operation, base_style: Style) -> Vec<Span<'_>> {
        let source = self.workspace_name.as_str();
        let target = self
            .selected_target()
            .map(|t| t.name.as_str())
            .unwrap_or("default");
        let s = |text: &str| Span::styled(text.to_string(), base_style);
        let name = |n: &str| Span::styled(n.to_string(), base_style.italic());
        match op {
            Operation::Merge => vec![s(" merge "), name(source), s(" and "), name(target)],
            Operation::AdaptiveMerge => {
                let mode = self.close_info.as_ref().map(|i| &i.mode);
                match mode {
                    Some(SyncMode::SourceOnly) => {
                        vec![s(" fast-forward "), name(target), s(" to "), name(source)]
                    }
                    Some(SyncMode::TargetOnly) => {
                        vec![s(" fast-forward "), name(source), s(" to "), name(target)]
                    }
                    Some(SyncMode::Diverged) => {
                        vec![s(" merge "), name(source), s(" and "), name(target)]
                    }
                    _ => vec![s(" (unavailable)")],
                }
            }
            Operation::FastForwardTarget => {
                vec![s(" fast-forward "), name(target), s(" to "), name(source)]
            }
            Operation::FastForwardSource => {
                vec![s(" fast-forward "), name(source), s(" to "), name(target)]
            }
            Operation::MergeAbandonOld => {
                vec![s(" merge "), name(source), s(" and "), name(target)]
            }
            Operation::Rebase => {
                vec![s(" rebase "), name(source), s(" onto "), name(target)]
            }
            Operation::Squash => {
                vec![
                    s(" squash "),
                    name(source),
                    s(", merge with "),
                    name(target),
                ]
            }
            Operation::AdaptiveClose => {
                let mode = self.close_info.as_ref().map(|i| &i.mode);
                match mode {
                    Some(SyncMode::SourceOnly) => {
                        vec![
                            s(" fast-forward "),
                            name(target),
                            s(" to "),
                            name(source),
                            s(", forget "),
                            name(source),
                        ]
                    }
                    Some(SyncMode::Diverged) => {
                        vec![
                            s(" merge into "),
                            name(target),
                            s(", forget "),
                            name(source),
                        ]
                    }
                    _ => vec![s(" (unavailable)")],
                }
            }
            Operation::MergeClose => {
                vec![
                    s(" merge into "),
                    name(target),
                    s(", forget "),
                    name(source),
                ]
            }
            Operation::SquashClose => {
                vec![
                    s(" squash "),
                    name(source),
                    s(", merge into "),
                    name(target),
                    s(", forget "),
                    name(source),
                ]
            }
            Operation::FastForwardTargetClose => {
                vec![
                    s(" fast-forward "),
                    name(target),
                    s(" to "),
                    name(source),
                    s(", forget "),
                    name(source),
                ]
            }
            Operation::Detach => vec![s(" leave revisions in place")],
            Operation::Abandon => vec![s(" delete revisions no other workspace uses")],
        }
    }

    fn op_diagram(op: Operation, close_mode: Option<&SyncMode>) -> Option<Diagram> {
        match op {
            Operation::Merge | Operation::MergeAbandonOld => Some(Diagram::Merge),
            Operation::Rebase => Some(Diagram::Rebase),
            Operation::Squash => Some(Diagram::Squash),
            Operation::AdaptiveMerge => match close_mode {
                Some(SyncMode::SourceOnly | SyncMode::TargetOnly) => Some(Diagram::FastForward),
                Some(SyncMode::Diverged) => Some(Diagram::Merge),
                _ => None,
            },
            Operation::FastForwardTarget | Operation::FastForwardSource => {
                Some(Diagram::FastForward)
            }
            Operation::AdaptiveClose => match close_mode {
                Some(SyncMode::SourceOnly) => Some(Diagram::FastForwardTargetClose),
                Some(SyncMode::Diverged) => Some(Diagram::MergeClose),
                _ => None,
            },
            Operation::MergeClose => Some(Diagram::MergeClose),
            Operation::SquashClose => Some(Diagram::SquashClose),
            Operation::FastForwardTargetClose => Some(Diagram::FastForwardTargetClose),
            Operation::Detach => Some(Diagram::Detach),
            Operation::Abandon => Some(Diagram::Abandon),
        }
    }

    fn op_key(op: Operation, index: usize) -> String {
        match op {
            Operation::AdaptiveMerge | Operation::AdaptiveClose => "a".to_string(),
            Operation::Detach => "d".to_string(),
            Operation::Abandon => " ".to_string(),
            _ => format!("{}", index + 1),
        }
    }

    /// Build the list of jj commands that will be executed for a given operation (styled for display).
    pub(crate) fn planned_commands(&self, operation: Operation) -> Vec<Line<'static>> {
        use super::cmd_spans::{in_workspace, lit, quoted_msg, rev};

        let name = &self.workspace_name;
        let mut cmds: Vec<Line<'static>> = Vec::new();

        let target_name = self
            .selected_target()
            .map(|t| t.name.as_str())
            .unwrap_or("default");
        let target_id = self.shortest(
            self.selected_target()
                .map(|t| t.change_id.as_str())
                .unwrap_or("?"),
        );

        // Helper: "jj squash --into <destination> --from '<newest> | … | <oldest>'".
        // The destination comes first because a long range runs off the line.
        let squash_cmd = |range: &jj_utils::SquashRange| {
            let from: Vec<&str> = range
                .revisions
                .iter()
                .map(|revision| self.shortest(revision.as_arg()))
                .collect();
            Line::from(vec![
                lit("jj squash --into "),
                rev(self.shortest(range.destination.as_arg())),
                lit(" --from '"),
                rev(&from.join(" | ")),
                lit("' -m "),
                quoted_msg(&jj_utils::make_desc(jj_utils::Op::Squash, Some("..."))),
            ])
        };

        let forget_cmd = || match crate::workspace_link::forget_command(name, true) {
            Some(command) => Line::from(vec![lit(&command)]),
            None => Line::from(format!(
                "forget workspace {}",
                crate::approvals::render_line(name)
            )),
        };

        match operation {
            _ if !matches!(operation, Operation::Detach | Operation::Abandon)
                && (!jujutsu::portable_shell_name(name)
                    || !jujutsu::portable_shell_name(target_name)) =>
            {
                if self.intent == DialogIntent::Close {
                    cmds.push(forget_cmd());
                }
                cmds.push(Line::from(format!(
                    "{} workspace {} with {}",
                    Self::op_label(operation),
                    crate::approvals::render_line(name),
                    crate::approvals::render_line(target_name)
                )));
            }
            Operation::Merge => {
                if let Some(info) = &self.close_info {
                    let src_eff = self.shortest(&info.src_effective_head);
                    let tgt_eff = self.shortest(&info.tgt_effective_head);
                    let detail = format!("{name}@{src_eff} + {target_name}@{tgt_eff}");
                    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));
                    let step_msg = jj_utils::make_desc(jj_utils::Op::Step, None);

                    cmds.push(Line::from(vec![
                        in_workspace(name, "jj new "),
                        rev(src_eff),
                        lit(" "),
                        rev(tgt_eff),
                        lit(" -m "),
                        quoted_msg(&merge_msg),
                    ]));
                    cmds.push(Line::from(vec![
                        in_workspace(name, "jj new -m "),
                        quoted_msg(&step_msg),
                    ]));
                    cmds.push(Line::from(vec![
                        in_workspace(target_name, "jj new <merge> -m "),
                        quoted_msg(&step_msg),
                    ]));
                }
            }
            Operation::AdaptiveMerge => {
                let Some(resolved) = self.resolve_operation(Operation::AdaptiveMerge) else {
                    return cmds;
                };
                return self.planned_commands(resolved);
            }
            Operation::FastForwardTarget => {
                if let Some(info) = &self.close_info {
                    let src_eff = self.shortest(&info.src_effective_head);
                    let detail = format!("{target_name}@ to {name}@{src_eff}");
                    let ff_msg = jj_utils::make_desc(jj_utils::Op::FastForward, Some(&detail));
                    let step_msg = jj_utils::make_desc(jj_utils::Op::Step, None);

                    cmds.push(Line::from(vec![
                        in_workspace(target_name, "jj new "),
                        rev(src_eff),
                        lit(" -m "),
                        quoted_msg(&ff_msg),
                    ]));
                    if info.src_trivial_id.is_none() {
                        cmds.push(Line::from(vec![
                            in_workspace(name, "jj new -m "),
                            quoted_msg(&step_msg),
                        ]));
                    }
                    if let Some(id) = &info.tgt_trivial_id {
                        cmds.push(Line::from(vec![
                            in_workspace(target_name, "jj abandon "),
                            rev(self.shortest(id)),
                        ]));
                    }
                }
            }
            Operation::FastForwardSource => {
                if let Some(info) = &self.close_info {
                    let tgt_eff = self.shortest(&info.tgt_effective_head);
                    let detail = format!("{name}@ to {target_name}@{tgt_eff}");
                    let ff_msg = jj_utils::make_desc(jj_utils::Op::FastForward, Some(&detail));
                    let step_msg = jj_utils::make_desc(jj_utils::Op::Step, None);

                    cmds.push(Line::from(vec![
                        in_workspace(name, "jj new "),
                        rev(tgt_eff),
                        lit(" -m "),
                        quoted_msg(&ff_msg),
                    ]));
                    if info.tgt_trivial_id.is_none() {
                        cmds.push(Line::from(vec![
                            in_workspace(target_name, "jj new -m "),
                            quoted_msg(&step_msg),
                        ]));
                    }
                    if let Some(id) = &info.src_trivial_id {
                        cmds.push(Line::from(vec![
                            in_workspace(name, "jj abandon "),
                            rev(self.shortest(id)),
                        ]));
                    }
                }
            }
            Operation::MergeAbandonOld => {
                if let Some(info) = &self.close_info {
                    let src_eff = self.shortest(&info.src_effective_head);
                    let tgt_eff = self.shortest(&info.tgt_effective_head);
                    let step_msg = jj_utils::make_desc(jj_utils::Op::Step, None);

                    let src_at = self.shortest(&info.src_actual_head);
                    let tgt_at = self.shortest(&info.tgt_actual_head);
                    let detail = format!("{target_name}@{tgt_eff} into {name}@{src_eff}");
                    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));
                    cmds.push(Line::from(vec![
                        lit("jj new "),
                        rev(src_at),
                        lit(" "),
                        rev(tgt_at),
                        lit(" -m "),
                        quoted_msg(&merge_msg),
                    ]));
                    cmds.push(Line::from(vec![
                        in_workspace(name, "jj new <merge> -m "),
                        quoted_msg(&step_msg),
                    ]));
                    cmds.push(Line::from(vec![
                        in_workspace(target_name, "jj new <merge> -m "),
                        quoted_msg(&step_msg),
                    ]));

                    // Abandon trivial heads.
                    if let Some(id) = &info.src_trivial_id {
                        cmds.push(Line::from(vec![lit("jj abandon "), rev(self.shortest(id))]));
                    }
                    if let Some(id) = &info.tgt_trivial_id {
                        cmds.push(Line::from(vec![lit("jj abandon "), rev(self.shortest(id))]));
                    }
                }
            }
            Operation::Rebase => {
                if let Some(info) = &self.close_info {
                    let src_eff = self.shortest(&info.src_effective_head);
                    let tgt_eff = self.shortest(&info.tgt_effective_head);
                    let lca = self.shortest(&info.lca);
                    let step_msg = jj_utils::make_desc(jj_utils::Op::Step, None);

                    cmds.push(Line::from(vec![
                        lit("jj rebase --source "),
                        rev(&format!("roots({lca}..{src_eff})")),
                        lit(" --onto "),
                        rev(tgt_eff),
                    ]));
                    if info.tgt_trivial_id.is_none() {
                        cmds.push(Line::from(vec![
                            in_workspace(target_name, "jj new -m "),
                            quoted_msg(&step_msg),
                        ]));
                    }
                }
            }
            Operation::Squash => {
                if let (Some(info), Some(range)) = (&self.close_info, &self.squash_range) {
                    let src_eff = self.shortest(&info.src_effective_head);
                    let tgt_eff = self.shortest(&info.tgt_effective_head);
                    let squashed = self.shortest(range.destination.as_arg());
                    let detail = format!("{name}@{src_eff} + {target_name}@{tgt_eff}");
                    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));
                    let step_msg = jj_utils::make_desc(jj_utils::Op::Step, None);

                    cmds.push(squash_cmd(range));
                    cmds.push(Line::from(vec![
                        in_workspace(name, "jj new "),
                        rev(squashed),
                        lit(" "),
                        rev(tgt_eff),
                        lit(" -m "),
                        quoted_msg(&merge_msg),
                    ]));
                    cmds.push(Line::from(vec![
                        in_workspace(name, "jj new -m "),
                        quoted_msg(&step_msg),
                    ]));
                    cmds.push(Line::from(vec![
                        in_workspace(target_name, "jj new <merge> -m "),
                        quoted_msg(&step_msg),
                    ]));
                }
            }
            Operation::AdaptiveClose => {
                let Some(resolved) = self.resolve_operation(Operation::AdaptiveClose) else {
                    return cmds;
                };
                return self.planned_commands(resolved);
            }
            Operation::MergeClose => {
                if let Some(info) = &self.close_info {
                    let src_eff = self.shortest(&info.src_effective_head);
                    let tgt_eff = self.shortest(&info.tgt_effective_head);
                    let detail = format!("{name}@{src_eff} + {target_name}@{tgt_eff}");
                    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));

                    cmds.push(forget_cmd());
                    cmds.push(Line::from(vec![
                        lit("jj new "),
                        rev(src_eff),
                        lit(" "),
                        rev(tgt_eff),
                        lit(" -m "),
                        quoted_msg(&merge_msg),
                    ]));
                }
            }
            Operation::SquashClose => {
                if let (Some(info), Some(range)) = (&self.close_info, &self.squash_range) {
                    let src_eff = self.shortest(&info.src_effective_head);
                    let tgt_eff = self.shortest(&info.tgt_effective_head);
                    let squashed = self.shortest(range.destination.as_arg());
                    let detail = format!("{name}@{src_eff} + {target_name}@{tgt_eff}");
                    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));

                    cmds.push(forget_cmd());
                    cmds.push(squash_cmd(range));
                    cmds.push(Line::from(vec![
                        lit("jj new "),
                        rev(squashed),
                        lit(" "),
                        rev(tgt_eff),
                        lit(" -m "),
                        quoted_msg(&merge_msg),
                    ]));
                }
            }
            Operation::FastForwardTargetClose => {
                if let Some(info) = &self.close_info {
                    let src_eff = self.shortest(&info.src_effective_head);

                    cmds.push(forget_cmd());
                    cmds.push(Line::from(vec![
                        in_workspace(target_name, "jj edit "),
                        rev(src_eff),
                    ]));
                    if let Some(id) = &info.tgt_trivial_id {
                        cmds.push(Line::from(vec![
                            in_workspace(target_name, "jj abandon "),
                            rev(self.shortest(id)),
                        ]));
                    }
                }
            }
            Operation::Detach => {
                cmds.push(forget_cmd());
            }
            Operation::Abandon => {
                cmds.push(forget_cmd());
                if !self.abandon_revisions.is_empty() {
                    let mut spans = vec![lit("jj abandon ")];
                    for (i, r) in self.abandon_revisions.iter().enumerate() {
                        if i > 0 {
                            spans.push(lit(" "));
                        }
                        spans.push(rev(self.shortest(r.change_id.as_str())));
                    }
                    cmds.push(Line::from(spans));
                }
            }
        }

        // Singular bookmark placements, rendered from the plan execution
        // consumes. Printing `"<ws>"@` here would be wrong for most operations: the
        // workspace's *actual* head, which after an operation is the trivial
        // step-forward revision ji just created, not where the bookmark lands.
        if let Some(plan) = self.bookmark_plan(operation) {
            cmds.extend(dialog_common::bookmark_plan_commands(
                plan,
                &self.shortest_ids,
            ));
        }

        // Manual bookmark action commands (close only, before file deletion).
        if self.intent == DialogIntent::Close && !self.bookmarks.is_empty() {
            match self.bookmark_action {
                BookmarkAction::Advance => {
                    for bm in &self.bookmarks {
                        cmds.push(dialog_common::bookmark_command(bm, Some(target_id)));
                    }
                }
                BookmarkAction::Delete => {
                    for bm in &self.bookmarks {
                        cmds.push(dialog_common::bookmark_command(bm, None));
                    }
                }
                BookmarkAction::NoAction => {}
            }
        }

        if self.intent == DialogIntent::Close
            && self.delete_files
            && !self.workspace_path.as_os_str().is_empty()
        {
            // Display notation, not a command: ji removes the directory
            // itself. `rm -rf` read as something ji shells out to, which it
            // never has.
            cmds.push(Line::from(vec![lit(&format!(
                "remove directory {}",
                self.workspace_path.display()
            ))]));
        }

        cmds
    }

    pub(crate) fn draw(&self, frame: &mut Frame, area: Rect) {
        frame.render_widget(Clear, area);

        let title = match self.intent {
            DialogIntent::Transfer => format!(" Transfer: {} ", self.workspace_name),
            DialogIntent::Close => format!(" Close: {} ", self.workspace_name),
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().dim())
            .title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.height < 6 || inner.width < 20 {
            return;
        }

        // Compute command section size.
        let all_ops = self.all_operations();
        let cmds = all_ops
            .get(self.selected_index)
            .map(|op| self.planned_commands(*op))
            .unwrap_or_default();
        let info = all_ops.get(self.selected_index).and_then(|op| {
            let cm = self.close_info.as_ref().map(|i| &i.mode);
            Self::op_diagram(*op, cm).map(|d| d.info())
        });
        let target = self.selected_target();
        let mode_desc = mode_description(
            self.intent,
            self.close_info.as_ref().map(|i| &i.mode),
            &self.workspace_name,
            target.map_or("default", |t| t.name.as_str()),
        );
        let closing = self.intent == DialogIntent::Close;
        let show_bookmarks = closing && !self.bookmarks.is_empty();
        let separate = |i: usize| {
            all_ops[i] == Operation::Detach
                || (i > 0
                    && matches!(
                        all_ops[i - 1],
                        Operation::AdaptiveMerge | Operation::AdaptiveClose
                    ))
        };

        // Reserve the controls, footer, and at least one revision row before
        // spending any rows on the diagram or command preview.
        let controls = all_ops.len().max(1) + usize::from(closing) + usize::from(show_bookmarks);
        let height = usize::from(inner.height);
        let available =
            height.saturating_sub(controls + usize::from(dialog_common::HELP_BOX_HEIGHT));
        // Even when no name fits, the bookmark toggle needs an overflow count.
        let detail_rows = available.saturating_sub(usize::from(show_bookmarks));
        let target = target.filter(|_| detail_rows > 0);
        let notice_rows = self
            .notice
            .len()
            .min(detail_rows.saturating_sub(usize::from(target.is_some())));
        let show_mode =
            !mode_desc.is_empty() && notice_rows + usize::from(target.is_some()) < detail_rows;
        let details = notice_rows + usize::from(target.is_some()) + usize::from(show_mode);
        let names = if show_bookmarks {
            self.bookmarks.len()
        } else {
            0
        };
        // Two gaps around the target, two around the toggles.
        let gaps = usize::from(notice_rows > 0)
            + usize::from(show_mode)
            + (0..all_ops.len()).filter(|&i| separate(i)).count()
            + 4;
        let preview = available.saturating_sub(details + names + gaps + 1);
        let info =
            info.filter(|diagram| cmds.len() + usize::from(diagram.height(inner.width)) <= preview);
        let cmds = if cmds.len() <= preview {
            cmds.as_slice()
        } else {
            &[]
        };
        let available = available
            - cmds.len()
            - info
                .as_ref()
                .map_or(0, |d| usize::from(d.height(inner.width)));
        let (revisions, none) = if self.selected_op() == Some(Operation::Abandon) {
            (&self.abandon_revisions, "  (no revisions to abandon)")
        } else {
            (&self.revisions, "  (no unique revisions)")
        };
        let gap = u16::from(details + names + gaps + revisions.len().max(1) <= available);
        let remaining = available.saturating_sub(details + gaps * usize::from(gap));
        // Keep one revision row whenever both lists fit.
        let name_rows = names.min(if remaining > 1 {
            remaining - 1
        } else {
            remaining
        });
        let revision_rows = remaining - name_rows;
        let mut layout = DialogLayout::new(inner, inner.height);

        // --- TOP SECTION ---

        // Transient notices (stale-refresh banner, snapshot failures).
        if notice_rows > 0 {
            for n in self.notice.iter().take(notice_rows) {
                layout.draw_line(
                    frame,
                    &[Span::styled(
                        format!(" \u{26a0} {n}"),
                        Style::default().fg(Color::Yellow),
                    )],
                );
            }
            layout.skip(gap);
        }

        // Revision list: what the selected operation acts on.
        if revisions.is_empty() && revision_rows > 0 {
            layout.draw_line(frame, &[Span::styled(none, Style::default().dim())]);
        } else if revision_rows > 0 {
            let max_revs = revision_rows - usize::from(revisions.len() > revision_rows);
            for (i, rev) in revisions.iter().take(max_revs).enumerate() {
                let is_head = i == 0;
                let marker = if is_head { " @" } else { "  " };
                layout.draw_line(
                    frame,
                    &[
                        Span::styled(marker, Style::default().fg(Color::Green)),
                        Span::styled(
                            format!(" {} ", dialog_common::short(&rev.change_id)),
                            Style::default().fg(Color::Yellow),
                        ),
                        Span::styled(
                            crate::text_utils::description_first_line(&rev.description),
                            Style::default().dim(),
                        ),
                    ],
                );
            }
            if revisions.len() > max_revs {
                layout.draw_line(
                    frame,
                    &[Span::styled(
                        format!("  ... and {} more", revisions.len() - max_revs),
                        Style::default().dim(),
                    )],
                );
            }
        }

        layout.skip(gap);

        // Target workspace
        if let Some(target) = target {
            layout.draw_target_row(frame, target, self.targets.len() > 1, None);
        }

        layout.skip(gap);

        if show_mode {
            layout.draw_line(
                frame,
                &[Span::styled(
                    format!("  {mode_desc}"),
                    Style::default().dim(),
                )],
            );
            layout.skip(gap);
        }

        // Operations (unified navigable list)
        if all_ops.is_empty() {
            layout.draw_line(
                frame,
                &[Span::styled(
                    "  (no operations available)",
                    Style::default().dim(),
                )],
            );
        } else {
            // Track the number-key index separately from the all_ops index
            let mut num_idx = 0usize;
            for (i, op) in all_ops.iter().enumerate() {
                if separate(i) {
                    layout.skip(gap);
                }
                let selected = i == self.selected_index;
                let key = Self::op_key(*op, num_idx);
                if !matches!(
                    op,
                    Operation::AdaptiveMerge
                        | Operation::AdaptiveClose
                        | Operation::Detach
                        | Operation::Abandon
                ) {
                    num_idx += 1;
                }
                let label = Self::op_label(*op);
                let label_w = 13;
                let (prefix, key_style, label_style, desc_style) = if selected {
                    (
                        "> ",
                        Style::default().fg(Color::Green).bold(),
                        Style::default().fg(Color::Green),
                        Style::default().fg(Color::Green).dim(),
                    )
                } else {
                    (
                        "  ",
                        Style::default().bold(),
                        Style::default(),
                        Style::default().dim(),
                    )
                };
                let mut spans = vec![
                    Span::styled(format!("{prefix}{key}"), key_style),
                    Span::styled(format!("  {label:<label_w$}"), label_style),
                ];
                spans.extend(self.op_desc_spans(*op, desc_style));
                layout.draw_line(frame, &spans);
            }
        }

        layout.skip(gap);

        if show_bookmarks {
            let (label, style) = match self.bookmark_action {
                BookmarkAction::NoAction => ("bookmarks [no action]", Style::default().dim()),
                BookmarkAction::Advance => ("bookmarks [advance]", Style::default().bold()),
                BookmarkAction::Delete => {
                    ("bookmarks [delete]", Style::default().fg(Color::Red).bold())
                }
            };
            layout.draw_toggle(frame, "b", label, style);
            let visible = name_rows.saturating_sub(usize::from(names > name_rows));
            for bm in self.bookmarks.iter().take(visible) {
                layout.draw_line(
                    frame,
                    &[Span::styled(
                        format!("       {bm}"),
                        Style::default().fg(Color::DarkGray),
                    )],
                );
            }
            if name_rows > 0 && visible < names {
                layout.draw_line(
                    frame,
                    &[Span::styled(
                        format!("       ... and {} more", names - visible),
                        Style::default().dim(),
                    )],
                );
            }
        }

        if closing {
            let (label, style) = if self.delete_files {
                ("delete files [on]", Style::default().fg(Color::Red).bold())
            } else {
                ("delete files [off]", Style::default().fg(Color::White))
            };
            layout.draw_toggle(frame, "k", label, style);
        }

        layout.skip(gap);

        let mut footer = self.footer();
        if footer.line().width() > usize::from(inner.width) {
            footer.spacing.key_gap = 1;
            footer.spacing.binding_gap = 2;
        }
        layout.draw_help_box(frame, &footer);

        // --- BOTTOM: command preview + info diagram ---
        dialog_common::draw_command_preview(frame, inner, layout.y_offset(), cmds, info.as_ref());
    }
}

/// Close and Transfer's main key: red while the Abandon method is selected,
/// since nothing else marks it, and available only when an operation is.
/// The toggles that delete (`delete files [on]`, `bookmarks [delete]`) are red
/// themselves, so they leave it green.
fn accept_key(selected: Option<Operation>, any_operation: bool) -> FooterKey<'static> {
    let key = if selected == Some(Operation::Abandon) {
        FooterKey::destroy("y/Enter", "accept")
    } else {
        FooterKey::proceed("y/Enter", "accept")
    };
    key.available(any_operation)
}

/// The line under the target row: what the sync state means for this dialog.
///
/// Close and Transfer share the sync state but not what follows from it. When
/// only the target has new work, a transfer fast-forwards the source to it,
/// while a close has nothing to merge and offers only the disposal methods
/// (see [`CloseDialog::available_operations`]).
fn mode_description(
    intent: DialogIntent,
    mode: Option<&SyncMode>,
    source: &str,
    target: &str,
) -> String {
    match mode {
        Some(SyncMode::InSync) => "already in sync \u{2014} nothing to merge".to_string(),
        Some(SyncMode::SourceOnly) => format!("fast-forward {target} to {source}"),
        Some(SyncMode::TargetOnly) => match intent {
            DialogIntent::Transfer => format!("fast-forward {source} to {target}"),
            DialogIntent::Close => {
                format!("{target} already contains {source} \u{2014} nothing to merge")
            }
        },
        Some(SyncMode::Diverged) => format!("merge {source} and {target}"),
        Some(SyncMode::Error(msg)) => msg.clone(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialog_common::KeyRole;
    use ratatui::backend::TestBackend;

    /// Every row of `dialog` drawn at 100x40.
    fn drawn(dialog: &CloseDialog) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(100, 40)).unwrap();
        terminal
            .draw(|frame| dialog.draw(frame, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    /// The workspace list's rendering: the first line, with control characters
    /// made visible rather than silently dropped by the terminal backend.
    #[test]
    fn a_revision_description_renders_its_first_line_escaped() {
        // The dialog spawns jj (shortest ids), so the context needs the exact
        // environment: an inherited one would run jj from the test's cwd.
        let env = ji_test_support::TestEnv::new();
        let (root, linked) = crate::workspace_link::test_support::repo_tree(env.path(), 1);
        let ctx = RepoContext::anchor_between_with_env(
            &linked[0],
            &root,
            crate::jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let dialog = CloseDialog::new(
            "ws0".into(),
            linked[0].clone(),
            vec![RevisionInfo {
                change_id: "abcdefghijkl".into(),
                description: "first\u{1e}sep\u{1b}[31m\nsecond line".into(),
            }],
            vec![],
            DialogIntent::Close,
            vec![],
            0,
            ctx,
            vec![],
            String::new(),
            "repo".into(),
        );
        let rows = drawn(&dialog);
        assert!(
            rows.iter()
                .any(|row| row.contains(r"first\u{1e}sep\u{1b}[31m")),
            "{rows:#?}"
        );
        assert!(
            !rows.iter().any(|row| row.contains("second line")),
            "{rows:#?}"
        );
    }

    /// The description names what the dialog's own methods do. When only the
    /// target has new work, a transfer fast-forwards the source, while a close
    /// has nothing to merge and offers only Detach and Abandon: describing the
    /// transfer there told the user close would move the source.
    #[test]
    fn the_mode_description_matches_what_the_intent_offers() {
        let describe = |intent, mode: SyncMode| mode_description(intent, Some(&mode), "src", "tgt");
        for intent in [DialogIntent::Transfer, DialogIntent::Close] {
            assert_eq!(
                describe(intent, SyncMode::InSync),
                "already in sync \u{2014} nothing to merge"
            );
            assert_eq!(
                describe(intent, SyncMode::SourceOnly),
                "fast-forward tgt to src"
            );
            assert_eq!(describe(intent, SyncMode::Diverged), "merge src and tgt");
            assert_eq!(describe(intent, SyncMode::Error("boom".into())), "boom");
            assert_eq!(mode_description(intent, None, "src", "tgt"), "");
        }
        assert_eq!(
            describe(DialogIntent::Transfer, SyncMode::TargetOnly),
            "fast-forward src to tgt"
        );
        assert_eq!(
            describe(DialogIntent::Close, SyncMode::TargetOnly),
            "tgt already contains src \u{2014} nothing to merge"
        );
    }

    #[test]
    fn the_accept_key_is_red_only_for_abandon() {
        for op in [
            Operation::Detach,
            Operation::AdaptiveClose,
            Operation::Merge,
        ] {
            assert_eq!(accept_key(Some(op), true).role, KeyRole::Proceed, "{op:?}");
        }
        let abandon = accept_key(Some(Operation::Abandon), true);
        assert_eq!(abandon.role, KeyRole::Destroy);
        assert!(abandon.available);
        assert!(!accept_key(None, false).available);
    }

    #[test]
    fn close_footer_is_red_only_for_abandon() {
        let env = ji_test_support::TestEnv::new();
        let (root, linked) = crate::workspace_link::test_support::repo_tree(env.path(), 1);
        let ctx = RepoContext::anchor_between_with_env(
            &linked[0],
            &root,
            crate::jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let mut dialog = CloseDialog::new(
            "ws0".into(),
            linked[0].clone(),
            vec![RevisionInfo {
                change_id: "abcdefghijkl".into(),
                description: "work".into(),
            }],
            vec![],
            DialogIntent::Close,
            vec![],
            0,
            ctx,
            vec![],
            String::new(),
            "repo".into(),
        );
        // The toggles that are red themselves leave the accept key green.
        dialog.delete_files = true;
        dialog.bookmark_action = BookmarkAction::Delete;
        let ops = dialog.all_operations();
        let abandon = ops
            .iter()
            .position(|op| *op == Operation::Abandon)
            .expect("Close offers Abandon");
        let other = ops
            .iter()
            .position(|op| *op != Operation::Abandon)
            .expect("Close offers another method");
        dialog.selected_index = other;
        let footer = dialog.footer();
        assert_eq!(footer.text(), "  y/Enter  accept   c  copy   Esc  cancel");
        assert_eq!(footer.main().role, KeyRole::Proceed);
        dialog.selected_index = abandon;
        assert_eq!(dialog.footer().main().role, KeyRole::Destroy);
    }

    #[test]
    fn preview_describes_steps_with_unportable_workspace_names() {
        let mut dialog = CloseDialog::new(
            r"one\two".into(),
            "/repo/ws".into(),
            vec![],
            vec![],
            DialogIntent::Close,
            vec![],
            0,
            RepoContext::for_test("/repo".into()),
            vec![],
            String::new(),
            "repo".into(),
        );
        dialog.close_info = Some(SyncModeInfo {
            mode: SyncMode::Diverged,
            src_effective_head: "kk".into(),
            tgt_effective_head: "ll".into(),
            src_actual_head: "kk".into(),
            tgt_actual_head: "ll".into(),
            src_actual_commit: String::new(),
            tgt_actual_commit: String::new(),
            src_trivial_id: None,
            tgt_trivial_id: None,
            src_trivial_ids: vec![],
            tgt_trivial_ids: vec![],
            lca: "mm".into(),
            op_head: OpHeadId::parse(&"a".repeat(128)).unwrap(),
        });
        for name in [r"one\two", "line\nbreak"] {
            dialog.workspace_name = name.to_string();
            let lines = dialog.planned_commands(Operation::MergeClose);
            let text = super::super::cmd_spans::lines_to_plain(&lines);
            assert!(text.contains("merge") && !text.contains("jj "), "{text}");
            assert!(lines.iter().all(|line| !line.to_string().contains('\n')));
        }
    }

    #[test]
    fn close_repair_commands_quote_the_names() {
        let mut dialog = CloseDialog::new(
            "-two words".into(),
            "/repo/ws".into(),
            vec![],
            vec![],
            DialogIntent::Close,
            vec![],
            0,
            RepoContext::for_test("/repo".into()),
            vec!["a$b".into()],
            String::new(),
            "repo".into(),
        );
        dialog.bookmark_action = BookmarkAction::Delete;
        let lines: Vec<_> = dialog
            .planned_commands(Operation::Detach)
            .iter()
            .map(ToString::to_string)
            .collect();
        for command in [
            "jj workspace forget -- '-two words'",
            r#"jj bookmark delete -- 'exact:"a$b"'"#,
        ] {
            assert!(lines.iter().any(|line| line == command), "{lines:?}");
        }
    }

    /// With K and P in the chain and P another workspace's, Abandon names only
    /// K, while Detach still shows the whole chain. With nothing to abandon it
    /// stays available, because it still forgets the workspace.
    #[test]
    fn abandon_previews_only_what_it_abandons() {
        let env = ji_test_support::TestEnv::new();
        let (root, linked) = crate::workspace_link::test_support::repo_tree(env.path(), 1);
        let ctx = RepoContext::anchor_between_with_env(
            &linked[0],
            &root,
            crate::jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let kid = RevisionInfo {
            change_id: "kkkkkkkkkkkk".into(),
            description: "kid work".into(),
        };
        let parent = RevisionInfo {
            change_id: "pppppppppppp".into(),
            description: "parent work".into(),
        };
        let mut dialog = CloseDialog::new(
            "ws0".into(),
            linked[0].clone(),
            vec![kid.clone(), parent],
            vec![kid],
            DialogIntent::Close,
            vec![],
            0,
            ctx,
            vec![],
            String::new(),
            "repo".into(),
        );
        let abandon_command = |dialog: &CloseDialog| {
            dialog
                .planned_commands(Operation::Abandon)
                .iter()
                .map(ToString::to_string)
                .find(|line| line.starts_with("jj abandon"))
        };
        let shows = |rows: &[String], text: &str| rows.iter().any(|row| row.contains(text));

        dialog.jump_to(Operation::Detach);
        let rows = drawn(&dialog);
        assert!(
            shows(&rows, "kid work") && shows(&rows, "parent work"),
            "{rows:#?}"
        );

        dialog.jump_to(Operation::Abandon);
        assert_eq!(dialog.selected_op(), Some(Operation::Abandon));
        assert_eq!(
            abandon_command(&dialog).as_deref(),
            Some("jj abandon kkkkkkkkkkkk")
        );
        let rows = drawn(&dialog);
        assert!(
            shows(&rows, "kid work") && !shows(&rows, "parent work"),
            "{rows:#?}"
        );
        assert!(
            shows(&rows, "delete revisions no other workspace uses"),
            "{rows:#?}"
        );

        dialog.abandon_revisions.clear();
        dialog.revisions.clear();
        dialog.jump_to(Operation::Detach);
        dialog.jump_to(Operation::Abandon);
        assert_eq!(dialog.selected_op(), Some(Operation::Abandon));
        assert_eq!(abandon_command(&dialog), None);
        let rows = drawn(&dialog);
        assert!(shows(&rows, "(no revisions to abandon)"), "{rows:#?}");
    }

    /// P is `parent`'s, with a loose child that makes `P..K2` branch. K1 and K2
    /// are `kid`'s own and linear.
    #[test]
    fn squash_previews_and_offers_only_the_sources_own_commits() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["describe", "--message", "base"]);
        let kid = env.path().join("kid");
        env.jj(
            &root,
            &["workspace", "add", "--name", "kid", kid.to_str().unwrap()],
        );
        let commit = |file: &str, message: &str| {
            std::fs::write(kid.join(file), file).unwrap();
            env.jj(&kid, &["describe", "--message", message]);
            change(&env, &kid, "@")
        };
        env.jj(&kid, &["new", "default@"]);
        let p = commit("p", "P");
        env.jj(&kid, &["new", &p]);
        commit("loose", "loose");
        env.jj(&kid, &["new", &p]);
        let k1 = commit("k1", "K1");
        env.jj(&kid, &["new", &k1]);
        let k2 = commit("k2", "K2");
        env.jj(&root, &["new", "--message", "default work"]);

        let root = std::fs::canonicalize(root).unwrap();
        let recorder = env.jj_recorder();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            crate::jujutsu::JjEnv::exact(recorder.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let mut dialog = CloseDialog::new(
            "kid".into(),
            kid,
            vec![],
            vec![],
            DialogIntent::Close,
            vec![TargetWorkspace {
                name: "default".into(),
                path: root.clone(),
                change_id: change(&env, &root, "default@"),
            }],
            0,
            ctx,
            vec![],
            String::new(),
            "repo".into(),
        );
        assert!(
            !dialog
                .available_operations()
                .contains(&Operation::SquashClose),
            "without `parent`, P is the source's own, and its loose child counts"
        );

        let parent = env.path().join("parent");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--name",
                "parent",
                "--revision",
                &p,
                parent.to_str().unwrap(),
            ],
        );
        dialog.recompute_close_mode();

        assert!(
            dialog
                .available_operations()
                .contains(&Operation::SquashClose)
        );
        assert!(dialog.notice.is_empty(), "{:?}", dialog.notice);
        for operation in [Operation::SquashClose, Operation::Squash] {
            let commands: Vec<String> = dialog
                .planned_commands(operation)
                .iter()
                .map(ToString::to_string)
                .collect();
            let (k1, k2) = (dialog.shortest(&k1), dialog.shortest(&k2));
            let squash = format!("jj squash --into {k1} --from '{k2} | {k1}' -m ");
            assert!(
                commands.iter().any(|line| line.starts_with(&squash)),
                "{squash}: {commands:#?}"
            );
            assert!(
                commands
                    .iter()
                    .any(|line| line.contains(&format!("jj new {k1} "))),
                "{commands:#?}"
            );
        }

        // A failed read withdraws squash and says so.
        let query =
            format!("(children(({k2} | {k1}) ~ heads({k2} | {k1})) ~ ({k2} | {k1})) ~ empty()");
        let linearity = &["--revision", &query[..]];
        for (needle, status, stdout, stderr, expected) in [
            (
                &["workspace", "list"][..],
                1,
                "",
                "Error: fixture read failed\n",
                "fixture read failed",
            ),
            (
                linearity,
                1,
                "",
                "Error: fixture read failed\n",
                "fixture read failed",
            ),
            (linearity, 0, "garbage\n", "", "effective linearity"),
        ] {
            recorder.respond_once(needle, 0, status, stdout, stderr);
            dialog.notice.clear();
            dialog.recompute_close_mode();
            assert!(
                !dialog
                    .available_operations()
                    .contains(&Operation::SquashClose)
            );
            assert!(
                matches!(&dialog.notice[..], [notice]
                    if notice.starts_with("could not check whether squash is possible")
                        && notice.contains(expected)),
                "{:?}",
                dialog.notice
            );
        }

        // With every commit in use there is nothing to offer, and no failure.
        env.jj(&parent, &["new", &k2]);
        dialog.notice.clear();
        dialog.recompute_close_mode();
        assert!(
            !dialog
                .available_operations()
                .contains(&Operation::SquashClose)
        );
        assert!(dialog.notice.is_empty(), "{:?}", dialog.notice);
    }

    /// The change id of `revset`, read in `cwd`.
    fn change(env: &ji_test_support::TestEnv, cwd: &std::path::Path, revset: &str) -> String {
        env.jj(
            cwd,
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
