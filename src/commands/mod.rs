pub mod close;
pub mod create;
pub mod create_unwind;
pub mod creation_target;
pub mod removal;
pub mod repo_lock;
pub mod switch;
pub mod sync;
pub mod transfer;
pub mod types;

use crate::mutation_rev::MutationRev;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

use crate::approvals::{render_line, render_path};
use crate::jujutsu::WorkspaceRoot;
use crate::workspace_link::{self, AssessedWorkspace, RepoContext, WorkspaceIssue};
use crate::{finder_xattrs, jj_utils, jujutsu};
use types::{Operation, SyncMode, SyncModeInfo};

// ---------------------------------------------------------------------------
// Sync mode detection
// ---------------------------------------------------------------------------

/// Detect the sync state between source and target workspaces.
///
/// Resolves head info for both workspaces, computes the LCA, and
/// determines the sync mode. Captures the current op head for later
/// validation.
///
/// Fails only if the op head cannot be read. Every other failure is a mode of
/// the result (`SyncMode::Error`), and disposal operations execute against an
/// Error-mode info. The op head is the baseline the result is later validated
/// against, so an info without one must not be built.
pub fn detect_sync_mode(ctx: &RepoContext, src_name: &str, tgt_name: &str) -> Result<SyncModeInfo> {
    // Capture the op head before the queries: the stored op head must be
    // <= the data's freshness, never >=. A mutation landing mid-detection
    // then makes the stored op head stale, so the next freshness check
    // re-detects instead of wrongly treating mixed old/new facts as current.
    let op_head = jujutsu::require_single_op_head(ctx)?;

    // Error infos carry the real op head too: disposal ops (detach/abandon)
    // legitimately execute with Error-mode info and still need freshness
    // validation against it.
    let err = |msg: String| SyncModeInfo {
        mode: SyncMode::Error(msg),
        src_effective_head: String::new(),
        tgt_effective_head: String::new(),
        src_actual_head: String::new(),
        tgt_actual_head: String::new(),
        src_actual_commit: String::new(),
        tgt_actual_commit: String::new(),
        src_trivial_id: None,
        tgt_trivial_id: None,
        src_trivial_ids: Vec::new(),
        tgt_trivial_ids: Vec::new(),
        lca: String::new(),
        op_head: op_head.clone(),
    };

    let src_info = match jj_utils::resolve_workspace_head_info(ctx, src_name) {
        Ok(info) if !info.effective_head.is_empty() => info,
        Ok(_) => return Ok(err(format!("empty head for {src_name}"))),
        Err(e) => return Ok(err(format!("{src_name}: {e:#}"))),
    };
    let tgt_info = match jj_utils::resolve_workspace_head_info(ctx, tgt_name) {
        Ok(info) if !info.effective_head.is_empty() => info,
        Ok(_) => return Ok(err(format!("empty head for {tgt_name}"))),
        Err(e) => return Ok(err(format!("{tgt_name}: {e:#}"))),
    };
    let lca = match jujutsu::last_common_ancestor(
        ctx,
        &src_info.effective_head,
        &tgt_info.effective_head,
    ) {
        Ok(m) if !m.is_empty() => m,
        Ok(_) => return Ok(err("no common ancestor".into())),
        Err(e) => return Ok(err(format!("lca: {e:#}"))),
    };

    let mode = SyncMode::from_heads(
        src_info.effective_head == lca,
        tgt_info.effective_head == lca,
    );

    Ok(SyncModeInfo {
        mode,
        src_effective_head: src_info.effective_head,
        tgt_effective_head: tgt_info.effective_head,
        src_actual_head: src_info.actual_head,
        tgt_actual_head: tgt_info.actual_head,
        src_actual_commit: src_info.actual_commit,
        tgt_actual_commit: tgt_info.actual_commit,
        src_trivial_id: src_info.trivial_id,
        tgt_trivial_id: tgt_info.trivial_id,
        src_trivial_ids: src_info.trivial_ids,
        tgt_trivial_ids: tgt_info.trivial_ids,
        lca,
        op_head,
    })
}

// ---------------------------------------------------------------------------
// Freshness primitives
// ---------------------------------------------------------------------------

/// Anchor this process on a repository: the production entry point.
///
/// Every CLI and TUI command that needs a [`RepoContext`] routes through here
/// rather than calling `RepoContext::discover()` directly, and the census
/// tripwire in `src/jujutsu.rs` pins that for all three constructor spellings.
/// The commands that reach no repository (`ji config shell …`, approval listing
/// and removal, shell completion) do not anchor and make no jj call. Anchoring
/// does two things:
///
/// 1. the repository is discovered and cross-checked (`RepoContext::discover`);
/// 2. `JI_LOG=1` logging is opened, because this is the first moment a
///    `<current workspace>/.ji` write can be proved safe.
///
/// One operation takes one anchor. A function that already holds a context
/// takes it as a parameter rather than calling a sibling that anchors;
/// anchoring twice would let a repoint between the two decide one operation
/// against two repositories. Pinned by `one_operation_takes_one_anchor`.
///
/// Test fixtures do not call this: they use
/// `RepoContext::discover_from_with_env`, which takes an explicit current
/// workspace (a test must not depend on the process working directory) and an
/// explicit subprocess environment.
pub fn anchor() -> Result<RepoContext> {
    let ctx = RepoContext::discover()?;
    crate::subprocess_log::init_repo_relative(&ctx)?;
    // Machine reads drop the user layer, not the repo/default-workspace layers:
    // refuse before any read if those redefine a name ji relies on.
    crate::config_layers::refuse_shadowing_aliases(&ctx)?;
    Ok(ctx)
}

fn verify_workspace_name(ctx: &RepoContext, workspace: &AssessedWorkspace) -> Result<()> {
    let path = render_path(workspace.root());
    let on_disk = jujutsu::workspace_name_on_disk(ctx, workspace)
        .with_context(|| format!("could not tell which workspace is at {path}"))?;
    anyhow::ensure!(
        on_disk == workspace.name(),
        "refusing to use {path}: it is workspace {}, not {}. The directories may have been moved. Put them back and retry.",
        render_line(&on_disk),
        render_line(workspace.name()),
    );
    Ok(())
}

/// Snapshot the given required workspaces (involved-workspace freshness at the
/// gate / CLI entry). `snapshot_ws` is itself conditional: a clean working
/// copy creates no operation. Callers pass only workspaces the pending
/// operation consumes (close-detach/abandon: source only); "not
/// applicable" is expressed by omission, never by silent skipping.
///
/// Takes structured root state rather than `(&str, &Path)` pairs, because a
/// pair cannot carry the reason there is no path, and it takes the context
/// because a required workspace must be proved to be this repository's before
/// ji runs a command inside it. Every failure is fatal: a required workspace
/// that cannot be snapshotted could leave the plan blind to pending edits.
pub fn snapshot_workspaces(
    ctx: &RepoContext,
    required: &[(&str, WorkspaceRoot<'_>)],
) -> Result<()> {
    let mut assessed = Vec::with_capacity(required.len());
    for (name, root) in required {
        match ctx.assess_workspace(name, *root)? {
            Ok(workspace) => assessed.push(workspace),
            Err(issue) => bail!("{}", involved_failure(name, &issue)),
        }
    }
    // Assess every supplied requirement before deduplicating: a repeated name
    // must not hide an unusable root or a different directory identity.
    let mut unique: Vec<AssessedWorkspace> = Vec::with_capacity(assessed.len());
    for workspace in assessed {
        if let Some(previous) = unique.iter().find(|w| w.name() == workspace.name()) {
            anyhow::ensure!(
                previous.identity().same_object(workspace.identity()),
                "required workspace {} has conflicting directory identities",
                render_line(workspace.name())
            );
        } else {
            unique.push(workspace);
        }
    }
    if required.is_empty() {
        return Ok(());
    }
    let entries = jujutsu::list_workspace_entries(ctx)?;
    // Select by the required list, never filter that list by what jj returned:
    // a missing required workspace is fatal, not "not applicable".
    let required_entries = unique
        .iter()
        .map(|workspace| {
            let name = workspace.name();
            entries
                .iter()
                .find(|entry| entry.name == name)
                .cloned()
                .with_context(|| {
                    format!(
                        "required workspace {} is no longer registered",
                        render_line(name)
                    )
                })
        })
        .collect::<Result<Vec<_>>>()?;
    // Two directories of this repository can have traded places. Prove
    // every involved name before snapshotting either directory.
    for workspace in &unique {
        verify_workspace_name(ctx, workspace)?;
    }
    let order = jujutsu::descendant_first_workspaces(ctx, &required_entries)
        .context("ordering workspaces for the entry snapshot")?;
    for i in order {
        snapshot_required(ctx, &unique[i], "")?;
    }
    Ok(())
}

/// Refusal to operate on a required workspace whose fail-loud snapshot found
/// a stale working copy. Kept typed so generic stale handlers preserve the
/// workspace-specific repair instructions.
#[derive(Debug)]
pub struct StaleInvolvedWorkspace {
    name: String,
    path: PathBuf,
    source: anyhow::Error,
}

impl std::fmt::Display for StaleInvolvedWorkspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "workspace {} at {} is stale. Run `jj workspace update-stale` in {} and then retry.",
            render_line(&self.name),
            render_path(&self.path),
            render_path(&self.path)
        )
    }
}

impl std::error::Error for StaleInvolvedWorkspace {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

impl StaleInvolvedWorkspace {
    pub(crate) fn new(name: &str, path: &Path, source: anyhow::Error) -> Self {
        Self {
            name: name.to_string(),
            path: path.to_path_buf(),
            source,
        }
    }

    /// Whether the stale workspace is the default one, the TUI's anchor.
    pub(crate) fn is_default(&self) -> bool {
        self.name == crate::jujutsu::ANCHOR_WORKSPACE
    }

    /// The repair starts its own row so narrow TUI panes keep the command
    /// visible, even when the workspace path or diagnosis needs truncating.
    pub(crate) fn tui_lines(&self) -> [String; 2] {
        [
            format!("workspace {} is stale", render_line(&self.name)),
            format!(
                "run `jj workspace update-stale` in {}, then retry",
                render_path(&self.path)
            ),
        ]
    }
}

/// Snapshot an involved workspace fail-loud, then classify a failure for repair.
fn snapshot_required(ctx: &RepoContext, workspace: &AssessedWorkspace, suffix: &str) -> Result<()> {
    let Err(err) = jujutsu::snapshot_ws(ctx, workspace) else {
        return Ok(());
    };
    let err = err.context(format!(
        "snapshotting workspace {}{suffix}",
        render_line(workspace.name())
    ));
    if workspace_link::is_identity_refusal(&err) {
        return Err(err);
    }
    // The live probe itself can snapshot: never run it before the
    // fail-loud snapshot. jj refuses stale copies until update-stale
    // (jj 0.48.0, `cli/src/cli_util.rs:3449-3469`).
    match jujutsu::is_workspace_stale(ctx, workspace) {
        // Keep the failure as the typed refusal's source, leaving surrounding
        // advisory contexts distinct and discoverable in the error chain.
        Ok(jujutsu::StaleProbe::Stale) => Err(StaleInvolvedWorkspace {
            name: workspace.name().to_owned(),
            path: workspace.root().to_owned(),
            source: err,
        }
        .into()),
        Ok(jujutsu::StaleProbe::Fresh | jujutsu::StaleProbe::Unknown) => Err(err),
        Err(classification) => Err(err.context(format!(
            "classifying the snapshot failure for workspace {}: {classification:#}",
            render_line(workspace.name())
        ))),
    }
}

/// The error for a workspace this operation *consumes* that is not usable as a
/// workspace of this repository. Fatal by design: unlike an uninvolved
/// workspace, this one's pending edits are an input to the operation.
fn involved_failure(name: &str, issue: &WorkspaceIssue) -> String {
    format!(
        "workspace {} is part of this operation, but {issue}. {} ji cannot capture its pending \
         edits, and will not operate on it in this state.",
        render_line(name),
        workspace_link::repair_advice(name, issue)
    )
}

/// A command result that carries user-facing warnings.
///
/// Lets [`attach_advisories`] handle both shapes: close and transfer return a
/// struct with a `warnings` field, while sync returns an enum.
pub trait Advisable {
    fn warnings_mut(&mut self) -> &mut Vec<String>;
}

impl Advisable for types::CloseTransferResult {
    fn warnings_mut(&mut self) -> &mut Vec<String> {
        &mut self.warnings
    }
}

impl Advisable for types::CreateResult {
    fn warnings_mut(&mut self) -> &mut Vec<String> {
        &mut self.warnings
    }
}

impl Advisable for crate::operations::SyncOutcome {
    fn warnings_mut(&mut self) -> &mut Vec<String> {
        match self {
            Self::AlreadyInSync { warnings, .. } | Self::Done { warnings, .. } => warnings,
        }
    }
}

/// Make protection-phase advisories survive whatever the command does next.
///
/// On success they are prepended, so they are not buried under per-operation
/// noise. On failure they become error context, the only channel that reaches
/// the user for every `?` in the command body: skipping itself is not an error,
/// and the TUI drains sync/close/transfer inside raw mode, where printing to
/// stderr would corrupt the display.
pub fn attach_advisories<T: Advisable>(outcome: Result<T>, advisories: Vec<String>) -> Result<T> {
    if advisories.is_empty() {
        return outcome;
    }
    match outcome {
        Ok(mut value) => {
            let warnings = value.warnings_mut();
            let mut merged = advisories;
            merged.append(warnings);
            *warnings = merged;
            Ok(value)
        }
        Err(err) => Err(err.context(advisories.join("\n"))),
    }
}

/// Export only ji's dispatched ignore-WC mutations, and only from a colocated
/// anchor. Taking the flag first ensures a failed export is reported once.
pub fn export_git_refs_if_colocated(ctx: &RepoContext) -> Result<Vec<String>> {
    if !ctx.take_iwc_mutation_dispatched() || !jujutsu::anchor_colocated(ctx)? {
        return Ok(Vec::new());
    }
    let advisories = crate::operations::LateAdvisories::default();
    advisories.jj_warnings(jujutsu::export_git_refs(ctx)?);
    Ok(advisories.into_inner())
}

/// A failed export warns on success and adds context to the original failure.
pub(crate) fn attach_git_export<T: Advisable>(ctx: &RepoContext, outcome: Result<T>) -> Result<T> {
    let warnings = export_git_refs_if_colocated(ctx)
        .unwrap_or_else(|e| vec![format!("could not export Git refs: {e:#}")]);
    attach_advisories(outcome, warnings)
}

/// A workspace the protection phase established it must not snapshot, kept with
/// the reason so the advisory can name the cause and the repair.
///
/// `root` is `None` exactly when jj gave no path to report.
pub struct SkippedWorkspace {
    pub name: String,
    pub root: Option<PathBuf>,
    pub issue: WorkspaceIssue,
}

impl SkippedWorkspace {
    /// The user-facing warning: the workspace, what is wrong, the repair, and
    /// always that pending edits there were not captured, so "skipped" does not
    /// read as "handled".
    pub fn advisory(&self) -> String {
        let name = render_line(&self.name);
        let at = match &self.root {
            Some(root) => format!(" at {}", render_path(root)),
            None => String::new(),
        };
        format!(
            "workspace {name}{at} was skipped by this operation's protection snapshot, because \
             {}. {} ji could NOT capture pending edits there: the files on disk are untouched, but \
             this operation may rewrite that workspace's revisions, so reconciling it afterwards \
             may need manual work.",
            self.issue,
            workspace_link::repair_advice(&self.name, &self.issue)
        )
    }
}

/// Plan-relevant equality of two `SyncModeInfo`: same mode discriminant, same
/// src/tgt effective + actual heads, same src/tgt trivial ids, same lca.
/// `op_head` is deliberately excluded: it is the staleness trigger, not the
/// plan.
///
/// This covers only the shape the plan was computed from. [`PlanGuard::drift`]
/// separately re-resolves the bookmark identities the plan resolved; both
/// checks are needed for the plan to still describe the repository.
pub fn plan_equivalent(a: &SyncModeInfo, b: &SyncModeInfo) -> bool {
    std::mem::discriminant(&a.mode) == std::mem::discriminant(&b.mode)
        && a.src_effective_head == b.src_effective_head
        && a.tgt_effective_head == b.tgt_effective_head
        && a.src_actual_head == b.src_actual_head
        && a.tgt_actual_head == b.tgt_actual_head
        && a.src_trivial_id == b.src_trivial_id
        && a.tgt_trivial_id == b.tgt_trivial_id
        && a.src_trivial_ids == b.src_trivial_ids
        && a.tgt_trivial_ids == b.tgt_trivial_ids
        && a.lca == b.lca
}

/// Outcome of an execute-time freshness check.
pub enum Freshness {
    /// Op head unchanged since the cached info was computed.
    Unchanged,
    /// Op head moved but the re-detected plan is identical; carries the fresh
    /// info (newer op head) so drain-time validation passes without rework.
    /// Only produced when `allow_equivalent` is set (sync). Boxed to keep the
    /// enum small (`clippy::large_enum_variant`).
    Equivalent(Box<SyncModeInfo>),
    /// The plan (possibly) changed; the caller must refresh its view and
    /// re-confirm with the user.
    Changed,
}

/// A frozen [`BookmarkPlan`] and the inputs a freshness gate needs to re-prove
/// it.
///
/// Passed to the gates that *forgive* operation-head movement. `SyncModeInfo`
/// equivalence cannot stand in for this: a bookmark can move externally from
/// `X` to `Y` with both differing from destination `D`, leaving every head,
/// trivial id and lca identical.
#[derive(Clone, Copy)]
pub struct PlanGuard<'a> {
    pub plan: &'a BookmarkPlan,
    pub workspace_path_template: &'a str,
    pub repo_name: &'a str,
}

impl PlanGuard<'_> {
    /// Re-prove the frozen plan's inputs against the live repository.
    ///
    /// `None` when they still hold. `Some(reason)` when the plan must not
    /// execute. Everything doubtful refuses, because the alternative is
    /// placing a bookmark the preview did not describe:
    ///
    /// - a workspace's singular bookmark resolves differently than at planning
    ///   (moved to another name, appeared, or vanished);
    /// - re-resolution fails at all (a jj failure, or a bookmark that has since
    ///   become conflicted or ambiguous);
    /// - a recorded destination no longer names exactly one visible commit,
    ///   which is the destination-divergence case `plan_equivalent` cannot see.
    ///
    /// The caller turns this into `Changed` (refresh and re-confirm) or a bail,
    /// per its own gate policy.
    fn drift(&self, ctx: &RepoContext) -> Option<String> {
        for entry in &self.plan.fingerprint.identities {
            let live = resolve_bookmark_identity(
                ctx,
                self.workspace_path_template,
                self.repo_name,
                &entry.workspace,
            );
            match live {
                Ok(identity) if identity == entry.identity => {}
                Ok(_) => {
                    return Some(format!(
                        "the singular bookmark for workspace {} resolves differently \
                         than when this operation was planned",
                        entry.workspace
                    ));
                }
                Err(e) => {
                    return Some(format!(
                        "could not re-check the singular bookmark for workspace {}: {e:#}",
                        entry.workspace
                    ));
                }
            }
        }
        for id in &self.plan.fingerprint.destinations {
            if let Err(e) = verify_destination_is_singular(ctx, id) {
                return Some(format!("{e:#}"));
            }
        }
        None
    }
}

/// Conditionally snapshot the required workspaces, then decide whether `info`
/// still describes reality.
///
/// `required` lists exactly the workspaces the pending operation consumes
/// (sync/transfer: src+tgt; close-detach/abandon: src only). Re-detection
/// always uses both names. `allow_equivalent` is true for sync, where
/// `SyncModeInfo` is the complete executable plan; false for close/transfer,
/// whose plan also spans revisions/targets/bookmarks, so for them any op-head
/// movement returns `Changed`. Probe/snapshot failure returns `Err` (blocks
/// execution; the caller surfaces it).
///
/// `guard` re-proves a frozen bookmark plan, and is consulted only on the
/// lenient path, where op-head movement is about to be forgiven. When the op
/// head has not moved, no operation has run, so no bookmark can have moved.
pub fn check_freshness(
    ctx: &RepoContext,
    info: &SyncModeInfo,
    src_name: &str,
    tgt_name: &str,
    required: &[(&str, WorkspaceRoot<'_>)],
    allow_equivalent: bool,
    guard: Option<PlanGuard<'_>>,
) -> Result<Freshness> {
    snapshot_workspaces(ctx, required)?;
    // A failed read is an error, not "unchanged".
    let current_op = jujutsu::require_single_op_head(ctx)?;
    if current_op == info.op_head {
        return Ok(Freshness::Unchanged);
    }
    if !allow_equivalent {
        return Ok(Freshness::Changed);
    }
    let fresh = detect_sync_mode(ctx, src_name, tgt_name)?;
    if !plan_equivalent(info, &fresh) {
        return Ok(Freshness::Changed);
    }
    if let Some(guard) = guard
        && guard.drift(ctx).is_some()
    {
        return Ok(Freshness::Changed);
    }
    Ok(Freshness::Equivalent(Box::new(fresh)))
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// Validate that cached head info is still current. Last check before
/// execution; there is no later gate to self-heal.
///
/// If the repo's op head hasn't changed, returns the cached info (the only
/// success path in strict mode). On movement:
///
/// - `allow_equivalent == false` (close/transfer, all methods including
///   Detach/Abandon): bail. Their executable plan spans revisions, bookmarks,
///   and target entries beyond `SyncModeInfo`; semantic identity is not
///   provable here, so silently executing is not acceptable. Normal flows
///   never hit this: the TUI gate / CLI entry snapshot ran moments earlier.
/// - `allow_equivalent == true` (sync): re-detect with stable detection
///   (re-read the op head after detection and retry once if the repo moved
///   *during* it), then return the fresh info iff `plan_equivalent`.
///
/// Callers use the returned info's heads and lca, so a recomputed plan never
/// executes against a stale lca.
pub fn validate_head_info(
    ctx: &RepoContext,
    info: &SyncModeInfo,
    src_name: &str,
    tgt_name: &str,
    allow_equivalent: bool,
    guard: Option<PlanGuard<'_>>,
) -> Result<SyncModeInfo> {
    let current_op = jujutsu::require_single_op_head(ctx)?;
    if current_op == info.op_head {
        return Ok(info.clone());
    }
    if !allow_equivalent {
        bail!("repo changed, please retry");
    }
    // Op head moved: re-detect with a stable detection window.
    let fresh = stable_detect_sync_mode(ctx, src_name, tgt_name)?;
    if let SyncMode::Error(e) = &fresh.mode {
        bail!("repo changed externally, please retry ({e})");
    }
    if !plan_equivalent(info, &fresh) {
        bail!("repo changed externally, please retry");
    }
    // Head equivalence says nothing about bookmark state, so the frozen plan
    // is re-proven before its movement is forgiven.
    if let Some(guard) = guard
        && let Some(reason) = guard.drift(ctx)
    {
        bail!("repo changed externally, please retry ({reason})");
    }
    Ok(fresh)
}

/// Detect sync mode requiring a stable detection window: re-read the op head
/// after detection and retry once if the repo moved *during* it (a fresh info
/// computed across a mutation mixes old/new facts). Bails if no stable window
/// is found in two attempts.
fn stable_detect_sync_mode(
    ctx: &RepoContext,
    src_name: &str,
    tgt_name: &str,
) -> Result<SyncModeInfo> {
    for _ in 0..2 {
        let fresh = detect_sync_mode(ctx, src_name, tgt_name)?;
        let after = jujutsu::require_single_op_head(ctx)?;
        if after == fresh.op_head {
            return Ok(fresh);
        }
    }
    bail!("repo changed externally, please retry");
}

// ---------------------------------------------------------------------------
// Execution-time freshness + protection (all workspaces, fail-loud)
// ---------------------------------------------------------------------------

/// Allow room for every workspace's snapshot and any separate Git exports
/// before the protection phase rechecks the plan.
const RECHECK_OP_SCAN_LIMIT: usize = 1000;

/// Output of [`prepare_execution_freshness`].
pub struct ExecutionFreshness {
    /// Armed by the operation after any remaining live queries and snapshots.
    pub recovery: crate::operations::Recovery,
    /// The plan to execute against. For plan-consuming methods this is the
    /// post-snapshot re-detection (verified `plan_equivalent` to the
    /// validated input); for disposal methods (Detach/Abandon) it is the
    /// validated input unchanged.
    pub info: SyncModeInfo,
    /// Every workspace established to be attached to this repository, as
    /// assessed handles. This is the sole list for all post-validation uses
    /// (post-op staleness scan, predicted-stale resolution, Finder-metadata
    /// capture and restore).
    ///
    /// Handles rather than paths because a bare path cannot carry the identity
    /// the later revalidations compare against. The set is captured once and
    /// reused, so the guarantee comes from the re-check at each use.
    pub ws_paths: Vec<AssessedWorkspace>,
    /// Workspaces skipped by the protection snapshot because they are
    /// jj-stale. This is the pre-op stale baseline for `post_op_stale`
    /// (no separate detection pass), and is excluded from auto-resolution.
    pub stale_skipped: Vec<String>,
    /// Workspaces skipped because they are positively established not to be
    /// usable workspaces of this repository. Each carries the reason; the
    /// command turns them into advisories that survive a later failure.
    pub skipped: Vec<SkippedWorkspace>,
    /// Pre-operation Finder-metadata/hard-link capture across `ws_paths`,
    /// taken after the broad protection snapshot (so the tracked list
    /// includes just-snapshotted files). The command restores from it after
    /// its materializations (see `finder_xattrs`).
    pub xattr_guard: finder_xattrs::XattrGuard,
}

/// The assessed handle for a workspace this operation consumes.
///
/// Involved workspaces are guaranteed to be here: the phase assesses each one
/// before the partition and fails with the specific cause if it is not attached,
/// and `check_involved_paths` aborts if the name resolved nowhere. An empty
/// lookup is therefore a bug. Names are unique across the entry set (the
/// workspace-list parser requires it), so the first match is the only match.
///
/// A free function over the slice rather than a method on
/// [`ExecutionFreshness`], because every caller moves `info` out of the struct
/// first and a `&self` method would then be unreachable.
pub fn involved_workspace<'a>(
    ws_paths: &'a [AssessedWorkspace],
    name: &str,
) -> Result<&'a AssessedWorkspace> {
    ws_paths
        .iter()
        .find(|workspace| workspace.name() == name)
        .with_context(|| {
            format!(
                "workspace {} was not among the workspaces this operation protected",
                render_line(name)
            )
        })
}

/// Execution-time freshness + protection phase. Runs after
/// `validate_head_info`, before the operation executes:
///
/// 1. fail-closed op-head sanity (empty / divergent baseline);
/// 2. fresh workspace re-list (never a caller-captured list);
/// 3. involved path check by name (and target change-id when a manual
///    bookmark Advance will execute against it); abort on mismatch before
///    any snapshot;
/// 4. broad snapshot, descendant-first, third-party first and the involved
///    src/tgt last: every existing, non-stale workspace's pending edits are
///    captured (fail-loud) before the rewrite can rebase them; jj-stale
///    third-party workspaces are skipped (their edits belong to the
///    update-stale workflow); a failed required (involved) snapshot aborts;
/// 5. recheck: only snapshots and Git exports may follow `validated`,
///    involved paths must still resolve, and (plan-consuming methods only)
///    a stable re-detection must be `plan_equivalent` to the validated plan.
///
/// `target_involved` is false for Detach/Abandon (their target is not
/// consumed). `plan_consuming` is false for Detach/Abandon, which
/// legitimately run on Error-mode info and rely on their own live source
/// validation instead of `plan_equivalent` (Error == Error compares only the
/// discriminant, so it is not a real plan check).
#[allow(clippy::too_many_arguments)]
pub fn prepare_execution_freshness(
    ctx: &RepoContext,
    validated: &SyncModeInfo,
    src_name: &str,
    src_path: &Path,
    tgt_name: &str,
    tgt_path: &Path,
    target_involved: bool,
    plan_consuming: bool,
    advance_target_change_id: Option<&str>,
    preserve_finder_xattrs: bool,
    guard: Option<PlanGuard<'_>>,
) -> Result<ExecutionFreshness> {
    // 0. Re-prove the anchored identity before the first repo-root jj call.
    // The phase never resolves its own.
    ctx.ensure_current()?;

    // 1. No baseline check is needed: `OpHeadId` cannot be built empty or
    // divergent, so `validated` names exactly one operation.

    // 2. Fresh re-list (one jj call).
    let entries = jujutsu::list_workspace_entries(ctx)?;

    // 2b. Every listed workspace's own config layer, before anything is
    // snapshotted or moved: reads inside a workspace load its layer.
    let roots: Vec<&Path> = entries
        .iter()
        .filter(|e| !e.path.as_os_str().is_empty())
        .map(|e| e.path.as_path())
        .collect();
    crate::config_layers::refuse_workspace_layer_shadowing(ctx.env(), &roots)?;
    // The repo and default-workspace layers too: a TUI session anchors once,
    // and a layer edited since then would reach this operation's reads.
    crate::config_layers::refuse_shadowing_aliases(ctx)?;

    // 3-4. Assess the involved workspaces first, and fail with the specific
    // cause: their pending edits are an input to the operation, so a skip is
    // never an option for them. A name that resolves nowhere is left to step 5,
    // which is what reports a relocated or vanished involved workspace.
    let mut involved_names: Vec<&str> = vec![src_name];
    if target_involved {
        involved_names.push(tgt_name);
    }
    for name in &involved_names {
        let Some(entry) = entries.iter().find(|e| &e.name == name) else {
            continue;
        };
        if let Err(issue) = ctx.assess_entry_as_workspace(entry)? {
            bail!("{}", involved_failure(name, &issue));
        }
    }

    // 5. Involved path check, run before any snapshot so we never snapshot a
    // stale captured path and then discover the name resolved elsewhere.
    check_involved_paths(
        &entries,
        src_name,
        src_path,
        target_involved.then_some((tgt_name, tgt_path)),
    )?;
    if let Some(expected) = advance_target_change_id {
        // A manual bookmark Advance executes against this change id; change
        // ids are snapshot-stable, so our own phase cannot invalidate it.
        let fresh_id = entries
            .iter()
            .find(|e| e.name == tgt_name)
            .map(|e| e.change_id.as_str());
        if fresh_id != Some(expected) {
            bail!("repo changed, please retry");
        }
    }

    // Steps 6-9 can skip a workspace and then fail on a later one, so the
    // advisories are attached to that failure rather than lost with it.
    let mut skipped: Vec<SkippedWorkspace> = Vec::new();
    let prepared = protect_and_recheck(
        ctx,
        entries,
        &mut skipped,
        &involved_names,
        validated,
        src_name,
        src_path,
        tgt_name,
        tgt_path,
        target_involved,
        plan_consuming,
        preserve_finder_xattrs,
        guard,
    );
    match prepared {
        Ok((info, ws_paths, stale_skipped, xattr_guard)) => Ok(ExecutionFreshness {
            recovery: crate::operations::Recovery::default(),
            info,
            ws_paths,
            stale_skipped,
            skipped,
            xattr_guard,
        }),
        Err(err) if skipped.is_empty() => Err(err),
        Err(err) => {
            let advisories: Vec<String> = skipped.iter().map(SkippedWorkspace::advisory).collect();
            Err(err.context(advisories.join("\n")))
        }
    }
}

/// Before undo or redo, make edits visible in the operation log. No source
/// or target is required, so a missing or stale workspace can be skipped.
pub(crate) fn snapshot_for_history(ctx: &RepoContext) -> Result<()> {
    let entries = jujutsu::list_workspace_entries(ctx)?;
    snapshot_attached(ctx, entries, &mut Vec::new(), &[])?;
    Ok(())
}

/// Steps 6-7 of protection, also used before a history restore.
fn snapshot_attached(
    ctx: &RepoContext,
    entries: Vec<jujutsu::WorkspaceEntry>,
    skipped: &mut Vec<SkippedWorkspace>,
    involved_names: &[&str],
) -> Result<(Vec<AssessedWorkspace>, Vec<String>)> {
    let involved = |name: &str| involved_names.contains(&name);

    // 6. Partition: attached workspaces are protected, positively unattached
    // ones are skipped with a reason, and anything indeterminate aborts inside
    // `assess_entry_as_workspace`. Directory existence is not attachment: a
    // detached directory must not block every operation in the repository.
    let mut attached: Vec<jujutsu::WorkspaceEntry> = Vec::new();
    let mut assessed: Vec<AssessedWorkspace> = Vec::new();
    for entry in entries {
        match ctx.assess_entry_as_workspace(&entry)? {
            Ok(workspace) => {
                assessed.push(workspace);
                attached.push(entry);
            }
            Err(issue) => {
                if involved(&entry.name) {
                    // Raced between step 3 and here.
                    bail!("{}", involved_failure(&entry.name, &issue));
                }
                let root = (!entry.path.as_os_str().is_empty()).then(|| entry.path.clone());
                skipped.push(SkippedWorkspace {
                    name: entry.name,
                    root,
                    issue,
                });
            }
        }
    }

    // 7. Broad snapshot. Descendant-first within each tier, third-party
    // tier first, involved src/tgt last: a dirty workspace's snapshot
    // amends its `@` and rebases (stales) descendants, so each descendant
    // is captured before any ancestor's snapshot can touch it. The
    // involved-last fail-loud snapshot doubles as the involved-staleness
    // guarantee: if an earlier third-party snapshot staled src/tgt, their
    // snapshot now fails and the operation aborts with repair guidance. A
    // retry alone cannot converge: the user must run `jj workspace update-stale`
    // in the stale workspace first.
    let order = if involved_names.is_empty() {
        jujutsu::history_snapshot_order(ctx, &attached)
            .context("ordering workspaces for undo or redo")?
    } else {
        jujutsu::descendant_first_workspaces(ctx, &attached)
            .context("ordering workspaces for the protection snapshot")?
    };

    let mut stale_skipped = Vec::new();
    // Third-party tier (optional): skip jj-stale, abort on any other failure.
    for &i in &order {
        let workspace = &assessed[i];
        if involved(workspace.name()) {
            continue;
        }
        // Re-assess immediately before acting. `snapshot_ws` re-establishes the
        // handle too; this call exists so an identity refusal aborts as itself
        // instead of reaching the stale classifier below. A race remains
        // between this check and jj starting.
        ctx.ensure_workspace(workspace)?;
        if let Err(err) = jujutsu::snapshot_ws(ctx, workspace) {
            // Classify only after the failure. A pre-check via the live
            // status probe would snapshot behind the fail-loud snapshot's
            // back. Stale edits are the update-stale workflow's to recover.
            // A classification that could not be made is not "not stale": the
            // snapshot has already failed, so abort with the original failure
            // and the reason it could not be classified.
            if jujutsu::is_workspace_stale(ctx, workspace).with_context(|| {
                format!(
                    "classifying the snapshot failure for workspace {}",
                    workspace.name()
                )
            })? == jujutsu::StaleProbe::Stale
            {
                stale_skipped.push(workspace.name().to_string());
            } else {
                return Err(err.context(format!(
                    "snapshotting workspace {} before execution",
                    workspace.name()
                )));
            }
        }
    }
    // Involved tier (required): any failure aborts.
    for &i in &order {
        let workspace = &assessed[i];
        if involved(workspace.name()) {
            snapshot_required(ctx, workspace, " (repo changed?)")?;
        }
    }

    Ok((assessed, stale_skipped))
}

/// Steps 6-9 of the protection phase: partition, snapshot, recheck, capture.
///
/// Split out so a failure here still carries the advisories for workspaces
/// already skipped, which is why `skipped` is borrowed rather than returned.
#[allow(clippy::too_many_arguments)]
fn protect_and_recheck(
    ctx: &RepoContext,
    entries: Vec<jujutsu::WorkspaceEntry>,
    skipped: &mut Vec<SkippedWorkspace>,
    involved_names: &[&str],
    validated: &SyncModeInfo,
    src_name: &str,
    src_path: &Path,
    tgt_name: &str,
    tgt_path: &Path,
    target_involved: bool,
    plan_consuming: bool,
    preserve_finder_xattrs: bool,
    guard: Option<PlanGuard<'_>>,
) -> Result<(
    SyncModeInfo,
    Vec<AssessedWorkspace>,
    Vec<String>,
    finder_xattrs::XattrGuard,
)> {
    let (assessed, stale_skipped) = snapshot_attached(ctx, entries, skipped, involved_names)?;

    // 8. Recheck against the validated baseline.
    let info = recheck_execution_freshness(
        ctx,
        validated,
        src_name,
        src_path,
        tgt_name,
        tgt_path,
        target_involved,
        plan_consuming,
        guard,
    )?;

    // 8b. Mutation operands are bare full ids (`MutationRev`); a bookmark or
    // tag named like one would capture it. Refuse before the first mutation.
    crate::mutation_rev::refuse_id_shaped_refs(ctx)?;

    // 9. Finder-metadata capture, after the recheck (a bailed freshness
    // check never pays the capture cost) and after the broad snapshot (the
    // tracked lists are current). `preserve_finder_xattrs` gates the restore
    // writes only; the fidelity warnings are unconditional.
    //
    // `involved_names` lets the guard apply this phase's rule to its identity
    // checks: a bystander that stopped being ours is an advisory, and the
    // source/target are fatal, so a source repointed since step 6 stops the
    // operation.
    let xattr_guard =
        finder_xattrs::XattrGuard::capture(ctx, &assessed, involved_names, preserve_finder_xattrs)?;

    Ok((info, assessed, stale_skipped, xattr_guard))
}

/// Resolve the involved workspaces by NAME from a fresh entry list and
/// require their paths to match the executable params. A relocated (forget +
/// re-add) or vanished involved workspace aborts rather than silently rebinding.
fn check_involved_paths(
    entries: &[jujutsu::WorkspaceEntry],
    src_name: &str,
    src_path: &Path,
    target: Option<(&str, &Path)>,
) -> Result<()> {
    let mut required: Vec<(&str, &Path)> = vec![(src_name, src_path)];
    required.extend(target);
    for (name, path) in required {
        let matches = entries
            .iter()
            .find(|e| e.name == name)
            .is_some_and(|e| same_dir(&e.path, path));
        if !matches {
            bail!("repo changed, please retry");
        }
    }
    Ok(())
}

/// Directory comparison, tolerant of unresolved symlinks: jj reports recorded
/// roots, canonical at creation, while callers may hold an equivalent spelling.
fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Post-snapshot revalidation. Deliberately not `validate_head_info` (which
/// bails on any op-head movement): the snapshot phase legitimately moves the
/// op head, so this allows snapshots and Git exports and re-proves the plan.
#[allow(clippy::too_many_arguments)]
fn recheck_execution_freshness(
    ctx: &RepoContext,
    validated: &SyncModeInfo,
    src_name: &str,
    src_path: &Path,
    tgt_name: &str,
    tgt_path: &Path,
    target_involved: bool,
    plan_consuming: bool,
    guard: Option<PlanGuard<'_>>,
) -> Result<SyncModeInfo> {
    ctx.ensure_current()?;

    let entries = jujutsu::list_workspace_entries(ctx)?;

    // Attachment before paths: `same_dir` short-circuits on lexical equality,
    // and repointing `.jj/repo` moves no op head and changes no path, so only
    // the attachment check catches it. Both run before the op-history gate, so
    // the user sees the specific cause and repair rather than a generic "repo
    // changed".
    for name in std::iter::once(src_name).chain(target_involved.then_some(tgt_name)) {
        let Some(entry) = entries.iter().find(|e| e.name == name) else {
            continue; // the path check below is what reports this
        };
        if let Err(issue) = ctx.assess_entry_as_workspace(entry)? {
            bail!("{}", involved_failure(name, &issue));
        }
    }

    // Path recheck (complements the pre-snapshot check): the involved names
    // must still resolve to the executable paths.
    check_involved_paths(
        &entries,
        src_name,
        src_path,
        target_involved.then_some((tgt_name, tgt_path)),
    )?;

    // A snapshot can also export Git refs. Anything else, including a Git
    // import, can invalidate state beyond `SyncModeInfo` (revisions, bookmarks,
    // target ids, paths).
    if !jujutsu::only_routine_ops_since(ctx, &validated.op_head, RECHECK_OP_SCAN_LIMIT)? {
        bail!("repo changed, please retry");
    }

    // A snapshot preserves the change id and an export leaves local bookmarks
    // alone. The frozen bookmark plan must still hold.
    if let Some(guard) = guard
        && let Some(reason) = guard.drift(ctx)
    {
        bail!("repo changed, please retry ({reason})");
    }

    if !plan_consuming {
        // Disposal (Detach/Abandon): Error-mode infos make `plan_equivalent`
        // a discriminant-only comparison, not a plan proof. They rely on the
        // op-history gate above plus their own live source validation
        // (Abandon re-verifies the live revision set; Detach forgets the
        // live source).
        return Ok(validated.clone());
    }

    // Plan-consuming methods: re-detect (stable) and require equivalence.
    // The change-id comparison is the deliberate semantics: a content-only
    // edit folded by the phase keeps its change id and is incorporated by
    // change-id resolution; an edit that flips a trivial head / moves an
    // effective head changes the plan and must abort (the edit is already
    // safely captured, and the user retries against the new plan).
    let fresh = stable_detect_sync_mode(ctx, src_name, tgt_name)?;
    if let SyncMode::Error(e) = &fresh.mode {
        bail!("repo changed, please retry ({e})");
    }
    if !plan_equivalent(validated, &fresh) {
        bail!("repo changed, please retry");
    }
    Ok(fresh)
}

// ---------------------------------------------------------------------------
// Adaptive resolution
// ---------------------------------------------------------------------------

/// Resolve adaptive close: `SyncMode` -> concrete Operation.
pub fn resolve_adaptive_close(mode: &SyncMode) -> Result<Operation> {
    match mode {
        SyncMode::SourceOnly => Ok(Operation::FastForwardTargetClose),
        SyncMode::Diverged => Ok(Operation::MergeClose),
        _ => bail!("adaptive close unavailable for current sync state"),
    }
}

/// Resolve adaptive transfer: `SyncMode` -> concrete Operation.
pub fn resolve_adaptive_transfer(mode: &SyncMode) -> Result<Operation> {
    match mode {
        SyncMode::SourceOnly => Ok(Operation::FastForwardTarget),
        SyncMode::TargetOnly => Ok(Operation::FastForwardSource),
        SyncMode::Diverged => Ok(Operation::Merge),
        _ => bail!("adaptive merge unavailable for current sync state"),
    }
}

// ---------------------------------------------------------------------------
// Bookmark planning
// ---------------------------------------------------------------------------
//
// One producer for every automatic singular-bookmark placement, so a preview
// names the revision execution actually uses. Destinations are *exact planned
// values*: execution places on them verbatim instead of recomputing an
// effective head afterwards, which is what let a preview print one revision
// and a placement land on another.

/// A jj change ID, stored in full.
///
/// A bare `change_id` template renders the complete 32-character reversed-hex
/// identity (jj 0.48.0, `git-backend/src/git_backend.rs:92`)
/// (jj 0.48.0, `cli/src/commit_templater.rs:3052-3061`). Prefixes are derived
/// separately, for rendering only.
///
/// Construction rejects an empty id. That is load-bearing rather than
/// defensive: a forced squash with no unique chain used to resolve its root to
/// `""`, and an empty destination would be placed as
/// `jj bookmark set --revision ""`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChangeId(String);

impl ChangeId {
    /// Wrap a change id, rejecting an empty or whitespace-only one.
    pub fn new(id: impl Into<String>) -> Result<Self> {
        let id = id.into();
        anyhow::ensure!(!id.trim().is_empty(), "empty change id");
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ChangeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a planned bookmark placement lands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BookmarkDestination {
    /// A stable change id planned before execution. Execution places the
    /// bookmark here verbatim; it does not recompute an effective head.
    ///
    /// "Exact" means *this stable change id, uniquely resolved at placement*,
    /// not an immutable pre-operation commit: rebase and squash rewrite
    /// commits while preserving change ids, and the bookmark is meant to
    /// follow. Uniqueness is proven at planning and re-proven immediately
    /// before placement.
    Existing(ChangeId),
    /// The merge this operation creates.
    ///
    /// Parity here is necessarily *semantic* rather than concrete: the id does
    /// not exist until `jj new` runs, so preview and execution name the same
    /// future operation result. Execution reads the id back from the
    /// workspace's `@` after creating the merge (`jj new` prints no
    /// machine-readable id and takes no `--template`) and substitutes it.
    NewMerge,
}

/// What a plan intends to do to one bookmark.
///
/// Distinct from [`types::BookmarkAction`], which is the *manual* action the
/// user picks in the close dialog for non-singular bookmarks. This one is the
/// automatic singular-bookmark placement, and it carries its destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BookmarkAction {
    Set(BookmarkDestination),
    Delete,
}

/// One ordered intention against one bookmark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkMutation {
    /// The resolved bookmark name, not the derived one. Execution queries
    /// this name only: it does not re-run sanitized fallback selection after
    /// the operation, and it does not recreate a bookmark that has since
    /// disappeared.
    pub name: String,
    pub action: BookmarkAction,
}

/// How a workspace's derived singular bookmark name resolved at planning time.
///
/// There is deliberately no `Conflicted` variant. A conflicted bookmark is a
/// planning *error* ([`jujutsu::resolve_singular_bookmark`] clause 2),
/// so it cannot appear in a plan that exists; carrying a conflict marker would
/// imply an executable state that cannot occur.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BookmarkIdentity {
    /// The `workspace-path` template derives no bookmark name at all for this
    /// workspace, so the workspace has no singular bookmark by construction.
    Underivable,
    /// A name was derived and matches no bookmark. A planned no-op: ji never
    /// creates a singular bookmark on the operation paths.
    Absent { derived: String },
    /// The derived name resolved to exactly one clean bookmark.
    Present { derived: String, actual: String },
}

/// One workspace's identity resolution, as it enters the fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceBookmarkIdentity {
    pub workspace: String,
    pub identity: BookmarkIdentity,
}

/// Planning inputs, frozen so a freshness gate can tell that the ground a
/// frozen plan stands on has moved.
///
/// Comparing re-planned *mutations* would not do this job: if a bookmark moves
/// externally from `X` to `Y` and both differ from destination `D`, replanning
/// still yields `Set(D)` and the two lists compare equal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkPlanFingerprint {
    /// Identity resolution for each workspace whose singular bookmark the plan
    /// consults, in source-then-target order. A workspace the operation does
    /// not place a bookmark on is absent from this list. It is never queried,
    /// so an unrelated conflicted bookmark on it cannot fail an operation that
    /// does not touch it.
    ///
    /// The bookmark's *current* change id is deliberately not recorded: it is
    /// both too weak (it cannot express "no bookmark resolved") and too strong
    /// (a bookmark that moved while the ordered intention stayed the same need
    /// not abort).
    pub identities: Vec<WorkspaceBookmarkIdentity>,
    /// Every [`BookmarkDestination::Existing`] change id, deduplicated, sorted
    /// and stored in full. This is what lets a gate see *destination
    /// divergence* introduced after planning.
    ///
    /// Not the resolved commit id: snapshots, rebases and squashes legitimately
    /// rewrite a commit one-to-one while preserving the change id, so commit-id
    /// equality would reject ordinary correct operations, worst of all at
    /// `recheck_execution_freshness`, which runs *after* the protection
    /// snapshots have themselves rewritten commits.
    ///
    /// No "resolved uniquely" flag rides along: successful planning already
    /// proves it, and the check is re-run at each gate rather than remembered.
    pub destinations: Vec<ChangeId>,
}

/// The operation a [`BookmarkPlan`] is built for, with adaptive already
/// resolved.
///
/// Sync is a variant rather than an [`Operation`] because there is no
/// `Operation` value for it: `operations::sync` picks fast-forward or merge
/// from the LCA at execution time, which is exactly why it counts as a second
/// operation producer.
///
/// Revision 2's remaining work grows this into the single operation producer,
/// carrying the operands preview needs (the squash destination, the cached effective
/// merge parents, and both *actual* heads, which `MergeAbandonOld` executes
/// against). Today it names the operation only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedOperation {
    /// `ji sync`; the direction comes from the sync mode.
    Sync,
    /// A concrete close or transfer operation.
    Concrete(Operation),
}

/// An ordered, state-simulated bookmark mutation sequence, produced once and
/// consumed by both the preview and the executor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkPlan {
    pub operation: ResolvedOperation,
    /// Source intention then target intention, in execution order.
    ///
    /// Both are retained; no-ops are not pre-elided. Two derived names can
    /// resolve to one actual bookmark, and execution applies the intentions
    /// sequentially, re-reading the bookmark's then-current value before each
    /// (`apply_bookmark_plan`). So for a rebase where `B`
    /// already points at `T`, execution sets `B`→`S` and then `B`→`T`, and
    /// dropping the "already correct" target intention would leave `B` on `S`.
    /// Predicting which attempts are no-ops is not achievable in general
    /// either: operations retarget bookmarks mid-flight during rebase, squash
    /// and abandon. The plan is the ordered list of *attempts*; execution
    /// decides which do nothing.
    pub mutations: Vec<BookmarkMutation>,
    pub fingerprint: BookmarkPlanFingerprint,
    /// What a squash combines. `None` for every other operation. Execution
    /// checks it against the live repository right before the squash.
    pub squash: Option<jj_utils::SquashRange>,
    /// Detach must verify the planned head even without a matching bookmark.
    pub detach_head: Option<ChangeId>,
}

impl BookmarkPlan {
    /// The planned [`SquashRange`](jj_utils::SquashRange) of a squash.
    pub fn squash_range(&self) -> Result<&jj_utils::SquashRange> {
        self.squash
            .as_ref()
            .context("a squash was planned without the commits it combines")
    }

    /// The actual bookmark name a workspace's derived singular name resolved
    /// to, or `None` when the plan does not touch that workspace or the
    /// workspace has no singular bookmark.
    ///
    /// Reads the plan's own fingerprint rather than re-resolving, so a caller
    /// cannot pick up a bookmark planning did not choose.
    pub fn resolved_bookmark_for(&self, workspace: &str) -> Option<&str> {
        self.fingerprint
            .identities
            .iter()
            .find(|e| e.workspace == workspace)
            .and_then(|e| match &e.identity {
                BookmarkIdentity::Present { actual, .. } => Some(actual.as_str()),
                BookmarkIdentity::Absent { .. } | BookmarkIdentity::Underivable => None,
            })
    }
}

/// Build the bookmark plan for a resolved operation.
///
/// Genuinely fallible, not nominally: a jj, template or parse failure, a
/// conflicted bookmark, an ambiguous sanitized alias, a forced squash with no
/// commits of its own, and a destination that does not name exactly one visible
/// commit are all planning errors that block the operation. A caller must
/// surface the error (in the TUI, by blocking confirmation) and never omit
/// preview lines silently.
///
/// The jj queries live here, in planning, not in rendering: a plan is built
/// once from a prefetched snapshot and rendered purely from it.
pub fn plan_bookmarks(
    ctx: &RepoContext,
    operation: ResolvedOperation,
    info: &SyncModeInfo,
    source_name: &str,
    target_name: &str,
    workspace_path_template: &str,
    repo_name: &str,
) -> Result<BookmarkPlan> {
    // A squash with nothing to squash is a planning error, raised here before
    // anything mutates.
    let squash = match operation {
        ResolvedOperation::Concrete(Operation::Squash | Operation::SquashClose) => Some(
            jj_utils::resolve_squash_range(ctx, source_name, &info.lca, &info.src_effective_head)?,
        ),
        _ => None,
    };
    let (source_action, target_action) =
        plan_bookmark_actions(ctx, operation, info, source_name, squash.as_ref())?;

    let detach_head = match (operation, &source_action) {
        (
            ResolvedOperation::Concrete(Operation::Detach),
            Some(BookmarkAction::Set(BookmarkDestination::Existing(id))),
        ) => Some(id.clone()),
        _ => None,
    };
    let mut identities = Vec::new();
    let mut mutations = Vec::new();
    for (ws_name, action) in [(source_name, source_action), (target_name, target_action)] {
        // A side with no intention is never resolved; see the field docs on
        // `BookmarkPlanFingerprint::identities`.
        let Some(action) = action else { continue };
        let identity = resolve_bookmark_identity(ctx, workspace_path_template, repo_name, ws_name)
            .with_context(|| format!("planning the singular bookmark for workspace {ws_name}"))?;
        if let BookmarkIdentity::Present { actual, .. } = &identity {
            mutations.push(BookmarkMutation {
                name: actual.clone(),
                action,
            });
        }
        identities.push(WorkspaceBookmarkIdentity {
            workspace: ws_name.to_string(),
            identity,
        });
    }

    let mut destinations: Vec<ChangeId> = mutations
        .iter()
        .filter_map(|m| match &m.action {
            BookmarkAction::Set(BookmarkDestination::Existing(id)) => Some(id.clone()),
            BookmarkAction::Set(BookmarkDestination::NewMerge) | BookmarkAction::Delete => None,
        })
        .collect();
    destinations.sort();
    destinations.dedup();
    for id in &destinations {
        verify_destination_is_singular(ctx, id)?;
    }

    Ok(BookmarkPlan {
        operation,
        mutations,
        fingerprint: BookmarkPlanFingerprint {
            identities,
            destinations,
        },
        squash,
        detach_head,
    })
}

/// The destination matrix: which revision each side's singular bookmark is
/// planned onto, as `(source, target)`. `None` means the operation leaves that
/// side's bookmark alone.
///
/// `S`/`T` are the cached effective source/target heads, `R` the surviving
/// squash destination, `M` the merge this operation creates.
///
/// | Operation | Source | Target |
/// | --- | --- | --- |
/// | Sync source-only / target-only / diverged | `S` / `T` / `M` | `S` / `T` / `M` |
/// | Sync in-sync | unchanged | unchanged |
/// | Transfer fast-forward-target / -source | `S` / `T` | `S` / `T` |
/// | Transfer merge, squash, merge-abandon-old | `M` | `M` |
/// | Transfer rebase | `S` | `T` |
/// | Close merge | `S` | `M` |
/// | Close squash | `R` | `M` |
/// | Close fast-forward | `S` | `S` |
/// | Close detach | pre-forget `S` | unchanged |
/// | Close abandon | delete | unchanged |
///
/// The cached `S`/`T` are *pre*-operation effective heads, and a post-operation
/// walk can legitimately disagree with them: head-gated selection accepts an
/// interior revision that a later trivial child would make the walk skip, a
/// trivial chain at `MAX_TRIVIAL_WALK` shifts which ancestor wins, a rebase can
/// change both graph-head status and emptiness, and a failed fast-forward step
/// is non-fatal with placement still proceeding. Predicting all of that means
/// simulating the mutation; freezing the planned value is what makes preview
/// and execution name one revision.
fn plan_bookmark_actions(
    ctx: &RepoContext,
    operation: ResolvedOperation,
    info: &SyncModeInfo,
    source_name: &str,
    squash: Option<&jj_utils::SquashRange>,
) -> Result<(Option<BookmarkAction>, Option<BookmarkAction>)> {
    const SRC_ROLE: &str = "the source workspace's effective head";
    const TGT_ROLE: &str = "the target workspace's effective head";

    // An Error-mode info carries empty heads, so `set` fails closed for every
    // operation that needs one. Detach and Abandon legitimately run on such an
    // info and take neither.
    let set = |id: &str, role: &str| -> Result<BookmarkAction> {
        let id = ChangeId::new(id)
            .with_context(|| format!("cannot plan a bookmark destination: {role} is unknown"))?;
        Ok(BookmarkAction::Set(BookmarkDestination::Existing(id)))
    };
    let both = |a: BookmarkAction| (Some(a.clone()), Some(a));
    let merge = || BookmarkAction::Set(BookmarkDestination::NewMerge);
    let src_eff = &info.src_effective_head;
    let tgt_eff = &info.tgt_effective_head;

    let operation = match operation {
        ResolvedOperation::Sync => {
            return Ok(match &info.mode {
                SyncMode::InSync => (None, None),
                SyncMode::SourceOnly => both(set(src_eff, SRC_ROLE)?),
                SyncMode::TargetOnly => both(set(tgt_eff, TGT_ROLE)?),
                SyncMode::Diverged => both(merge()),
                SyncMode::Error(e) => bail!("sync state could not be determined: {e}"),
            });
        }
        ResolvedOperation::Concrete(op) => op,
    };

    Ok(match operation {
        Operation::FastForwardTarget => both(set(src_eff, SRC_ROLE)?),
        Operation::FastForwardSource => both(set(tgt_eff, TGT_ROLE)?),
        Operation::Merge | Operation::MergeAbandonOld | Operation::Squash => both(merge()),
        Operation::Rebase => (Some(set(src_eff, SRC_ROLE)?), Some(set(tgt_eff, TGT_ROLE)?)),
        Operation::MergeClose => (Some(set(src_eff, SRC_ROLE)?), Some(merge())),
        Operation::SquashClose => {
            // A squash preserves its destination's change id, so the source
            // bookmark stays on that commit rather than on the effective head
            // that the squash usually consumes.
            let range = squash.context("a squash was planned without its commits")?;
            (
                Some(set(
                    range.destination.as_arg(),
                    "the surviving squash destination",
                )?),
                Some(merge()),
            )
        }
        Operation::FastForwardTargetClose => both(set(src_eff, SRC_ROLE)?),
        Operation::Detach => {
            // Resolved independently of `info`, not read from it: detach is
            // reachable with an Error-mode info (it consumes no sync state),
            // and the value must survive that. It is also the *pre*-forget
            // head; after the forget the workspace no longer exists to walk.
            let head = jj_utils::find_effective_head(ctx, source_name)
                .context("resolving the source workspace's effective head before detaching")?;
            (Some(set(&head, SRC_ROLE)?), None)
        }
        Operation::Abandon => (Some(BookmarkAction::Delete), None),
        Operation::AdaptiveMerge | Operation::AdaptiveClose => {
            bail!("adaptive operation reached bookmark planning unresolved: {operation:?}")
        }
    })
}

/// Resolve a workspace's derived singular bookmark name to a planning identity.
///
/// Composes the two steps itself rather than calling
/// [`jj_utils::identify_singular_bookmark`], which collapses "the template
/// derives no name" and "the derived name matches no bookmark" into one
/// `Ok(None)`. The fingerprint needs them apart.
fn resolve_bookmark_identity(
    ctx: &RepoContext,
    workspace_path_template: &str,
    repo_name: &str,
    ws_name: &str,
) -> Result<BookmarkIdentity> {
    let Some(derived) = crate::hooks::derive_bookmark_from_ws_name(
        ctx,
        workspace_path_template,
        repo_name,
        ws_name,
    ) else {
        return Ok(BookmarkIdentity::Underivable);
    };
    Ok(match jujutsu::resolve_singular_bookmark(ctx, &derived)? {
        Some(bm) => BookmarkIdentity::Present {
            derived,
            actual: bm.name,
        },
        None => BookmarkIdentity::Absent { derived },
    })
}

/// Prove a planned destination names exactly one visible commit.
///
/// A destination that is divergent, hidden or gone cannot receive a bookmark,
/// and planning fails rather than falling back to an effective head or picking
/// a target arbitrarily.
///
/// jj refuses a divergent change id as a revset symbol outright
/// (`RevsetResolutionError::DivergentChangeId`), and `present()` re-raises
/// that error rather than mapping it to `none()`
/// (jj 0.48.0, `lib/src/revset.rs:122-129`)
/// (jj 0.48.0, `lib/src/revset.rs:3154-3176`). So the query failing *is* the
/// answer, with no stderr classification involved. The check does not depend on
/// that being an error, either: a jj that instead returned every visible
/// commit would produce multiple lines, which `resolve_change_id` rejects.
fn verify_destination_is_singular(ctx: &RepoContext, id: &ChangeId) -> Result<()> {
    let resolved = jj_utils::resolve_change_id(ctx, id.as_str()).with_context(|| {
        format!("planned bookmark destination {id} does not name exactly one visible commit")
    })?;
    anyhow::ensure!(
        resolved == id.as_str(),
        "planned bookmark destination {id} does not name exactly one visible commit"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Post-operation cleanup
// ---------------------------------------------------------------------------

/// Fold a Finder-metadata restore pass into an operation's two report channels.
///
/// The guard decides the split: bystander advisories are warnings, and an
/// identity refusal on a workspace the operation was about is a post-operation
/// error. Restore runs after the mutation, so an involved refusal cannot abort
/// anything; it goes to `post_errors`, the channel for failures on a workspace
/// just mutated, which also sets the exit status.
pub fn fold_restore(
    report: finder_xattrs::RestoreReport,
    warnings: &mut Vec<String>,
    post_errors: &mut Vec<types::PostOperationError>,
) {
    warnings.extend(report.warnings);
    post_errors.extend(
        report
            .involved_failures
            .into_iter()
            .map(types::PostOperationError::Message),
    );
}

/// WC-behind report (live status): scan all workspaces post-op and report
/// any that are stale, tagged against the pre-op baseline (`pre_stale`, the
/// protection phase's stale skip-set). The live scan's snapshot side effect
/// is redundant for edit survival (the protection phase is the freshness mechanism)
/// but accepted as part of producing the report.
pub fn post_op_stale(
    ctx: &RepoContext,
    ws_paths: &[AssessedWorkspace],
    pre_stale: &[String],
) -> Vec<String> {
    // Revalidate before probing: this runs a live `jj status` inside each
    // workspace, which must not happen in one that stopped being ours between
    // the phase and here. A refusal is reported, never silently dropped.
    let mut warnings = Vec::new();
    let mut probe: Vec<AssessedWorkspace> = Vec::new();
    for workspace in ws_paths {
        match ctx.ensure_workspace(workspace) {
            Ok(()) => probe.push(workspace.clone()),
            Err(err) => warnings.push(format!(
                "{} (not re-checked: {err:#})",
                render_line(workspace.name())
            )),
        }
    }
    // Re-check all workspaces and report anything still stale. This runs after
    // the operation, so a failed scan becomes a warning. It must not silently
    // return a short list: a name missing from a "these need update-stale"
    // report reads as "this one is fine".
    match jujutsu::stale_workspace_names(ctx, &probe) {
        Ok(post_stale) => {
            for ws_name in &post_stale {
                if pre_stale.contains(ws_name) {
                    warnings.push(format!("{ws_name} (was already stale)"));
                } else {
                    warnings.push(format!("{ws_name} (unexpected)"));
                }
            }
        }
        Err(err) => warnings.push(format!(
            "the post-operation staleness scan could not complete, so this list may be \
             incomplete: {err:#}"
        )),
    }
    warnings
}

/// Reduce a prediction outcome to the names to act on, and the advisory a
/// failure owes the user.
///
/// A failure yields no names and an advisory, never no names alone: an empty
/// prediction looks exactly like "nothing will become stale". Separate so the
/// rule is testable without breaking a repository between the protection phase
/// and the prediction.
pub(crate) fn prediction_or_advisory(
    predicted: Result<Vec<String>>,
) -> (Vec<String>, Option<String>) {
    match predicted {
        Ok(names) => (names, None),
        Err(e) => (Vec::new(), Some(format!("{e:#}"))),
    }
}

/// Predict which third-party workspaces will become stale from a rewrite operation.
///
/// Must be called before the operation executes but after the protection
/// snapshot phase (the phase can move heads / rebase descendants, so a
/// pre-phase prediction would be stale). Used only for post-op resolution +
/// reporting; edit survival never depends on it (the broad snapshot covers
/// that). A query failure is an `Err`, distinct from an empty prediction; the
/// callers degrade it to a warning via [`prediction_or_advisory`].
///
/// `involved` lists the workspaces the operation consumes (Abandon: source
/// only: its target is not involved, and a workspace descending from the
/// abandoned revisions must not be dropped from resolution/reporting).
pub fn predict_stale_workspaces(
    ctx: &RepoContext,
    operation: Operation,
    info: &SyncModeInfo,
    abandoned_ids: &[&str],
    involved: &[&str],
) -> Result<Vec<String>> {
    let revset = match operation {
        Operation::Rebase | Operation::Squash | Operation::SquashClose => {
            if info.lca == info.src_effective_head {
                return Ok(vec![]);
            }
            format!("roots({}..{})", info.lca, info.src_effective_head)
        }
        Operation::Abandon => {
            if abandoned_ids.is_empty() {
                return Ok(vec![]);
            }
            abandoned_ids.join(" | ")
        }
        _ => return Ok(vec![]),
    };

    // Propagate a failed query rather than returning an empty prediction, which
    // would silently switch off post-operation reporting and auto-resolution.
    let names = jujutsu::workspaces_in_descendants(ctx, &revset)
        .context("predicting which workspaces the operation will make stale")?;
    Ok(names
        .into_iter()
        .filter(|n| !involved.contains(&n.as_str()))
        .collect())
}

/// Resolve predicted stale workspaces after an operation.
///
/// Calls `update_workspace_stale` on each workspace that was predicted to
/// become stale. Skips workspaces whose path is empty or missing. Callers
/// must not pass workspaces that were already stale pre-op (the protection
/// phase's skip-set): those belong to the user's update-stale workflow and
/// surface in the report as "was already stale".
///
/// This is the one best-effort branch of the post-operation error policy:
/// these workspaces are incidental to the operation, not the source or target
/// it mutates, so a failure here is reported as a warning and does not change
/// the exit status. It returns those warnings rather than discarding them:
/// "best-effort" has to mean reported, or it is just silence.
#[must_use]
pub fn resolve_predicted_stale(
    ctx: &RepoContext,
    predicted: &[String],
    ws_paths: &[AssessedWorkspace],
) -> Vec<String> {
    let mut warnings = Vec::new();
    for workspace in ws_paths {
        let name = workspace.name();
        if !predicted.iter().any(|p| p == name) {
            continue;
        }
        // `jj workspace update-stale` materializes files, so a workspace that
        // stopped being ours since the phase must not be touched.
        if let Err(e) = ctx.ensure_workspace(workspace) {
            warnings.push(format!(
                "did not resolve staleness for {}: {e:#}",
                render_line(name)
            ));
            continue;
        }
        if let Err(e) = jujutsu::update_workspace_stale(ctx, workspace) {
            warnings.push(format!(
                "could not resolve staleness for {}: {e:#}",
                render_line(name)
            ));
        }
    }
    warnings
}

/// One attempt the executor made, in the order it made it.
///
/// Recorded once the destination is known, so a failed placement still appears;
/// the ordered attempts are the contract, not the successes. This is the
/// trace a preview must match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkAttempt {
    pub name: String,
    /// The revision placed on, or `None` for a deletion.
    pub destination: Option<ChangeId>,
}

/// Result of post-op bookmark handling.
pub struct BookmarkResult {
    /// Non-singular bookmarks not auto-handled (caller may apply manual action).
    pub remaining: Vec<String>,
    /// Bookmark commands that failed after the primary operation.
    pub errors: Vec<types::PostOperationError>,
    /// Ordered record of what was attempted, with `NewMerge` already resolved
    /// to the merge the operation created.
    pub attempts: Vec<BookmarkAttempt>,
}

/// Execute a frozen [`BookmarkPlan`] after its operation has run.
///
/// Every automatic singular-bookmark placement goes through here. The plan is
/// the ordered list of *attempts*: each mutation re-reads its bookmark's
/// then-current value and does nothing if it is already correct, which is what
/// makes two intentions on one bookmark land on the second one.
///
/// `merge_id` is the change id the operation's merge was read back as, the
/// single value every [`BookmarkDestination::NewMerge`] resolves to.
///
/// `bookmarks` is the manual, source-oriented list the close dialog collected.
/// Only the *source's* singular bookmark is filtered out of it: a name that is
/// the *target's* singular bookmark can legitimately also be a user-selected
/// manual bookmark, and filtering it would discard that action. The name comes
/// from the plan's own fingerprint, so no second resolution happens here.
pub fn apply_bookmark_plan(
    ctx: &RepoContext,
    plan: &BookmarkPlan,
    merge_id: Option<&str>,
    source_name: &str,
    mut bookmarks: Vec<String>,
) -> BookmarkResult {
    let mut errors = Vec::new();
    let mut attempts = Vec::new();
    // Uniqueness is re-proven immediately before placement, once per distinct
    // destination rather than once per attempt.
    let mut proven: Vec<ChangeId> = Vec::new();

    for mutation in &plan.mutations {
        match apply_bookmark_mutation(ctx, mutation, merge_id, &mut proven, &mut attempts) {
            Ok(()) => {}
            Err(e) => errors.push(types::PostOperationError::from_anyhow(&e)),
        }
    }

    if let Some(name) = plan.resolved_bookmark_for(source_name) {
        bookmarks.retain(|n| n != name);
    }

    BookmarkResult {
        remaining: bookmarks,
        errors,
        attempts,
    }
}

/// Carry out one planned attempt.
fn apply_bookmark_mutation(
    ctx: &RepoContext,
    mutation: &BookmarkMutation,
    merge_id: Option<&str>,
    proven: &mut Vec<ChangeId>,
    attempts: &mut Vec<BookmarkAttempt>,
) -> Result<()> {
    let name = &mutation.name;
    match &mutation.action {
        BookmarkAction::Delete => {
            attempts.push(BookmarkAttempt {
                name: name.clone(),
                destination: None,
            });
            // A bookmark that has already gone is the intended end state, so
            // deletion is idempotent. (Placement is not; see below.)
            if jujutsu::bookmark_target(ctx, name)?.is_none() {
                return Ok(());
            }
            jujutsu::bookmark_delete(ctx, name)
                .with_context(|| format!("deleting bookmark '{name}'"))
        }
        BookmarkAction::Set(destination) => {
            let target = match destination {
                BookmarkDestination::Existing(id) => id.clone(),
                BookmarkDestination::NewMerge => ChangeId::new(merge_id.unwrap_or_default())
                    .with_context(|| {
                        format!(
                            "bookmark '{name}' was planned onto this operation's merge, \
                             but the operation created none"
                        )
                    })?,
            };
            attempts.push(BookmarkAttempt {
                name: name.clone(),
                destination: Some(target.clone()),
            });
            if !proven.contains(&target) {
                verify_destination_is_singular(ctx, &target)?;
                proven.push(target.clone());
            }
            // Query the planned name only, never the sanitized fallback,
            // which could bind the placement to a different bookmark than the
            // one planning chose.
            let Some(current) = jujutsu::bookmark_target(ctx, name)? else {
                bail!(
                    "bookmark '{name}' no longer exists; ji does not recreate a bookmark \
                     that disappeared after the plan was made"
                );
            };
            if current == target.as_str() {
                return Ok(());
            }
            MutationRev::change(target.as_str())
                .and_then(|rev| jujutsu::bookmark_set_exact(ctx, name, &rev))
                .with_context(|| format!("advancing bookmark '{name}'"))
        }
    }
}

/// Apply manual bookmark action (close only, for remaining non-singular bookmarks).
///
/// Returns structured errors for any bookmark operations that failed.
pub fn post_op_manual_bookmarks(
    ctx: &RepoContext,
    bookmarks: &[String],
    action: types::BookmarkAction,
    target_change_id: &str,
) -> Vec<types::PostOperationError> {
    let mut errors = Vec::new();
    match action {
        types::BookmarkAction::Advance => {
            for bm in bookmarks {
                if let Err(e) = MutationRev::change(target_change_id)
                    .and_then(|rev| jujutsu::bookmark_set_exact(ctx, bm, &rev))
                {
                    errors.push(types::PostOperationError::from_anyhow(&e));
                }
            }
        }
        types::BookmarkAction::Delete => {
            for bm in bookmarks {
                if let Err(e) = jujutsu::bookmark_delete(ctx, bm) {
                    errors.push(types::PostOperationError::from_anyhow(&e));
                }
            }
        }
        types::BookmarkAction::NoAction => {}
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations;
    use ji_test_support::TestEnv;
    use std::{fs, os::unix::fs::symlink};

    struct FreshnessFixture {
        env: TestEnv,
        ctx: RepoContext,
        source: PathBuf,
        target: PathBuf,
        other: PathBuf,
    }

    fn freshness_fixture() -> FreshnessFixture {
        let env = TestEnv::new();
        let root = env.path().join("repo-a");
        let other = env.path().join("repo-b");
        for path in [&root, &other] {
            fs::create_dir_all(path).unwrap();
            env.jj(path, &["git", "init", "--no-colocate"]);
            env.jj(path, &["describe", "--message", "base revision"]);
        }

        // A healthy default workspace may reach its store through a symlink.
        // Keep its depth so jj's stored relative workspace roots still resolve.
        // Retargeting it later leaves A's original store entirely untouched.
        let store = root.join(".jj/repo-a");
        fs::rename(root.join(".jj/repo"), &store).unwrap();
        symlink(&store, root.join(".jj/repo")).unwrap();

        let source = env.path().join("source");
        let target = env.path().join("target");
        for (name, path) in [("source", &source), ("target", &target)] {
            env.jj(
                &root,
                &[
                    "workspace",
                    "add",
                    "--revision",
                    "@-",
                    "--name",
                    name,
                    "--message",
                    "start",
                    path.to_str().unwrap(),
                ],
            );
        }
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        FreshnessFixture {
            env,
            ctx,
            source,
            target,
            other,
        }
    }

    fn fixture_op_head(env: &TestEnv, root: &Path) -> String {
        env.jj(
            root,
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "--limit",
                "1",
                "--template",
                "id",
            ],
        )
    }

    fn fixture_op_log(env: &TestEnv, root: &Path) -> String {
        env.jj(
            root,
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "--template",
                r#"id ++ "\n""#,
            ],
        )
    }

    fn repoint_workspace(workspace: &Path, other: &Path) {
        fs::write(
            workspace.join(".jj/repo"),
            other.join(".jj/repo").as_os_str().as_encoded_bytes(),
        )
        .unwrap();
    }

    fn assert_different_repository(message: &str, other: &Path) {
        assert!(
            message.contains("belongs to a different repository")
                && message.contains(&render_path(&other.join(".jj/repo"))),
            "the refusal must identify B: {message}"
        );
    }

    fn assert_protection_refuses_same_repo_workspace_swap(name: &'static str) {
        use crate::workspace_link::WorkspaceAssessment;
        use std::sync::{Arc, Mutex};

        let FreshnessFixture {
            env,
            mut ctx,
            source,
            target,
            ..
        } = freshness_fixture();
        for name in ["bystander", "impostor"] {
            env.jj(
                ctx.root(),
                &[
                    "workspace",
                    "add",
                    "--revision",
                    "@-",
                    "--name",
                    name,
                    "--message",
                    "start",
                    env.path().join(name).to_str().unwrap(),
                ],
            );
        }
        let env = Arc::new(env);
        let replaced = env.path().join(name).canonicalize().unwrap();
        let impostor = env.path().join("impostor");
        let validated = detect_sync_mode(&ctx, "source", "target").unwrap();
        assert!(!matches!(validated.mode, SyncMode::Error(_)));
        let entries = jujutsu::list_workspace_entries(&ctx).unwrap();
        let order = jujutsu::descendant_first_workspaces(&ctx, &entries).unwrap();
        let involved = |name: &str| matches!(name, "source" | "target");
        let tiers = order
            .iter()
            .copied()
            .filter(|&i| !involved(&entries[i].name))
            .chain(
                order
                    .iter()
                    .copied()
                    .filter(|&i| involved(&entries[i].name)),
            );
        // Before step 7: entry + list builder + the repo-layer alias guard +
        // two involved assessments + every entry's retained assessment + the
        // ordering query's builder.
        // Each preceding bystander costs two proofs (explicit + snapshot),
        // each involved workspace one (inside the snapshot). Use jj's actual
        // descendant order, so sibling change-id ordering cannot move the swap.
        let swap_proof = 6
            + entries.len()
            + tiers
                .take_while(|&i| entries[i].name != name)
                .map(|i| if involved(&entries[i].name) { 1 } else { 2 })
                .sum::<usize>();
        let registered_before = entries.iter().find(|entry| entry.name == name).unwrap();
        assert_eq!(registered_before.path, replaced);
        let head_before = env.jj(
            ctx.root(),
            &[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "--revision",
                "impostor@",
                "--template",
                "commit_id",
            ],
        );
        let at_swap = Arc::new(Mutex::new(None));
        let recorded = Arc::clone(&at_swap);
        let hook_env = Arc::clone(&env);
        // Clone before installing the hook: observing the preconditions must
        // not recurse into it or add proofs to the phase being measured.
        let observer = ctx.clone();
        let swapped_path = replaced.clone();
        ctx.set_phase_hook(move |n| {
            if n != swap_proof {
                return;
            }
            // Y may already have had its own protection snapshot. Dirty it
            // only now, so the directory swapped in still has pending work.
            fs::write(impostor.join("pending"), b"impostor's unsnapshotted edit\n").unwrap();
            fs::rename(&swapped_path, hook_env.path().join("workspace-aside")).unwrap();
            fs::rename(&impostor, &swapped_path).unwrap();
            assert!(matches!(
                observer
                    .assess(WorkspaceRoot::Resolved(&swapped_path))
                    .unwrap(),
                WorkspaceAssessment::Attached(_)
            ));
            let registered = hook_env.jj(
                observer.root(),
                &["--ignore-working-copy", "workspace", "root", "--name", name],
            );
            assert_eq!(Path::new(&registered), swapped_path);
            assert!(same_dir(Path::new(&registered), &swapped_path));
            *recorded.lock().unwrap() = Some(fixture_op_log(&hook_env, observer.root()));
        });

        let result = prepare_execution_freshness(
            &ctx, &validated, "source", &source, "target", &target, true, true, None, false, None,
        );
        let log_at_swap = at_swap.lock().unwrap().clone().expect("swap hook must run");
        assert_eq!(
            fixture_op_log(&env, ctx.root()),
            log_at_swap,
            "no snapshot may run in the swapped directory"
        );
        assert_eq!(
            env.jj(
                ctx.root(),
                &[
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "--revision",
                    "impostor@",
                    "--template",
                    "commit_id",
                ],
            ),
            head_before,
            "the impostor's working-copy commit must not be rewritten"
        );
        assert!(
            env.jj(
                ctx.root(),
                &[
                    "--ignore-working-copy",
                    "file",
                    "list",
                    "--revision",
                    "impostor@",
                    "pending"
                ],
            )
            .is_empty(),
            "the pending file must remain absent from the impostor's recorded tree"
        );
        assert_eq!(
            fs::read(replaced.join("pending")).unwrap(),
            b"impostor's unsnapshotted edit\n"
        );
        let err = result
            .err()
            .expect("a replaced workspace must abort protection");
        assert!(workspace_link::is_identity_refusal(&err), "{err:#}");
        let refusal = format!(
            "the directory at {} is no longer the workspace {name} that was assessed; it was replaced",
            render_path(&replaced)
        );
        let expected = if involved(name) {
            format!("snapshotting workspace {name} (repo changed?): {refusal}")
        } else {
            refusal
        };
        assert_eq!(format!("{err:#}"), expected);
        assert_eq!(
            ctx.proofs_taken(),
            swap_proof + 1,
            "the step-7 proof must refuse the handle retained by step 6"
        );
    }

    #[test]
    fn protection_refuses_a_bystander_swapped_for_another_workspace_of_the_same_repo() {
        assert_protection_refuses_same_repo_workspace_swap("bystander");
    }

    #[test]
    fn protection_refuses_an_involved_source_swapped_for_another_workspace_of_the_same_repo() {
        assert_protection_refuses_same_repo_workspace_swap("source");
    }

    // operations.rs has no test module; keep its consumer test beside the
    // protection-phase tests, exercising the public operation with a WsRef.
    #[test]
    fn fast_forward_refuses_a_workspace_swapped_for_another_workspace_of_the_same_repo() {
        use crate::operations::{WsRef, fast_forward};
        use crate::workspace_link::WorkspaceAssessment;

        let env = TestEnv::new();
        let root = env.path().join("repo-a");
        fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["describe", "--message", "base revision"]);
        // X, Y and the fast-forward source are siblings, so moving Y to X's
        // path preserves even a relative .jj/repo pointer's destination.
        for name in ["x", "y", "ahead"] {
            env.jj(
                &root,
                &[
                    "workspace",
                    "add",
                    "--revision",
                    "@-",
                    "--name",
                    name,
                    "--message",
                    "start",
                    env.path().join(name).to_str().unwrap(),
                ],
            );
        }
        let mut ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let x = env.path().join("x").canonicalize().unwrap();
        let y = env.path().join("y");
        let ws = ctx
            .assess_workspace("x", WorkspaceRoot::Resolved(&x))
            .unwrap()
            .unwrap();
        let info = jj_utils::resolve_workspace_head_info(&ctx, "x").unwrap();
        let ahead = jj_utils::resolve_workspace_head_info(&ctx, "ahead").unwrap();
        let registered_before = env.jj(
            &root,
            &["--ignore-working-copy", "workspace", "root", "--name", "x"],
        );
        assert_eq!(Path::new(&registered_before), x);
        let op_log = || {
            env.jj(
                &root,
                &[
                    "--ignore-working-copy",
                    "op",
                    "log",
                    "--no-graph",
                    "--template",
                    r#"id ++ "\n""#,
                ],
            )
        };
        let y_head = || {
            env.jj(
                &root,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "--revision",
                    "y@",
                    "--template",
                    "commit_id",
                ],
            )
        };
        let before_log = op_log();
        let before_head = y_head();
        fs::write(y.join("pending"), b"Y's unsnapshotted edit\n").unwrap();
        fs::rename(&x, env.path().join("x-aside")).unwrap();
        fs::rename(&y, &x).unwrap();
        assert!(matches!(
            ctx.assess(WorkspaceRoot::Resolved(&x)).unwrap(),
            WorkspaceAssessment::Attached(_)
        ));
        assert_eq!(
            env.jj(
                &root,
                &["--ignore-working-copy", "workspace", "root", "--name", "x"]
            ),
            registered_before,
            "the registered path is unchanged, so a path comparison still passes"
        );
        let recovery = operations::Recovery::from_heads(&jujutsu::read_op_heads(&ctx).unwrap());
        ctx.set_phase_hook(|_| {});

        // The first action on X is make_head's live `jj new`: it would both
        // snapshot Y's pending file and move Y's @ if the handle were accepted.
        let result = fast_forward(
            &ctx,
            WsRef {
                ws: &ws,
                info: &info,
            },
            "ahead",
            &ahead,
            None,
            &recovery,
        );
        assert_eq!(op_log(), before_log, "the live call must not reach jj");
        assert_eq!(
            y_head(),
            before_head,
            "Y's @ must not be rewritten or advanced"
        );
        assert!(
            env.jj(
                &root,
                &[
                    "--ignore-working-copy",
                    "file",
                    "list",
                    "--revision",
                    "y@",
                    "pending"
                ]
            )
            .is_empty(),
            "Y's pending file must stay unsnapshotted"
        );
        assert_eq!(
            fs::read(x.join("pending")).unwrap(),
            b"Y's unsnapshotted edit\n"
        );
        let err = result.expect_err("fast-forward must refuse the replaced workspace");
        assert!(workspace_link::is_identity_refusal(&err), "{err:#}");
        assert_eq!(
            format!("{err:#}"),
            format!(
                "fast-forward failed: the directory at {} is no longer the workspace x that was assessed; it was replaced",
                render_path(&x)
            )
        );
        assert_eq!(
            ctx.proofs_taken(),
            1,
            "the first workspace-live proof must refuse"
        );
    }

    #[test]
    fn post_op_stale_refuses_a_workspace_repointed_after_assessment() {
        let fixture = freshness_fixture();
        let workspace = fixture
            .ctx
            .assess_workspace("source", WorkspaceRoot::Resolved(&fixture.source))
            .unwrap()
            .unwrap();
        let only = std::slice::from_ref(&workspace);
        // Positive control: the live scan does snapshot this workspace.
        let before = fixture_op_head(&fixture.env, fixture.ctx.root());
        fs::write(fixture.source.join("pending"), b"first edit\n").unwrap();
        assert_eq!(post_op_stale(&fixture.ctx, only, &[]), Vec::<String>::new());
        assert_ne!(fixture_op_head(&fixture.env, fixture.ctx.root()), before);

        fs::write(fixture.source.join("pending"), b"second edit\n").unwrap();
        let other_before = fixture_op_log(&fixture.env, &fixture.other);
        repoint_workspace(&fixture.source, &fixture.other);

        let warnings = post_op_stale(&fixture.ctx, only, &[]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        // This is the tail's check. The builder's fallback instead says that
        // the post-operation staleness scan could not complete.
        assert!(
            warnings[0].starts_with("source (not re-checked: workspace source at "),
            "the tail itself must refuse: {warnings:?}"
        );
        assert_different_repository(&warnings[0], &fixture.other);
        assert_eq!(fixture_op_log(&fixture.env, &fixture.other), other_before);
    }

    #[test]
    fn resolve_predicted_stale_refuses_a_workspace_repointed_after_assessment() {
        let fixture = freshness_fixture();
        let workspace = fixture
            .ctx
            .assess_workspace("source", WorkspaceRoot::Resolved(&fixture.source))
            .unwrap()
            .unwrap();
        let only = std::slice::from_ref(&workspace);
        let predicted = ["source".to_string()];
        // Rewrite source's tree from the default workspace without updating
        // source's checkout. A description-only rewrite does not make it stale.
        let make_stale = |content: &[u8]| {
            fs::write(fixture.ctx.root().join("tree-change"), content).unwrap();
            fixture.env.jj(
                fixture.ctx.root(),
                &["restore", "--from", "@", "--into", "source@", "tree-change"],
            );
            let status = fixture.env.jj_output(&fixture.source, &["status"]);
            let stderr = String::from_utf8_lossy(&status.stderr);
            assert!(
                !status.status.success() && stderr.contains("The working copy is stale"),
                "the tree rewrite must leave source stale: {stderr}"
            );
        };
        make_stale(b"first tree\n");
        let warnings = resolve_predicted_stale(&fixture.ctx, &predicted, only);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            fs::read(fixture.source.join("tree-change")).unwrap(),
            b"first tree\n",
            "the unrepointed control must actually materialize the rewritten tree"
        );
        // A successful live status proves the checkout is no longer stale.
        fixture.env.jj(&fixture.source, &["status"]);

        make_stale(b"second tree\n");
        let other_before = fixture_op_log(&fixture.env, &fixture.other);
        repoint_workspace(&fixture.source, &fixture.other);

        let warnings = resolve_predicted_stale(&fixture.ctx, &predicted, only);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        // The builder's fallback says "could not resolve", not "did not".
        assert!(
            warnings[0].starts_with("did not resolve staleness for source: workspace source at "),
            "the tail itself must refuse: {warnings:?}"
        );
        assert_different_repository(&warnings[0], &fixture.other);
        assert_eq!(fixture_op_log(&fixture.env, &fixture.other), other_before);
    }

    #[test]
    fn restore_refuses_a_workspace_repointed_after_capture_for_both_roles() {
        use finder_xattrs::{FINDER_INFO_XATTR, XattrGuard, get_xattr, set_xattr};

        for involved in [false, true] {
            let fixture = freshness_fixture();
            let file = fixture.source.join("finder-alias");
            let content = b"unchanged alias content\n";
            fs::write(&file, content).unwrap();
            let mut info = vec![0; 32];
            info[..8].copy_from_slice(b"alisMACS");
            info[8] = 0x80;
            set_xattr(&file, FINDER_INFO_XATTR, &info).unwrap();
            fixture.env.jj(&fixture.source, &["status"]);
            let workspace = fixture
                .ctx
                .assess_workspace("source", WorkspaceRoot::Resolved(&fixture.source))
                .unwrap()
                .unwrap();
            let only = std::slice::from_ref(&workspace);
            let roles = if involved { vec!["source"] } else { vec![] };
            let guard = XattrGuard::capture(&fixture.ctx, only, &roles, true).unwrap();

            // Prove this capture can restore real metadata to a fresh inode.
            fs::remove_file(&file).unwrap();
            fs::write(&file, content).unwrap();
            let restored = guard.restore(&fixture.ctx, only);
            assert!(restored.warnings.is_empty(), "{restored:?}");
            assert!(restored.involved_failures.is_empty(), "{restored:?}");
            assert_eq!(get_xattr(&file, FINDER_INFO_XATTR).unwrap(), Some(info));
            fs::remove_file(&file).unwrap();
            fs::write(&file, content).unwrap();
            assert_eq!(get_xattr(&file, FINDER_INFO_XATTR).unwrap(), None);

            let other_before = fixture_op_log(&fixture.env, &fixture.other);
            repoint_workspace(&fixture.source, &fixture.other);
            let report = guard.restore(&fixture.ctx, only);
            let refusals = if involved {
                assert!(report.warnings.is_empty(), "{report:?}");
                &report.involved_failures
            } else {
                assert!(report.involved_failures.is_empty(), "{report:?}");
                &report.warnings
            };
            assert_eq!(refusals.len(), 1, "{report:?}");
            // Removing restore's entry loop still refuses per file, but under
            // "stopped handling Finder metadata". Pin the entry loop itself.
            assert!(
                refusals[0]
                    .starts_with("did not restore Finder metadata in source: workspace source at "),
                "the restore entry check must refuse: {report:?}"
            );
            assert_different_repository(&refusals[0], &fixture.other);
            assert_eq!(get_xattr(&file, FINDER_INFO_XATTR).unwrap(), None);
            assert_eq!(fixture_op_log(&fixture.env, &fixture.other), other_before);
        }
    }

    fn assert_update_identity_error(
        errors: &[types::PostOperationError],
        name: &str,
        workspace: &Path,
        other: &Path,
    ) {
        let Some(types::PostOperationError::Message(message)) = errors.first() else {
            panic!("the trailing update must return a post-operation identity error: {errors:?}");
        };
        // The update's unwrapped identity refusal comes first, before restore's
        // separately contextualized refusal. Accepting any error here would
        // pass when only the later Finder-metadata check noticed the repoint.
        assert!(
            message.starts_with(&format!(
                "workspace {name} at {} is no longer usable as a workspace of this repository: ",
                render_path(workspace)
            )),
            "the update itself must refuse: {errors:?}"
        );
        assert_different_repository(message, other);
    }

    fn post_operation_fixture() -> FreshnessFixture {
        let fixture = freshness_fixture();
        // Empty workspaces can be classified as trivial even with a description.
        // Real files make both heads nontrivial and leave no cleanup after the
        // operation's last mutation, before the command's trailing update.
        for (name, path) in [("source", &fixture.source), ("target", &fixture.target)] {
            fs::write(path.join(format!("from-{name}")), format!("{name} work\n")).unwrap();
            fixture.env.jj(path, &["status"]);
        }
        fixture
    }

    // Exercise the command's protection phase followed by its close operation,
    // retaining the recovery value across the boundary where late edits arrive.
    fn prepare_recovery_close(f: &FreshnessFixture) -> ExecutionFreshness {
        let validated = detect_sync_mode(&f.ctx, "source", "target").unwrap();
        prepare_execution_freshness(
            &f.ctx, &validated, "source", &f.source, "target", &f.target, true, true, None, true,
            None,
        )
        .unwrap()
    }

    fn fail_recovery_close(f: &FreshnessFixture, fresh: &ExecutionFreshness) -> anyhow::Error {
        operations::merge_close(
            &f.ctx,
            operations::WsRef {
                ws: involved_workspace(&fresh.ws_paths, "source").unwrap(),
                info: &fresh.info.src_head_info(),
            },
            operations::WsRef {
                ws: involved_workspace(&fresh.ws_paths, "target").unwrap(),
                info: &fresh.info.tgt_head_info(),
            },
            None,
            &operations::LateAdvisories::default(),
            &fresh.recovery,
        )
        .unwrap_err()
    }

    fn assert_revert_hint(error: &anyhow::Error) {
        let text = format!("{error:#}");
        assert!(
            text.contains("`jj op revert <operation>`") && text.contains("`forget workspace`"),
            "{text}"
        );
        assert!(!text.contains("jj op restore"), "{text}");
    }

    fn revert_last_forget(f: &FreshnessFixture, error: &anyhow::Error) {
        assert_revert_hint(error);
        let forget = fixture_op_head(&f.env, f.ctx.root());
        f.env.jj(
            f.ctx.root(),
            &["--ignore-working-copy", "op", "revert", &forget],
        );
    }

    fn assert_merge_builder_refused(error: &anyhow::Error, f: &FreshnessFixture) {
        assert!(
            crate::workspace_link::is_identity_refusal(error),
            "{error:#}"
        );
        assert!(!jj_utils::after_change(error), "{error:#}");
        let text = format!("{error:#}");
        assert!(text.starts_with("merge failed"), "{text}");
        assert!(text.contains("workspace target at"), "{text}");
        assert_different_repository(&text, &f.other);
    }

    fn recorded_target_commit(f: &FreshnessFixture) -> String {
        f.env.jj(
            f.ctx.root(),
            &[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "--revision",
                "target@",
                "--template",
                "commit_id",
            ],
        )
    }

    fn assert_source_registered(f: &FreshnessFixture, registered: bool) {
        let names = f.env.jj(
            f.ctx.root(),
            &[
                "--ignore-working-copy",
                "workspace",
                "list",
                "--template",
                r#"name ++ "\n""#,
            ],
        );
        assert_eq!(
            names.lines().any(|name| name == "source"),
            registered,
            "{names}"
        );
    }

    fn refuse_merge_after_forget(f: &mut FreshnessFixture, late_edit: bool) {
        let registry = std::sync::Mutex::new(f.env.jj_cmd(
            f.ctx.root(),
            &[
                "--ignore-working-copy",
                "workspace",
                "list",
                "--template",
                r#"name ++ "\n""#,
            ],
        ));
        let source = f.source.clone();
        let target = f.target.clone();
        let other = f.other.clone();
        f.ctx.set_phase_hook(move |n| {
            if late_edit && n == 0 {
                fs::write(source.join("late-edit"), "arrived after freshness\n").unwrap();
            }
            // Follow the actual forget, not a proof count: these restore tests
            // must still reach the merge refusal if capture moves too early.
            // This helper is not used by the divergent-head test, whose hook
            // must not run a jj read that would reconcile the heads.
            let output = registry.lock().unwrap().output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            if !String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .any(|name| name == "source")
            {
                repoint_workspace(&target, &other);
            }
        });
    }

    #[test]
    fn reverting_the_forget_preserves_protection_snapshots() {
        let mut f = post_operation_fixture();
        let bystander = f.env.path().join("bystander");
        f.env.jj(
            f.ctx.root(),
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "bystander",
                "--message",
                "bystander work",
                bystander.to_str().unwrap(),
            ],
        );
        let before = fixture_op_head(&f.env, f.ctx.root());
        fs::write(bystander.join("protected-edit"), "captured by protection\n").unwrap();
        let target_before = recorded_target_commit(&f);
        let fresh = prepare_recovery_close(&f);
        let protected = fixture_op_head(&f.env, f.ctx.root());
        assert_ne!(
            before, protected,
            "the protection snapshot must change the operation"
        );
        refuse_merge_after_forget(&mut f, false);
        let error = fail_recovery_close(&f, &fresh);
        assert_merge_builder_refused(&error, &f);
        assert_source_registered(&f, false);
        revert_last_forget(&f, &error);
        assert_source_registered(&f, true);
        assert_eq!(recorded_target_commit(&f), target_before);
        assert_eq!(
            f.env.jj(
                f.ctx.root(),
                &[
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "--revision",
                    "bystander@",
                    "protected-edit",
                ]
            ),
            "captured by protection"
        );
    }

    #[test]
    fn the_hint_preserves_an_edit_snapshotted_after_freshness() {
        let mut f = post_operation_fixture();
        let fresh = prepare_recovery_close(&f);
        refuse_merge_after_forget(&mut f, true);
        let error = fail_recovery_close(&f, &fresh);
        assert_merge_builder_refused(&error, &f);
        assert_source_registered(&f, false);
        revert_last_forget(&f, &error);
        assert_source_registered(&f, true);
        assert_eq!(
            f.env.jj(
                f.ctx.root(),
                &[
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "--revision",
                    "source@",
                    "late-edit",
                ]
            ),
            "arrived after freshness"
        );
    }

    #[test]
    fn a_divergent_head_at_capture_still_allows_reverting_the_forget() {
        let mut f = post_operation_fixture();
        let earlier = fixture_op_head(&f.env, f.ctx.root());
        f.env
            .jj(f.ctx.root(), &["describe", "--message", "main operation"]);
        let fresh = prepare_recovery_close(&f);
        let sibling = std::sync::Mutex::new(f.env.jj_cmd(
            f.ctx.root(),
            &[
                "--ignore-working-copy",
                "--at-operation",
                &earlier,
                "describe",
                "--message",
                "sibling operation",
            ],
        ));
        let target = f.target.clone();
        let other = f.other.clone();
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let record = fired.clone();
        f.ctx.set_phase_hook(move |n| {
            // Stale probe, snapshot, and the source-head check precede capture's ctx.repo_dir() proof.
            // No jj command may load the heads between this injection and capture:
            // it would reconcile them (jj 0.48.0, `cli/src/cli_util.rs:859-883`).
            if n == 6 {
                let output = sibling.lock().unwrap().output().unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                record.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if n == 10 {
                repoint_workspace(&target, &other);
            }
        });
        let error = fail_recovery_close(&f, &fresh);
        assert_merge_builder_refused(&error, &f);
        assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(fresh.recovery.observed_head_count(), Some(2));
        assert_revert_hint(&error);
    }

    #[test]
    fn an_identity_failure_at_capture_stops_the_command() {
        let mut f = post_operation_fixture();
        let fresh = prepare_recovery_close(&f);
        let protected = jujutsu::read_op_heads(&f.ctx).unwrap();
        let pointer = f.ctx.root().join(".jj/repo");
        let original = fs::read_link(&pointer).unwrap();
        let replacement = f.other.join(".jj/repo");
        f.ctx.set_phase_hook(move |n| {
            if n == 6 || n == 7 {
                fs::remove_file(&pointer).unwrap();
                symlink(if n == 6 { &replacement } else { &original }, &pointer).unwrap();
            }
        });
        let error = fail_recovery_close(&f, &fresh);
        assert_eq!(
            f.ctx.proofs_taken(),
            7,
            "capture must stop at its first proof: {error:#}"
        );
        assert!(workspace_link::is_identity_refusal(&error), "{error:#}");
        assert_eq!(
            format!("{error:#}"),
            format!(
                "forget failed: repository identity changed: the repository directory {} belongs to a different repository",
                render_path(&f.other.join(".jj/repo").canonicalize().unwrap()),
            )
        );
        assert_eq!(fresh.recovery.observed_head_count(), None);
        // The next proof restores the pointer, exposing any swallowed capture error.
        assert_eq!(jujutsu::read_op_heads(&f.ctx).unwrap(), protected);
        assert_source_registered(&f, true);
    }

    struct OperationRefusalFixture {
        recovery: operations::Recovery,
        recovery_op: jujutsu::OpHeadId,
        fixture: FreshnessFixture,
        source: AssessedWorkspace,
        target: AssessedWorkspace,
        source_info: jj_utils::WorkspaceHeadInfo,
        target_info: jj_utils::WorkspaceHeadInfo,
        lca: String,
    }

    impl OperationRefusalFixture {
        fn new() -> Self {
            let fixture = post_operation_fixture();
            let info = detect_sync_mode(&fixture.ctx, "source", "target").unwrap();
            let source = fixture
                .ctx
                .assess_workspace("source", WorkspaceRoot::Resolved(&fixture.source))
                .unwrap()
                .unwrap();
            let target = fixture
                .ctx
                .assess_workspace("target", WorkspaceRoot::Resolved(&fixture.target))
                .unwrap()
                .unwrap();
            Self {
                // These retained tests target dispatch/after-change boundaries.
                // Arm before installing their hook to keep those proof indices;
                // the recovery tests above exercise lazy arming itself.
                recovery: operations::Recovery::from_heads(
                    &jujutsu::read_op_heads(&fixture.ctx).unwrap(),
                ),
                recovery_op: info.op_head.clone(),
                source,
                target,
                source_info: info.src_head_info(),
                target_info: info.tgt_head_info(),
                lca: info.lca,
                fixture,
            }
        }

        fn src(&self) -> operations::WsRef<'_> {
            operations::WsRef {
                ws: &self.source,
                info: &self.source_info,
            }
        }

        fn squash_range(&self) -> jj_utils::SquashRange {
            jj_utils::resolve_squash_range(
                &self.fixture.ctx,
                "source",
                &self.lca,
                &self.source_info.effective_head,
            )
            .unwrap()
        }

        fn squash(
            &self,
            range: &jj_utils::SquashRange,
        ) -> anyhow::Result<operations::OperationOutcome> {
            operations::squash(
                &self.fixture.ctx,
                self.src(),
                self.tgt(),
                range,
                None,
                &self.recovery,
            )
        }

        fn recovery_hint(&self) -> String {
            format!(
                " (jj op restore {} undoes this command and later changes, \
                 including saved file edits)",
                &self.recovery_op.as_str()[..12]
            )
        }

        fn tgt(&self) -> operations::WsRef<'_> {
            operations::WsRef {
                ws: &self.target,
                info: &self.target_info,
            }
        }

        fn refuse_at(
            &mut self,
            root: PathBuf,
            proof: usize,
        ) -> std::sync::Arc<std::sync::Mutex<Vec<usize>>> {
            let fired = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let record = fired.clone();
            let pointer = root.join(".jj/repo");
            let replacement = self.fixture.other.join(".jj/repo");
            self.fixture.ctx.set_phase_hook(move |n| {
                if n == proof {
                    fs::remove_file(&pointer).unwrap();
                    symlink(&replacement, &pointer).unwrap();
                    record.lock().unwrap().push(n);
                }
            });
            fired
        }

        fn assert_proof(&self, fired: &std::sync::Mutex<Vec<usize>>, proof: usize) {
            assert_eq!(*fired.lock().unwrap(), vec![proof]);
            assert_eq!(self.fixture.ctx.proofs_taken(), proof + 1);
        }

        fn assert_workspace_refusal(
            &self,
            error: &anyhow::Error,
            step: &str,
            workspace: &AssessedWorkspace,
            after: bool,
        ) {
            assert!(workspace_link::is_identity_refusal(error), "{error:#}");
            assert_eq!(jj_utils::after_change(error), after, "{error:#}");
            let marker = if after {
                "after creating the new revision: "
            } else {
                ""
            };
            let refusal = format!(
                "workspace {} at {} is no longer usable as a workspace of this repository: ",
                workspace.name(),
                render_path(workspace.root())
            );
            let text = format!("{error:#}");
            assert!(
                text.starts_with(&format!(
                    "{step} failed{}: {marker}{refusal}",
                    self.recovery_hint()
                )),
                "{text}"
            );
            assert_different_repository(&text, &self.fixture.other);
        }

        fn assert_repo_refusal(&self, error: &anyhow::Error, context: &str) {
            assert!(!jj_utils::after_change(error));
            assert!(error.downcast_ref::<jujutsu::JjCommandError>().is_none());
            // Pin the original guard's bytes without taking another proof.
            assert_eq!(
                format!("{error:#}"),
                format!(
                    "{context}: repository identity changed: the repository directory {} belongs to a different repository",
                    render_path(&self.fixture.other.join(".jj/repo").canonicalize().unwrap())
                )
            );
            assert!(workspace_link::is_identity_refusal(error), "{error:#}");
        }
    }

    #[test]
    fn operation_refusal_make_head_anchor_readback_keeps_undo_hint() {
        let mut f = OperationRefusalFixture::new();
        let before = fixture_op_log(&f.fixture.env, &f.fixture.source);
        // 0 creates the revision; 1 is the anchor's read-back proof.
        let fired = f.refuse_at(f.fixture.ctx.root().to_path_buf(), 1);
        let error = operations::fast_forward(
            &f.fixture.ctx,
            f.src(),
            "target",
            &f.target_info,
            None,
            &f.recovery,
        )
        .unwrap_err();
        f.assert_proof(&fired, 1);
        assert_ne!(fixture_op_log(&f.fixture.env, &f.fixture.source), before);
        assert!(jj_utils::after_change(&error), "{error:#}");
        assert_eq!(
            format!("{error:#}"),
            format!(
                "fast-forward failed{}: after creating the new revision: repository identity changed: the repository directory {} belongs to a different repository",
                f.recovery_hint(),
                render_path(&f.fixture.other.join(".jj/repo").canonicalize().unwrap())
            )
        );
        assert!(workspace_link::is_identity_refusal(&error), "{error:#}");
    }

    #[test]
    fn operation_refusal_make_head_after_new_keeps_undo_hint() {
        let mut f = OperationRefusalFixture::new();
        let before = fixture_op_log(&f.fixture.env, f.fixture.ctx.root());
        // 0 creates the revision; 1 is the workspace metaedit builder.
        let fired = f.refuse_at(f.fixture.source.clone(), 1);
        let error = operations::fast_forward(
            &f.fixture.ctx,
            f.src(),
            "target",
            &f.target_info,
            Some("Test <test@example.com>"),
            &f.recovery,
        )
        .unwrap_err();
        f.assert_workspace_refusal(&error, "fast-forward", &f.source, true);
        f.assert_proof(&fired, 1);
        assert_ne!(fixture_op_log(&f.fixture.env, f.fixture.ctx.root()), before);
    }

    #[test]
    fn operation_refusal_new_merge_metaedit_keeps_undo_hint() {
        assert_merge_after_change(Some("Test <test@example.com>"));
    }

    #[test]
    fn operation_refusal_new_merge_readback_keeps_undo_hint() {
        assert_merge_after_change(None);
    }

    fn assert_merge_after_change(author: Option<&str>) {
        let mut f = OperationRefusalFixture::new();
        let before = fixture_op_log(&f.fixture.env, f.fixture.ctx.root());
        // 0–1 check refs, 2 creates the merge, 3 is metaedit or read-back.
        let fired = f.refuse_at(f.fixture.source.clone(), 3);
        let error =
            operations::merge(&f.fixture.ctx, f.src(), f.tgt(), author, &f.recovery).unwrap_err();
        f.assert_workspace_refusal(&error, "merge", &f.source, true);
        f.assert_proof(&fired, 3);
        assert_ne!(fixture_op_log(&f.fixture.env, f.fixture.ctx.root()), before);
    }

    #[test]
    fn operation_refusal_fast_forward_close_after_forget_keeps_undo_hint() {
        let mut f = OperationRefusalFixture::new();
        // 0 stale check, 1 source snapshot, 2-4 operation head, 5 source head,
        // 6 forget, 7-9 operation head, 10 operations since, 11 source head at the
        // forget, 12–13 check refs, 14 dispatches the guarded edit.
        let fired = f.refuse_at(f.fixture.target.clone(), 14);
        let error = operations::fast_forward_close(
            &f.fixture.ctx,
            f.src(),
            &f.target,
            &f.target_info,
            &operations::LateAdvisories::default(),
            &f.recovery,
        )
        .unwrap_err();
        assert!(workspace_link::is_identity_refusal(&error), "{error:#}");
        assert_different_repository(&format!("{error:#}"), &f.fixture.other);
        assert_revert_hint(&error);
        f.assert_proof(&fired, 14);
        let names = f.fixture.env.jj(
            f.fixture.ctx.root(),
            &[
                "--ignore-working-copy",
                "workspace",
                "list",
                "--template",
                "name ++ \"\\n\"",
            ],
        );
        assert!(!names.lines().any(|name| name == "source"));
    }

    #[test]
    fn a_forget_warning_survives_a_later_merge_failure() {
        use std::os::unix::fs::PermissionsExt as _;
        let mut f = OperationRefusalFixture::new();
        let env = &f.fixture.env;
        env.jj(f.fixture.ctx.root(), &["git", "colocation", "enable"]);
        env.jj(&f.fixture.source, &["git", "colocation", "enable"]);
        let git = env
            .audited_utility(Path::new("/bin/sh"), env.path(), &["-c", "command -v git"])
            .output()
            .unwrap();
        assert!(git.status.success());
        let git = String::from_utf8(git.stdout).unwrap();
        let script = env.path().join("fixture-git");
        fs::write(&script, format!(
            "#!/bin/sh\nprevious=\nfor arg do\n  if [ \"$previous\" = worktree ] && [ \"$arg\" = prune ]; then\n    printf '%s\\n' 'fixture prune refused' >&2\n    exit 1\n  fi\n  previous=$arg\ndone\nexec '{}' \"$@\"\n", git.trim().replace('\'', "'\\''")
        )).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        env.add_config(&format!(
            "[git]\nexecutable-path = {:?}\n",
            script.to_str().unwrap()
        ));
        let link = f.fixture.source.join(".git");
        let target = f.fixture.target.clone();
        let other = f.fixture.other.clone();
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let record = fired.clone();
        f.fixture.ctx.set_phase_hook(move |_| {
            if !link.exists() && !record.swap(true, std::sync::atomic::Ordering::SeqCst) {
                repoint_workspace(&target, &other);
            }
        });
        let error = close::close(&close::CloseParams {
            ctx: &f.fixture.ctx,
            source_name: "source",
            source_path: &f.fixture.source,
            target_name: "target",
            target_path: &f.fixture.target,
            target_change_id: "",
            method: types::CloseMethod::Merge,
            delete_files: false,
            bookmark_action: types::BookmarkAction::NoAction,
            bookmarks: vec![],
            revisions: &[],
            workspace_path_template: "",
            repo_name: "repo",
            author: None,
            preserve_finder_xattrs: true,
        })
        .err()
        .expect("the merge builder must refuse");
        let text = format!("{error:#}");
        assert!(fired.load(std::sync::atomic::Ordering::SeqCst), "{text}");
        assert!(
            text.contains("merge failed") && text.contains("belongs to a different repository"),
            "{text}"
        );
        assert!(
            text.contains("jj: ") && text.contains("fixture prune refused"),
            "{text}"
        );
    }

    #[test]
    fn operation_refusal_rebase_before_dispatch_omits_undo_hint() {
        let mut f = OperationRefusalFixture::new();
        let before = fixture_op_log(&f.fixture.env, &f.fixture.other);
        // Resolving the rebase's source set is the operation's first call, at
        // proof 0, and is attributed to the rebase step.
        let fired = f.refuse_at(f.fixture.ctx.root().to_path_buf(), 0);
        let error = operations::rebase(
            &f.fixture.ctx,
            &f.source_info,
            f.tgt(),
            &f.lca,
            None,
            &f.recovery,
        )
        .unwrap_err();
        f.assert_repo_refusal(&error, "rebase failed");
        f.assert_proof(&fired, 0);
        assert_eq!(fixture_op_log(&f.fixture.env, &f.fixture.other), before);
    }

    #[test]
    fn operation_refusal_squash_before_dispatch_omits_undo_hint() {
        let mut f = OperationRefusalFixture::new();
        let range = f.squash_range();
        // 0 target snapshot; 1 descriptions; 2-4 the squash range again
        // (workspaces, revisions, destination); 5 other workspace names
        // for the guard; 6 the squash step's builder.
        let fired = f.refuse_at(f.fixture.ctx.root().to_path_buf(), 6);
        let error = f.squash(&range).unwrap_err();
        f.assert_repo_refusal(&error, "squash failed");
        f.assert_proof(&fired, 6);
    }

    #[test]
    fn operation_refusal_forget_before_dispatch_omits_undo_hint() {
        let mut f = OperationRefusalFixture::new();
        // A close's first change: 0 stale check, 1 source snapshot, 2-4 operation
        // head, 5 source head, 6 forget.
        let fired = f.refuse_at(f.fixture.ctx.root().to_path_buf(), 6);
        let error = operations::fast_forward_close(
            &f.fixture.ctx,
            f.src(),
            &f.target,
            &f.target_info,
            &operations::LateAdvisories::default(),
            &f.recovery,
        )
        .unwrap_err();
        f.assert_repo_refusal(&error, "forget failed");
        f.assert_proof(&fired, 6);
    }

    #[test]
    fn operation_refusal_squash_recheck_has_no_undo_hint() {
        let mut f = OperationRefusalFixture::new();
        let range = f.squash_range();
        // 0 target snapshot, 1 descriptions, 2 the squash range's workspace list
        // refuses.
        let fired = f.refuse_at(f.fixture.ctx.root().to_path_buf(), 2);
        let error = f.squash(&range).unwrap_err();
        f.assert_repo_refusal(&error, "resolve squash range");
        f.assert_proof(&fired, 2);
    }

    #[test]
    fn operation_refusal_squash_close_after_forget_keeps_undo_hint() {
        let mut f = OperationRefusalFixture::new();
        let range = f.squash_range();
        // 0-2 the squash range again; 3 descriptions; 4 stale check; 5 snapshot;
        // 6-8 operation head; 9 source head; 10 forget; 11-15 the source head since
        // 6; 16 the check for workspaces that moved; 17-19 the squash range again;
        // 20 registered names for the guard, 21 the squash builder refuses.
        let fired = f.refuse_at(f.fixture.ctx.root().to_path_buf(), 21);
        let error = operations::squash_close(
            &f.fixture.ctx,
            f.src(),
            f.tgt(),
            &range,
            None,
            &operations::LateAdvisories::default(),
            &f.recovery,
        )
        .unwrap_err();
        assert!(workspace_link::is_identity_refusal(&error), "{error:#}");
        assert_revert_hint(&error);
        f.assert_proof(&fired, 21);
    }

    /// The source gained a commit after the plan was made: every close that
    /// integrates it refuses while the source is still registered.
    #[test]
    fn a_close_refuses_before_the_forget_when_the_source_moved() {
        type Close = fn(&OperationRefusalFixture) -> anyhow::Error;
        let closes: [(&str, Close); 3] = [
            ("merge", |f| {
                operations::merge_close(
                    &f.fixture.ctx,
                    f.src(),
                    f.tgt(),
                    None,
                    &operations::LateAdvisories::default(),
                    &f.recovery,
                )
                .unwrap_err()
            }),
            ("squash", |f| {
                operations::squash_close(
                    &f.fixture.ctx,
                    f.src(),
                    f.tgt(),
                    &f.squash_range(),
                    None,
                    &operations::LateAdvisories::default(),
                    &f.recovery,
                )
                .unwrap_err()
            }),
            ("fast-forward", |f| {
                operations::fast_forward_close(
                    &f.fixture.ctx,
                    f.src(),
                    &f.target,
                    &f.target_info,
                    &operations::LateAdvisories::default(),
                    &f.recovery,
                )
                .unwrap_err()
            }),
        ];
        for (method, close) in closes {
            let f = OperationRefusalFixture::new();
            let env = &f.fixture.env;
            env.jj(&f.fixture.source, &["new", "--message", "late work"]);
            let before = fixture_op_log(env, f.fixture.ctx.root());
            let error = format!("{:#}", close(&f));
            assert!(error.contains("please retry"), "{method}: {error}");
            assert!(!error.contains("forgotten"), "{method}: {error}");
            assert_eq!(
                fixture_op_log(env, f.fixture.ctx.root()),
                before,
                "{method}"
            );
            assert_source_registered(&f.fixture, true);
        }
    }

    #[test]
    fn operation_refusal_dispatched_rebase_failure_keeps_undo_hint() {
        let mut f = OperationRefusalFixture::new();
        // Well-formed, so it passes `MutationRev` and reaches jj, which rejects it.
        // Not `z`×32: that is the root commit's change id.
        let missing = "y".repeat(32);
        f.target_info.effective_head = missing.clone();
        f.fixture.ctx.set_phase_hook(|_| {});
        let error = operations::rebase(
            &f.fixture.ctx,
            &f.source_info,
            f.tgt(),
            &f.lca,
            None,
            &f.recovery,
        )
        .unwrap_err();
        assert!(
            error.downcast_ref::<jujutsu::JjCommandError>().is_some(),
            "{error:#}"
        );
        assert!(!crate::workspace_link::is_identity_refusal(&error));
        assert!(!jj_utils::after_change(&error));
        let text = format!("{error:#}");
        assert!(
            text.starts_with(&format!("rebase failed{}: ", f.recovery_hint())),
            "{text}"
        );
        assert!(text.contains(&missing), "{text}");
        assert_eq!(
            f.fixture.ctx.proofs_taken(),
            2,
            "the source resolution and the builder passed, and jj rejected the revision"
        );
    }

    // Command tests live here to reuse the private real-repository fixture and
    // the tail-refusal assertions above.
    #[test]
    fn sync_trailing_update_refuses_a_workspace_repointed_after_the_body() {
        use std::sync::{Arc, Mutex};

        let FreshnessFixture {
            env,
            mut ctx,
            source,
            target,
            other,
        } = post_operation_fixture();
        let env = Arc::new(env);
        // Both heads are described, nontrivial siblings: sync merges, steps
        // source, then steps target, with no trivial-head cleanup afterwards.
        let info = detect_sync_mode(&ctx, "source", "target").unwrap();
        assert_ne!(info.src_effective_head, info.lca);
        assert_ne!(info.tgt_effective_head, info.lca);
        assert!(info.src_trivial_id.is_none() && info.tgt_trivial_id.is_none());
        let other_before = fixture_op_log(&env, &other);
        let root = ctx.root().to_path_buf();
        let heads_dir = root.join(".jj/repo/op_heads/heads");
        let observed_head = Mutex::new(fixture_op_head(&env, &root));
        let repointed_at = Arc::new(Mutex::new(None));
        let fired = Arc::clone(&repointed_at);
        let hook_env = Arc::clone(&env);
        let pointer_root = source.clone();
        let replacement = other.clone();
        let original_target = info.tgt_actual_head;
        ctx.set_phase_hook(move |n| {
            if fired.lock().unwrap().is_some() {
                return;
            }
            // Only query after an op-head change, and use TestEnv directly:
            // invoking a context builder here would recursively take proofs.
            let heads: Vec<_> = fs::read_dir(&heads_dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(heads.len(), 1);
            let mut previous = observed_head.lock().unwrap();
            if heads[0] == *previous {
                return;
            }
            previous.clone_from(&heads[0]);
            drop(previous);
            let target_head = hook_env.jj(
                &root,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "--revision",
                    "target@",
                    "--template",
                    "change_id",
                ],
            );
            if target_head != original_target {
                // Target moves only in the body's final mutation. The next
                // proof belongs to the trailing update of source.
                repoint_workspace(&pointer_root, &replacement);
                *fired.lock().unwrap() = Some(n);
            }
        });

        let outcome = sync::sync(&sync::SyncParams {
            ctx: &ctx,
            source_name: "source",
            source_path: &source,
            target_name: "target",
            target_path: &target,
            workspace_path_template: "",
            repo_name: "repo-a",
            author: None,
            preserve_finder_xattrs: true,
        })
        .unwrap();
        let crate::operations::SyncOutcome::Done {
            post_errors,
            merge_id,
            ..
        } = outcome
        else {
            panic!("sync must finish its mutating body: {outcome:?}");
        };
        assert!(merge_id.is_some(), "the diverged heads must have merged");
        let proof = repointed_at
            .lock()
            .unwrap()
            .expect("the body must move target");
        assert!(ctx.proofs_taken() > proof);
        assert_update_identity_error(&post_errors, "source", &source, &other);
        assert_eq!(fixture_op_log(&env, &other), other_before);
    }

    #[test]
    fn close_trailing_update_refuses_a_workspace_repointed_after_the_body() {
        use std::sync::{Arc, Mutex};

        let FreshnessFixture {
            env,
            mut ctx,
            source,
            target,
            other,
        } = post_operation_fixture();
        // Nontrivial heads avoid trivial-head cleanup after the final edit.
        // Only that edit can materialize source's marker in target.
        env.jj(
            &source,
            &["rebase", "--source", "source@", "--onto", "target@"],
        );
        let info = detect_sync_mode(&ctx, "source", "target").unwrap();
        assert!(info.src_trivial_id.is_none() && info.tgt_trivial_id.is_none());
        let marker = target.join("from-source");
        assert!(!marker.exists());
        let other_before = fixture_op_log(&env, &other);
        let repointed_at = Arc::new(Mutex::new(None));
        let fired = Arc::clone(&repointed_at);
        let pointer_root = target.clone();
        let replacement = other.clone();
        ctx.set_phase_hook(move |n| {
            if fired.lock().unwrap().is_none() && marker.is_file() {
                // The body has forgotten source and edited target. With no
                // trivial heads, its next proof is the trailing target update.
                repoint_workspace(&pointer_root, &replacement);
                *fired.lock().unwrap() = Some(n);
            }
        });

        let outcome = close::close(&close::CloseParams {
            ctx: &ctx,
            source_name: "source",
            source_path: &source,
            target_name: "target",
            target_path: &target,
            target_change_id: &info.tgt_effective_head,
            method: types::CloseMethod::FastForward,
            delete_files: false,
            bookmark_action: types::BookmarkAction::NoAction,
            bookmarks: Vec::new(),
            revisions: &[],
            workspace_path_template: "",
            repo_name: "repo-a",
            author: None,
            preserve_finder_xattrs: true,
        })
        .unwrap();
        assert_eq!(
            outcome.resolved_operation,
            Operation::FastForwardTargetClose
        );
        assert_eq!(
            fs::read(target.join("from-source")).unwrap(),
            b"source work\n"
        );
        let workspaces = env.jj(
            ctx.root(),
            &[
                "--ignore-working-copy",
                "workspace",
                "list",
                "--template",
                r#"name ++ "\n""#,
            ],
        );
        assert!(!workspaces.lines().any(|name| name == "source"));
        let proof = repointed_at
            .lock()
            .unwrap()
            .expect("the body must edit target");
        assert!(ctx.proofs_taken() > proof);
        assert_update_identity_error(&outcome.post_errors, "target", &target, &other);
        assert_eq!(fixture_op_log(&env, &other), other_before);
    }

    #[test]
    fn recheck_rejects_an_involved_workspace_repointed_after_assessment() {
        // Neither the registered path nor the operation head moves.
        // Both involved roles must fail at attachment, before the lexical
        // equality shortcut in the path check can accept the repointed root.
        for name in ["source", "target"] {
            let fixture = freshness_fixture();
            let validated = detect_sync_mode(&fixture.ctx, "source", "target").unwrap();
            if let SyncMode::Error(error) = &validated.mode {
                panic!("fixture must have a real sync plan: {error}");
            }
            recheck_execution_freshness(
                &fixture.ctx,
                &validated,
                "source",
                &fixture.source,
                "target",
                &fixture.target,
                true,
                true,
                None,
            )
            .unwrap();

            let other_head = fixture_op_head(&fixture.env, &fixture.other);
            let other_store = fixture.other.join(".jj/repo");
            let repointed = if name == "source" {
                &fixture.source
            } else {
                &fixture.target
            };
            fs::write(
                repointed.join(".jj/repo"),
                other_store.as_os_str().as_encoded_bytes(),
            )
            .unwrap();

            let err = recheck_execution_freshness(
                &fixture.ctx,
                &validated,
                "source",
                &fixture.source,
                "target",
                &fixture.target,
                true,
                true,
                None,
            )
            .err()
            .expect("a repointed involved workspace must abort the recheck");
            let err = format!("{err:#}");
            assert!(
                err.starts_with(&format!("workspace {name} is part of this operation, but "))
                    && err.contains("belongs to a different repository")
                    && err.contains(&render_path(&other_store))
                    && err.contains("ji cannot capture its pending edits"),
                "the attachment failure must name {name} and its cause: {err}"
            );
            assert!(!err.contains("repo changed, please retry"), "{err}");
            assert_eq!(
                fixture_op_head(&fixture.env, fixture.ctx.root()),
                validated.op_head.as_str(),
                "repointing {name} must leave A's operation head unchanged"
            );
            assert_eq!(
                fixture_op_head(&fixture.env, &fixture.other),
                other_head,
                "refusing {name} must not mutate B"
            );
        }
    }

    #[test]
    fn recheck_refuses_a_repo_pointer_retarget_between_its_jj_calls() {
        // Uses the disposal recheck: entry proof 0, workspace-list
        // builder proof 1, source assessment proof 2, op-log builder proof 3.
        // The retarget therefore lands between two repo-root jj calls inside
        // this phase, after its entry check and the source assessment passed.
        const RETARGET_PROOF: usize = 3;
        let mut fixture = freshness_fixture();
        let validated = detect_sync_mode(&fixture.ctx, "source", "target").unwrap();
        if let SyncMode::Error(error) = &validated.mode {
            panic!("fixture must have a real sync plan: {error}");
        }
        recheck_execution_freshness(
            &fixture.ctx,
            &validated,
            "source",
            &fixture.source,
            "target",
            &fixture.target,
            false,
            false,
            None,
        )
        .unwrap();
        let pointer = fixture.ctx.root().join(".jj/repo");
        let other_store = fixture.other.join(".jj/repo");
        let replacement = other_store.clone();
        fixture.ctx.set_phase_hook(move |n| {
            if n == RETARGET_PROOF {
                fs::remove_file(&pointer).unwrap();
                symlink(&replacement, &pointer).unwrap();
            }
        });

        let err = recheck_execution_freshness(
            &fixture.ctx,
            &validated,
            "source",
            &fixture.source,
            "target",
            &fixture.target,
            false,
            false,
            None,
        )
        .err()
        .expect("the next repo-root call must refuse a mid-phase retarget");
        let err = format!("{err:#}");
        assert!(
            err.starts_with("repository identity changed:")
                && err.contains("belongs to a different repository")
                && err.contains(&render_path(&other_store)),
            "the builder's identity proof must refuse: {err}"
        );
        assert_eq!(
            fixture.ctx.proofs_taken(),
            RETARGET_PROOF + 1,
            "refusal must occur at the retarget's proof, neither before nor after it"
        );
        // Both jj calls are read-only. An unchanged B op head could not prove
        // that no jj call read B, so the refusal and its proof index are the
        // oracle here, rather than a non-discriminating op-head assertion.
    }

    /// The advisory states the cause once, in the issue, and the repair advice
    /// adds only what follows from it: the likely reason and the two repairs.
    #[test]
    fn a_dangling_pointer_advisory_states_the_cause_once() {
        use crate::workspace_link::{LinkBreak, WorkspaceIssue};
        let advisory = SkippedWorkspace {
            name: "obs".to_string(),
            root: Some(PathBuf::from("/ws/obs")),
            issue: WorkspaceIssue::Unlinked(LinkBreak::DanglingPointer {
                stored: b"../../old/.jj/repo".to_vec(),
            }),
        }
        .advisory();
        assert_eq!(
            advisory.matches("does not exist").count()
                + advisory.matches("no longer exists").count(),
            1,
            "{advisory}"
        );
        for repair in [
            "renamed or moved",
            "then run `jj workspace update-stale` there",
            "`jj workspace forget obs`",
        ] {
            assert!(advisory.contains(repair), "missing {repair:?}: {advisory}");
        }
    }

    #[test]
    fn a_failed_stale_prediction_yields_an_advisory_and_not_just_no_names() {
        // A failure and "nothing will become stale" must not both be an empty
        // vector, or a broken query silently switches off post-operation
        // reporting and auto-resolution.
        let (names, advisory) = prediction_or_advisory(Ok(vec!["obs".to_string()]));
        assert_eq!(names, vec!["obs".to_string()]);
        assert!(advisory.is_none(), "a successful prediction owes nothing");

        let (names, advisory) = prediction_or_advisory(Ok(vec![]));
        assert!(
            names.is_empty() && advisory.is_none(),
            "and neither does an empty one"
        );

        let (names, advisory) =
            prediction_or_advisory(Err(anyhow::anyhow!("the query did not run")));
        assert!(names.is_empty(), "a failure predicts nothing");
        let advisory = advisory.expect("but it owes the user an advisory");
        assert!(
            advisory.contains("the query did not run"),
            "which must name the failure: {advisory}"
        );
    }
}
