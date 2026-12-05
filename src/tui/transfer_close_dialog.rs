use super::dialog_common::{
    self, DialogLayout, Footer, FooterKey, SyncMode, SyncModeInfo, TargetWorkspace,
};
use super::dialog_info::Diagram;
use crate::commands::BookmarkPlan;
pub(crate) use crate::commands::types::{BookmarkAction, DialogIntent, Operation};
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
    pub revisions: Vec<RevisionInfo>,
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
    /// Cached result of `is_effectively_linear`; recomputed when target cycles.
    squashable: bool,
    /// Resolved change ID of the squash target (set when squashable is true).
    squash_target: Option<String>,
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
            squashable: false,
            squash_target: None,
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
        self.squashable = self
            .close_info
            .as_ref()
            .map(|info| {
                graph::is_effectively_linear(&self.ctx, &info.lca, &info.src_effective_head)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        self.squash_target = if self.squashable {
            self.close_info.as_ref().and_then(|info| {
                // Same derivation planning and execution use, so the preview's
                // squash target and the revision squashed into cannot differ.
                jj_utils::resolve_squash_root(&self.ctx, &info.lca, &info.src_effective_head).ok()
            })
        } else {
            None
        };
        self.recompute_shortest_ids();
        self.ensure_bookmark_plan();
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
        for r in &self.revisions {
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
        if let Some(id) = &self.squash_target {
            ids.push(id);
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
            ops.push(Operation::Detach);
            if !self.revisions.is_empty() {
                ops.push(Operation::Abandon);
            }
        }
        ops
    }

    /// Whether the source's unique chain is effectively linear (squashable).
    /// Cached; recomputed in `recompute_close_mode()`.
    fn is_squashable(&self) -> bool {
        self.squashable
    }

    /// Merge/sync operations available for the current state.
    ///
    /// `Operation::MergeAbandonOld` ("merge (old)") is deliberately not offered:
    /// it is disabled at both entry points (here and the CLI `TransferMethod`
    /// value enum), leaving its execution path intact but unreachable.
    fn available_operations(&self) -> Vec<Operation> {
        let mode = self.close_info.as_ref().map(|i| &i.mode);
        let squashable = || self.is_squashable();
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
            Operation::Abandon => vec![s(" delete all revisions")],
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
        use super::cmd_spans::{lit, quoted_msg, rev};

        let name = &self.workspace_name;
        let escaped_name = name.replace('\'', "'\\''");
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

        // Helper: "jj workspace forget '<name>'"
        let forget_cmd = || Line::from(vec![lit(&format!("jj workspace forget '{escaped_name}'"))]);

        match operation {
            Operation::Merge => {
                if let Some(info) = &self.close_info {
                    let src_eff = self.shortest(&info.src_effective_head);
                    let tgt_eff = self.shortest(&info.tgt_effective_head);
                    let detail = format!("{name}@{src_eff} + {target_name}@{tgt_eff}");
                    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));
                    let step_msg = jj_utils::make_desc(jj_utils::Op::Step, None);

                    cmds.push(Line::from(vec![
                        lit(&format!("[{name}] jj new ")),
                        rev(src_eff),
                        lit(" "),
                        rev(tgt_eff),
                        lit(" -m "),
                        quoted_msg(&merge_msg),
                    ]));
                    cmds.push(Line::from(vec![
                        lit(&format!("[{name}] jj new -m ")),
                        quoted_msg(&step_msg),
                    ]));
                    cmds.push(Line::from(vec![
                        lit(&format!("[{target_name}] jj new <merge> -m ")),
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
                        lit(&format!("[{target_name}] jj new ")),
                        rev(src_eff),
                        lit(" -m "),
                        quoted_msg(&ff_msg),
                    ]));
                    if info.src_trivial_id.is_none() {
                        cmds.push(Line::from(vec![
                            lit(&format!("[{name}] jj new -m ")),
                            quoted_msg(&step_msg),
                        ]));
                    }
                    if let Some(id) = &info.tgt_trivial_id {
                        cmds.push(Line::from(vec![
                            lit(&format!("[{target_name}] jj abandon ")),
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
                        lit(&format!("[{name}] jj new ")),
                        rev(tgt_eff),
                        lit(" -m "),
                        quoted_msg(&ff_msg),
                    ]));
                    if info.tgt_trivial_id.is_none() {
                        cmds.push(Line::from(vec![
                            lit(&format!("[{target_name}] jj new -m ")),
                            quoted_msg(&step_msg),
                        ]));
                    }
                    if let Some(id) = &info.src_trivial_id {
                        cmds.push(Line::from(vec![
                            lit(&format!("[{name}] jj abandon ")),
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
                        lit(&format!("[{name}] jj new <merge> -m ")),
                        quoted_msg(&step_msg),
                    ]));
                    cmds.push(Line::from(vec![
                        lit(&format!("[{target_name}] jj new <merge> -m ")),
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
                            lit(&format!("[{target_name}] jj new -m ")),
                            quoted_msg(&step_msg),
                        ]));
                    }
                }
            }
            Operation::Squash => {
                if let Some(info) = &self.close_info {
                    let src_eff = self.shortest(&info.src_effective_head);
                    let tgt_eff = self.shortest(&info.tgt_effective_head);
                    let lca = self.shortest(&info.lca);
                    let sq_tgt = self
                        .squash_target
                        .as_deref()
                        .map(|id| self.shortest(id).to_string())
                        .unwrap_or_else(|| format!("roots({lca}..{src_eff})"));
                    let detail = format!("{name}@{src_eff} + {target_name}@{tgt_eff}");
                    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));
                    let step_msg = jj_utils::make_desc(jj_utils::Op::Step, None);

                    cmds.push(Line::from(vec![
                        lit("jj squash --from "),
                        rev(&format!("{lca}..{src_eff}")),
                        lit(" --into "),
                        rev(&sq_tgt),
                        lit(" -m "),
                        quoted_msg(&jj_utils::make_desc(jj_utils::Op::Squash, Some("..."))),
                    ]));
                    cmds.push(Line::from(vec![
                        lit(&format!("[{name}] jj new ")),
                        rev(&sq_tgt),
                        lit(" "),
                        rev(tgt_eff),
                        lit(" -m "),
                        quoted_msg(&merge_msg),
                    ]));
                    cmds.push(Line::from(vec![
                        lit(&format!("[{name}] jj new -m ")),
                        quoted_msg(&step_msg),
                    ]));
                    cmds.push(Line::from(vec![
                        lit(&format!("[{target_name}] jj new <merge> -m ")),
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
                if let Some(info) = &self.close_info {
                    let src_eff = self.shortest(&info.src_effective_head);
                    let tgt_eff = self.shortest(&info.tgt_effective_head);
                    let lca = self.shortest(&info.lca);
                    let sq_tgt = self
                        .squash_target
                        .as_deref()
                        .map(|id| self.shortest(id).to_string())
                        .unwrap_or_else(|| format!("roots({lca}..{src_eff})"));
                    let detail = format!("{name}@{src_eff} + {target_name}@{tgt_eff}");
                    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));

                    cmds.push(forget_cmd());
                    cmds.push(Line::from(vec![
                        lit("jj squash --from "),
                        rev(&format!("{lca}..{src_eff}")),
                        lit(" --into "),
                        rev(&sq_tgt),
                        lit(" -m "),
                        quoted_msg(&jj_utils::make_desc(jj_utils::Op::Squash, Some("..."))),
                    ]));
                    cmds.push(Line::from(vec![
                        lit("jj new "),
                        rev(&sq_tgt),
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
                        lit(&format!("[{target_name}] jj edit ")),
                        rev(src_eff),
                    ]));
                    if let Some(id) = &info.tgt_trivial_id {
                        cmds.push(Line::from(vec![
                            lit(&format!("[{target_name}] jj abandon ")),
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
                if !self.revisions.is_empty() {
                    let mut spans = vec![lit("jj abandon ")];
                    for (i, r) in self.revisions.iter().enumerate() {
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
                        cmds.push(Line::from(vec![
                            lit("jj bookmark set --revision "),
                            rev(target_id),
                            lit(&format!(" -- {bm}")),
                        ]));
                    }
                }
                BookmarkAction::Delete => {
                    for bm in &self.bookmarks {
                        cmds.push(Line::from(vec![lit(&format!(
                            "jj bookmark delete -- {bm}"
                        ))]));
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
        // Reserve space for: help box (3) + command lines + info
        let cmd_lines = cmds.len() as u16;
        let info = all_ops.get(self.selected_index).and_then(|op| {
            let cm = self.close_info.as_ref().map(|i| &i.mode);
            Self::op_diagram(*op, cm).map(|d| d.info())
        });
        let bottom_h = dialog_common::bottom_section_height(cmd_lines, info.as_ref(), inner.width);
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

        // Revision list
        if self.revisions.is_empty() {
            layout.draw_line(
                frame,
                &[Span::styled(
                    "  (no unique revisions)",
                    Style::default().dim(),
                )],
            );
        } else {
            let max_revs = top_h.saturating_sub(12) as usize;
            for (i, rev) in self.revisions.iter().take(max_revs).enumerate() {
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
            if self.revisions.len() > max_revs {
                layout.draw_line(
                    frame,
                    &[Span::styled(
                        format!("  ... and {} more", self.revisions.len() - max_revs),
                        Style::default().dim(),
                    )],
                );
            }
        }

        layout.skip(1);

        // Target workspace
        if let Some(target) = self.selected_target() {
            layout.draw_target_row(frame, target, self.targets.len() > 1, None);
        }

        layout.skip(1);

        // Mode description
        {
            let target_name = self
                .selected_target()
                .map(|t| t.name.as_str())
                .unwrap_or("default");
            let mode_desc = match self.close_info.as_ref().map(|i| &i.mode) {
                Some(SyncMode::InSync) => "already in sync \u{2014} nothing to merge".to_string(),
                Some(SyncMode::SourceOnly) => {
                    format!("fast-forward {target_name} to {}", self.workspace_name)
                }
                Some(SyncMode::TargetOnly) => {
                    format!("fast-forward {} to {target_name}", self.workspace_name)
                }
                Some(SyncMode::Diverged) => {
                    format!("merge {} and {target_name}", self.workspace_name)
                }
                Some(SyncMode::Error(msg)) => msg.clone(),
                None => String::new(),
            };
            if !mode_desc.is_empty() {
                layout.draw_line(
                    frame,
                    &[Span::styled(
                        format!("  {mode_desc}"),
                        Style::default().dim(),
                    )],
                );
                layout.skip(1);
            }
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
                // Visual gap before disposal operations and after adaptive
                if *op == Operation::Detach
                    || (i > 0
                        && matches!(
                            all_ops[i - 1],
                            Operation::AdaptiveMerge | Operation::AdaptiveClose
                        ))
                {
                    layout.skip(1);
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

        layout.gap();

        if self.intent == DialogIntent::Close && !self.bookmarks.is_empty() {
            let (label, style) = match self.bookmark_action {
                BookmarkAction::NoAction => ("bookmarks [no action]", Style::default().dim()),
                BookmarkAction::Advance => ("bookmarks [advance]", Style::default().bold()),
                BookmarkAction::Delete => {
                    ("bookmarks [delete]", Style::default().fg(Color::Red).bold())
                }
            };
            layout.draw_toggle(frame, "b", label, style);
            for bm in &self.bookmarks {
                layout.draw_line(
                    frame,
                    &[Span::styled(
                        format!("       {bm}"),
                        Style::default().fg(Color::DarkGray),
                    )],
                );
            }
        }

        if self.intent == DialogIntent::Close {
            let (label, style) = if self.delete_files {
                ("delete files [on]", Style::default().fg(Color::Red).bold())
            } else {
                ("delete files [off]", Style::default().fg(Color::White))
            };
            layout.draw_toggle(frame, "k", label, style);
        }

        layout.gap();

        layout.draw_help_box(frame, &self.footer());

        // --- BOTTOM: command preview + info diagram ---
        dialog_common::draw_command_preview(frame, inner, layout.y_offset(), &cmds, info.as_ref());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dialog_common::KeyRole;
    use ratatui::backend::TestBackend;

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
            DialogIntent::Close,
            vec![],
            0,
            ctx,
            vec![],
            String::new(),
            "repo".into(),
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 40)).unwrap();
        terminal
            .draw(|frame| dialog.draw(frame, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect();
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
        // Abandon is offered only for a source with revisions of its own.
        let mut dialog = CloseDialog::new(
            "ws0".into(),
            linked[0].clone(),
            vec![RevisionInfo {
                change_id: "abcdefghijkl".into(),
                description: "work".into(),
            }],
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
}
