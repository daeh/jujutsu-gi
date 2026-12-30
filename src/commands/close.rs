use crate::mutation_rev::MutationRev;
use anyhow::{Result, bail};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::workspace_link::{AssessedWorkspace, RepoContext};
use crate::{jj_utils, jujutsu, jujutsu::RevisionInfo, operations};

use super::types::{
    BookmarkAction, CloseMethod, CloseTransferResult, Operation, PostOperationError, SyncModeInfo,
};

/// Parameters for a close operation.
pub struct CloseParams<'a> {
    /// The repository this operation is anchored to, and the sole provider of
    /// its root. Discovered once per CLI command or TUI session. There is no
    /// `repo_root` field beside it: one would allow assessing against one root
    /// and acting on another.
    pub ctx: &'a RepoContext,
    pub source_name: &'a str,
    pub source_path: &'a Path,
    pub target_name: &'a str,
    pub target_path: &'a Path,
    pub target_change_id: &'a str,
    pub method: CloseMethod,
    pub delete_files: bool,
    pub bookmark_action: BookmarkAction,
    pub bookmarks: Vec<String>,
    /// What [`CloseMethod::Abandon`] abandons: [`abandonable_revisions`] as the
    /// user confirmed it. No other method reads it.
    pub revisions: &'a [RevisionInfo],
    pub workspace_path_template: &'a str,
    pub repo_name: &'a str,
    pub author: Option<&'a str>,
    /// Config gate for the post-op Finder-metadata restore writes
    /// (`preserve-finder-xattrs`); fidelity warnings are unconditional.
    pub preserve_finder_xattrs: bool,
}

/// Owned-data mirror of `CloseParams`, used by the deferred-handoff path
/// in the TUI (see `PendingHandoff::Close`). The drain block destructures
/// this and constructs a `CloseParams<'_>` inline: `bookmarks` is moved
/// out (`Vec<String>` → `Vec<String>`); `revisions` is borrowed via
/// `&owned.revisions` (which deref-coerces `&Vec<T>` to `&[T]`); the
/// remaining `&'a str` / `&'a Path` fields are also borrowed;
/// `author: Option<String>` becomes `author.as_deref()`.
pub struct CloseParamsOwned {
    pub source_name: String,
    pub source_path: PathBuf,
    pub target_name: String,
    pub target_path: PathBuf,
    pub target_change_id: String,
    pub method: CloseMethod,
    pub delete_files: bool,
    pub bookmark_action: BookmarkAction,
    pub bookmarks: Vec<String>,
    /// See [`CloseParams::revisions`].
    pub revisions: Vec<RevisionInfo>,
    pub workspace_path_template: String,
    pub repo_name: String,
    pub author: Option<String>,
    pub preserve_finder_xattrs: bool,
}

/// Abandon selects revisions in `default@..<source>@` whose change IDs
/// appear in no other workspace's chain.
///
/// `chains` pairs each workspace with its chain, from
/// [`jujutsu::workspace_chains`] or [`jujutsu::list_workspaces`]. `default` is
/// skipped because the latter reports its whole history, and no commit of a
/// chain is in that history. Matching by change id means a divergent change
/// can only keep more than necessary.
pub fn abandonable_revisions<'a>(
    source: &str,
    chains: impl IntoIterator<Item = (&'a str, &'a [RevisionInfo])>,
) -> Vec<RevisionInfo> {
    let mut own: &[RevisionInfo] = &[];
    let mut held: HashSet<&str> = HashSet::new();
    for (name, chain) in chains {
        if name == jujutsu::ANCHOR_WORKSPACE {
            continue;
        }
        if name == source {
            own = chain;
        } else {
            held.extend(chain.iter().map(|r| r.change_id.as_str()));
        }
    }
    own.iter()
        .filter(|r| !held.contains(r.change_id.as_str()))
        .cloned()
        .collect()
}

/// Check the frozen plan against the final snapshot. An interior insert or
/// another workspace taking a revision can change the set without moving
/// the source head.
fn check_abandon(ctx: &RepoContext, source: &str, ids: &[&str]) -> Result<()> {
    let chains = jujutsu::workspace_chains(ctx)?;
    let live = abandonable_revisions(
        source,
        chains
            .iter()
            .map(|(name, chain)| (name.as_str(), chain.as_slice())),
    );
    let live_set: HashSet<&str> = live.iter().map(|r| r.change_id.as_str()).collect();
    if live_set != ids.iter().copied().collect() {
        bail!("source revisions changed, or another workspace moved onto them; please retry");
    }
    let at_risk = jj_utils::check_chain_safety(ctx, ids, None)?;
    if !at_risk.is_empty() {
        bail!(
            "refusing to abandon: revisions {} have work with no description; \
             describe them first",
            at_risk.join(", "),
        );
    }
    // Check the cap before forgetting the workspace. Otherwise, exceeding
    // it would leave the revisions in place and the workspace unregistered.
    jujutsu::ensure_abandon_cap(ids.len())
}

/// Why the bookmarks of the just-abandoned `source` must be left alone: it is
/// registered again (another process ran `jj undo`, say), or jj cannot tell.
fn bookmarks_still_in_use(ctx: &RepoContext, source: &str) -> Option<PostOperationError> {
    let source_shown = crate::approvals::render_line(source);
    let why = match jujutsu::workspace_is_registered(ctx, source) {
        Ok(false) => return None,
        Ok(true) => format!(
            "workspace {source_shown} was registered again while it was closing, so its \
             bookmarks were left unchanged"
        ),
        Err(e) => format!(
            "could not check whether workspace {source_shown} was registered again while it was \
             closing, so its bookmarks were left unchanged: {e:#}"
        ),
    };
    Some(PostOperationError::Message(why))
}

/// Repair a directly-mutated workspace's staleness, as a post-operation error
/// on failure rather than a discarded result.
fn update_stale_or_error(ctx: &RepoContext, ws: &AssessedWorkspace) -> Vec<PostOperationError> {
    match jujutsu::update_workspace_stale(ctx, ws) {
        Ok(_) => Vec::new(),
        Err(e) => vec![PostOperationError::from_anyhow(&e)],
    }
}

/// Execute close, computing sync info fresh.
pub fn close(params: &CloseParams<'_>) -> Result<CloseTransferResult> {
    let info = super::detect_sync_mode(params.ctx, params.source_name, params.target_name)?;
    close_with_info(params, &info)
}

/// Execute close with pre-computed sync info.
pub fn close_with_info(
    params: &CloseParams<'_>,
    info: &SyncModeInfo,
) -> Result<CloseTransferResult> {
    close_with_undo(params, info, &mut None)
}

/// Return the recovery point alongside the result, even on partial failure.
/// A refusal before the first change has no undo entry.
pub(crate) fn close_with_undo(
    params: &CloseParams<'_>,
    info: &SyncModeInfo,
    undo_start: &mut Option<jujutsu::OpHeadId>,
) -> Result<CloseTransferResult> {
    *undo_start = None;
    let ctx = params.ctx;

    // Resolve adaptive to concrete operation.
    let operation = match params.method {
        CloseMethod::Adaptive => super::resolve_adaptive_close(&info.mode)?,
        CloseMethod::Merge => Operation::MergeClose,
        CloseMethod::Squash => Operation::SquashClose,
        CloseMethod::FastForward => Operation::FastForwardTargetClose,
        CloseMethod::Detach => Operation::Detach,
        CloseMethod::Abandon => Operation::Abandon,
    };

    // Sync-state-consuming methods cannot run off an Error-mode info.
    // Disposal ops (Detach/Abandon) don't consume sync state and may proceed
    // with one; their freshness is still validated below (Error infos carry
    // the real op head).
    if !matches!(operation, Operation::Detach | Operation::Abandon)
        && let super::types::SyncMode::Error(e) = &info.mode
    {
        bail!("sync state could not be determined: {e}");
    }

    // Freeze the bookmark plan before any gate runs. Every destination is a
    // pre-operation value (the effective heads, the surviving squash destination,
    // detach's pre-forget head), a planning failure must block the mutation
    // rather than surface after it, and the gates below re-prove *this* plan
    // rather than accepting one planned after the fact.
    let plan = super::plan_bookmarks(
        ctx,
        super::ResolvedOperation::Concrete(operation),
        info,
        params.source_name,
        params.target_name,
        params.workspace_path_template,
        params.repo_name,
    )?;
    let guard = super::PlanGuard {
        plan: &plan,
        workspace_path_template: params.workspace_path_template,
        repo_name: params.repo_name,
    };

    // Validate head info: strict mode for all close methods, including
    // Detach/Abandon: the close plan spans revisions,
    // bookmarks, and target entries beyond SyncModeInfo, so any op-head
    // movement since `info` was computed bails rather than executing a
    // possibly divergent plan. Heads and lca come from the validated info.
    let validated = super::validate_head_info(
        ctx,
        info,
        params.source_name,
        params.target_name,
        false,
        Some(guard),
    )?;

    // Execution-time freshness + protection (all workspaces, fail-loud):
    // broad descendant-first snapshot + op-history revalidation. Disposal
    // ops (Detach/Abandon) consume only the source and run on possibly
    // Error-mode info, so their target is not involved and the plan is not
    // re-proven via `plan_equivalent` (they re-verify the live source).
    let disposal = matches!(operation, Operation::Detach | Operation::Abandon);
    let advance_id = (params.bookmark_action == BookmarkAction::Advance
        && !params.target_change_id.is_empty())
    .then_some(params.target_change_id);
    let fresh = super::prepare_execution_freshness(
        params.ctx,
        &validated,
        params.source_name,
        params.source_path,
        params.target_name,
        params.target_path,
        !disposal,
        !disposal,
        advance_id,
        params.preserve_finder_xattrs,
        Some(guard),
    )?;
    // Every skip the phase made must reach the user, whatever happens next.
    let advisories: Vec<String> = fresh
        .skipped
        .iter()
        .map(super::SkippedWorkspace::advisory)
        .collect();
    let validated = fresh.info;

    // The rest of the body runs inside this closure, `?` included, so every
    // later error gets the advisories attached.
    //
    // Advisories raised inside the closure that must survive a later error.
    // `attach_advisories` runs outside the closure, and a `Vec` declared inside
    // is dropped by `?`.
    let late_advisories = operations::LateAdvisories::default();
    let outcome = (|| -> Result<CloseTransferResult> {
        let src_hi = validated.src_head_info();
        let tgt_hi = validated.tgt_head_info();
        // The handles the protection phase assessed, not the caller's paths:
        // every jj call the operation makes inside these workspaces revalidates
        // them, and only an assessed handle carries the identity to compare
        // against.
        //
        // The source is always involved, so its handle is resolved up front.
        // The target is not: disposal (Detach/Abandon) passes
        // `target_involved = false`, so a broken target is legitimately skipped
        // by the phase and has no handle at all. Resolving it here would turn
        // that skip into a hard failure of an operation that never touches it,
        // so each arm that consumes the target resolves it for itself.
        let src = operations::WsRef {
            ws: super::involved_workspace(&fresh.ws_paths, params.source_name)?,
            info: &src_hi,
        };
        let target = || -> Result<operations::WsRef<'_>> {
            Ok(operations::WsRef {
                ws: super::involved_workspace(&fresh.ws_paths, params.target_name)?,
                info: &tgt_hi,
            })
        };

        // Retain the directory a confirmed `--delete-files` will remove before
        // the operation forgets the workspace: once the registration is gone,
        // nothing ji holds can establish its identity. Deletion is deferred past
        // a TUI confirmation prompt, so `RetainedDir::recheck` later proves the
        // pathname still leads here.
        //
        // Taken from the assessed handle, not `RetainedDir::capture` on the
        // path, which would retain whatever is at that pathname now rather than
        // the directory the protection phase accepted. The handle also proves
        // the directory exists.
        let source_dir = src.ws.retained();
        let closes_current = ctx.is_current_workspace(&source_dir);
        // Before anything is described, forgotten, or merged: a refused close
        // changes nothing.
        let pending_removal = if params.delete_files {
            let dir = source_dir.with_workspace_admin()?;
            super::removal::ensure_deletable(ctx, src.ws)?;
            Some(dir)
        } else {
            None
        };

        // Predict which third-party workspaces will become stale (post-phase,
        // pre-op query; reporting/resolution only, since edit survival is already
        // covered by the protection snapshot above).
        let abandoned_ids: Vec<&str> = match operation {
            Operation::Abandon => params
                .revisions
                .iter()
                .map(|r| r.change_id.as_str())
                .collect(),
            _ => vec![],
        };
        // Abandon's target is not involved: a workspace descending from the
        // abandoned revisions must stay in the resolution/report set even if it
        // is the named target.
        let involved: Vec<&str> = if matches!(operation, Operation::Abandon) {
            vec![params.source_name]
        } else {
            vec![params.source_name, params.target_name]
        };
        // Warnings from non-critical cleanup during operations.
        let mut op_warnings: Vec<String> = Vec::new();
        // A failed prediction is a warning, not an abort: the protection
        // snapshot already covered edit survival, so only post-operation
        // reporting and auto-resolution are lost. The advisory keeps a failed
        // prediction from reading as "nothing will become stale".
        //
        // It goes to `late_advisories`, not `op_warnings`, because these
        // operations are not atomic at this layer: `squash_close` forgets the
        // source before later calls can fail, abandonment forgets the workspace
        // before a later query can fail. On any of those paths `op_warnings` is
        // dropped with the closure, and the user would see the later error
        // without learning that third-party staleness was never predicted.
        let (predicted_stale, prediction_advisory) = super::prediction_or_advisory(
            super::predict_stale_workspaces(ctx, operation, &validated, &abandoned_ids, &involved),
        );
        if let Some(advisory) = prediction_advisory {
            late_advisories.push(advisory);
        }
        // The merge this operation created, if any; `NewMerge` resolves to it.
        let mut merge_id: Option<String> = None;
        // The target is directly mutated, so failing to repair its staleness
        // is a failure of the operation rather than an incidental warning.
        let mut stale_repair_errors: Vec<PostOperationError> = Vec::new();
        // What Abandon kept after the live check, and why.
        let mut kept_error: Option<PostOperationError> = None;
        let mut keep_bookmarks = None;

        // Detach's own reading of the source's head.
        let mut own_head: Option<jj_utils::WorkspaceHeadInfo> = None;

        // Execute the operation.
        match operation {
            Operation::MergeClose => {
                // Safety: source @ will lose workspace status. Warn if undescribed work.
                let src_revset = jj_utils::ws_head_revset(params.source_name);
                if let jj_utils::RevisionSafety::AtRisk { change_id } =
                    jj_utils::check_revision_safety(ctx, &src_revset, Some(src.ws))?
                {
                    op_warnings.push(format!(
                        "source workspace {} has undescribed work in {change_id}; \
                     it will be preserved as a merge parent but may be hard to find",
                        params.source_name,
                    ));
                }
                let outcome = operations::merge_close(
                    ctx,
                    src,
                    target()?,
                    params.author,
                    &late_advisories,
                    &fresh.recovery,
                )?;
                merge_id = outcome.merge_id;
                op_warnings.extend(outcome.warnings);
                // The --ignore-working-copy mutation leaves the target stale.
                stale_repair_errors.extend(update_stale_or_error(ctx, target()?.ws));
            }
            Operation::SquashClose => {
                // Safety: source @ will lose workspace status. Warn if undescribed work.
                let src_revset = jj_utils::ws_head_revset(params.source_name);
                if let jj_utils::RevisionSafety::AtRisk { change_id } =
                    jj_utils::check_revision_safety(ctx, &src_revset, Some(src.ws))?
                {
                    op_warnings.push(format!(
                        "source workspace {} has undescribed work in {change_id}; \
                     it will be squashed but the revision may be hard to find",
                        params.source_name,
                    ));
                }
                let outcome = operations::squash_close(
                    ctx,
                    src,
                    target()?,
                    plan.squash_range()?,
                    params.author,
                    &late_advisories,
                    &fresh.recovery,
                )?;
                merge_id = outcome.merge_id;
                op_warnings.extend(outcome.warnings);
                // The --ignore-working-copy mutation leaves the target stale.
                stale_repair_errors.extend(update_stale_or_error(ctx, target()?.ws));
            }
            Operation::FastForwardTargetClose => {
                // Safety: target @ is displaced by jj edit. The head check would
                // short-circuit (target always has source-chain descendants), so
                // use check_working_copy_safety which skips it.
                if tgt_hi.trivial_id.is_none() {
                    let tgt_revset = jj_utils::ws_head_revset(params.target_name);
                    if let jj_utils::RevisionSafety::AtRisk { change_id } =
                        jj_utils::check_working_copy_safety(ctx, &tgt_revset, target()?.ws)?
                    {
                        bail!(
                            "target workspace {} has undescribed work in {change_id}; \
                         describe the revision first, or use a merge-close instead",
                            params.target_name,
                        );
                    }
                }
                op_warnings = operations::fast_forward_close(
                    ctx,
                    src,
                    target()?.ws,
                    &tgt_hi,
                    &late_advisories,
                    &fresh.recovery,
                )?
                .warnings;
                // Resolve target staleness from the jj edit (Live policy): target
                // @ was reassigned, source workspace's WC operation lags.
                stale_repair_errors.extend(update_stale_or_error(ctx, target()?.ws));
            }
            Operation::Detach => {
                // Not `src_hi`: detach runs without a sync state, and then those
                // heads are empty.
                let own = own_head.insert(jj_utils::resolve_workspace_head_info(
                    ctx,
                    params.source_name,
                )?);
                // The planned destination is the head the bookmark moves to.
                if plan
                    .detach_head
                    .as_ref()
                    .is_none_or(|planned| planned.as_str() != own.effective_head)
                {
                    bail!(
                        "workspace {} changed since this close was planned; please retry",
                        params.source_name,
                    );
                }
                // Safety: source @ will lose workspace status.
                let src_revset = jj_utils::ws_head_revset(params.source_name);
                if let jj_utils::RevisionSafety::AtRisk { change_id } =
                    jj_utils::check_revision_safety(ctx, &src_revset, Some(src.ws))?
                {
                    bail!(
                        "workspace {} has undescribed work in {change_id}; \
                     describe the revision before detaching",
                        params.source_name,
                    );
                }
                operations::forget_source(
                    ctx,
                    operations::WsRef {
                        ws: src.ws,
                        info: own,
                    },
                    "detach",
                    &late_advisories,
                    &fresh.recovery,
                )?;
            }
            Operation::Abandon => {
                let ids = &abandoned_ids;
                let forgotten = operations::forget_for_abandon(
                    ctx,
                    src.ws,
                    &late_advisories,
                    &fresh.recovery,
                    || check_abandon(ctx, params.source_name, ids),
                )?;
                // Another process can move a workspace onto one of them, or
                // restore the source, after the live check above. jj also
                // excludes workspace ancestors at the point of mutation.
                let jj_utils::Survivors { free, held } = jj_utils::survivors(ctx, ids)
                    .unwrap_or_else(|e| {
                        keep_bookmarks = Some(PostOperationError::Message(format!(
                            "abandoned nothing and bookmarks were left unchanged: could not check \
                             whether a workspace depends on {}: {e:#}",
                            ids.join(", "),
                        )));
                        jj_utils::Survivors::default()
                    });
                let kept = |ids: &[&str]| {
                    (!ids.is_empty())
                        .then(|| format!("kept {} (now in use by a workspace)", ids.join(", ")))
                };
                let abandoned = free
                    .iter()
                    .map(|id| MutationRev::change(id))
                    .collect::<Result<Vec<_>>>()
                    .and_then(|revs| jujutsu::abandon_revisions(ctx, &revs, None));
                if let Err(e) = abandoned {
                    // `kept_error` is dropped with the closure; the advisories
                    // are not.
                    if let Some(kept) = kept(&held) {
                        late_advisories.push(kept);
                    }
                    // Another process may already have restored the workspace.
                    let name = crate::approvals::render_line(params.source_name);
                    return Err(match jujutsu::workspace_is_registered(ctx, params.source_name) {
                        Ok(false) => forgotten.step_failed("abandon")(e),
                        Ok(true) => e.context(format!("abandon failed: workspace {name} was registered again")),
                        Err(check) => e.context(format!(
                            "abandon failed: could not check whether workspace {name} was registered again: {check:#}"
                        )),
                    });
                }
                let mut remaining = held;
                match jj_utils::filter_existing_revisions(ctx, &free) {
                    Ok(still_present) => remaining.extend(still_present),
                    Err(e) => {
                        keep_bookmarks = Some(PostOperationError::Message(format!(
                            "could not check which revisions remain after abandon, so ji did not touch bookmarks after that: {e:#}"
                        )));
                    }
                }
                kept_error = kept(&remaining).map(PostOperationError::Message);
            }
            _ => bail!("unexpected operation for close: {operation:?}"),
        }

        // Post-op: resolve predicted third-party stale workspaces, excluding
        // any that were already stale pre-op (the protection phase's skip-set);
        // those belong to the update-stale workflow and surface in the report.
        let to_resolve: Vec<String> = predicted_stale
            .iter()
            .filter(|n| !fresh.stale_skipped.contains(n))
            // Report consistency: a workspace the phase skipped is not ours to
            // materialize into. The guarantee comes from its absence from
            // `ws_paths`, which `resolve_predicted_stale` iterates.
            .filter(|n| !fresh.skipped.iter().any(|s| &&s.name == n))
            .cloned()
            .collect();
        let third_party_stale =
            super::resolve_predicted_stale(params.ctx, &to_resolve, &fresh.ws_paths);

        // Post-op reports are kept by category so bookmark/cleanup failures are
        // never mislabeled as workspace staleness.
        let stale_warnings =
            super::post_op_stale(params.ctx, &fresh.ws_paths, &fresh.stale_skipped);
        let mut warnings = op_warnings;
        warnings.extend(third_party_stale);
        let mut post_errors = stale_repair_errors;
        post_errors.extend(kept_error);
        // All materializations (operation arms, update-stale, predicted-stale
        // resolution) are done: restore Finder metadata and report link
        // fidelity. An identity refusal on an involved workspace goes to
        // `post_errors`, so `post_errors` must exist before the restore.
        super::fold_restore(
            fresh.xattr_guard.restore(params.ctx, &fresh.ws_paths),
            &mut warnings,
            &mut post_errors,
        );

        // A failed safety check or a restored source keeps its bookmarks.
        if matches!(operation, Operation::Abandon) && keep_bookmarks.is_none() {
            keep_bookmarks = bookmarks_still_in_use(ctx, params.source_name);
        }
        if let Some(error) = keep_bookmarks {
            post_errors.push(error);
        } else {
            // Post-op: singular bookmarks, from the plan frozen before the operation.
            let bm_result = super::apply_bookmark_plan(
                ctx,
                &plan,
                merge_id.as_deref(),
                params.source_name,
                params.bookmarks.clone(),
            );
            post_errors.extend(bm_result.errors);

            // Post-op: manual bookmark action for remaining non-singular bookmarks.
            if !bm_result.remaining.is_empty() {
                let manual_errors = super::post_op_manual_bookmarks(
                    ctx,
                    &bm_result.remaining,
                    params.bookmark_action,
                    params.target_change_id,
                );
                post_errors.extend(manual_errors);
            }
        }

        // Bookmark policy has been applied above; discard only the former trivial
        // prefix that is no longer pinned.
        let mut cleanup_chains: Vec<&[String]> = Vec::new();
        if !matches!(operation, Operation::Abandon) {
            cleanup_chains.push(&own_head.as_ref().unwrap_or(&src_hi).trivial_ids);
        }
        if matches!(
            operation,
            Operation::MergeClose | Operation::SquashClose | Operation::FastForwardTargetClose
        ) {
            cleanup_chains.push(&tgt_hi.trivial_ids);
        }
        for chain in cleanup_chains {
            let ids: Vec<&str> = chain.iter().map(String::as_str).collect();
            if let Err(e) = jj_utils::abandon_trivial_heads(ctx, &ids) {
                post_errors.push(PostOperationError::from_anyhow(&e));
            }
        }

        Ok(CloseTransferResult {
            stale_warnings,
            warnings,
            post_errors,
            resolved_operation: operation,
            predicted_stale,
            pending_remove_path: pending_removal,
            closes_current,
        })
    })();
    let mut advisories = advisories;
    advisories.extend(late_advisories.into_inner());
    *undo_start = fresh.recovery.undo_start();
    super::attach_git_export(ctx, super::attach_advisories(outcome, advisories))
}
