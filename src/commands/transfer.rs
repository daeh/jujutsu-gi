use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

use crate::workspace_link::RepoContext;
use crate::{jj_utils, jujutsu, operations};

use super::types::{CloseTransferResult, Operation, SyncModeInfo, TransferMethod};

/// Parameters for a transfer operation.
pub struct TransferParams<'a> {
    /// The repository this operation is anchored to, and the sole provider of
    /// its root. See `CloseParams::ctx`.
    pub ctx: &'a RepoContext,
    pub source_name: &'a str,
    pub source_path: &'a Path,
    pub target_name: &'a str,
    pub target_path: &'a Path,
    pub method: TransferMethod,
    pub workspace_path_template: &'a str,
    pub repo_name: &'a str,
    pub author: Option<&'a str>,
    /// Config gate for the post-op Finder-metadata restore writes
    /// (`preserve-finder-xattrs`); fidelity warnings are unconditional.
    pub preserve_finder_xattrs: bool,
}

/// Owned-data mirror of `TransferParams` for the deferred-handoff path
/// (see `PendingHandoff::Transfer`).
pub struct TransferParamsOwned {
    pub source_name: String,
    pub source_path: PathBuf,
    pub target_name: String,
    pub target_path: PathBuf,
    pub method: TransferMethod,
    pub workspace_path_template: String,
    pub repo_name: String,
    pub author: Option<String>,
    pub preserve_finder_xattrs: bool,
}

/// Execute transfer, computing sync info fresh.
pub fn transfer(params: &TransferParams<'_>) -> Result<CloseTransferResult> {
    let info = super::detect_sync_mode(params.ctx, params.source_name, params.target_name)?;
    transfer_with_info(params, &info)
}

/// Execute transfer with pre-computed sync info.
pub fn transfer_with_info(
    params: &TransferParams<'_>,
    info: &SyncModeInfo,
) -> Result<CloseTransferResult> {
    transfer_with_undo(params, info, &mut None)
}

/// Return the recovery point alongside the result, even on partial failure.
/// A refusal before the first change has no undo entry.
pub(crate) fn transfer_with_undo(
    params: &TransferParams<'_>,
    info: &SyncModeInfo,
    undo_start: &mut Option<jujutsu::OpHeadId>,
) -> Result<CloseTransferResult> {
    *undo_start = None;
    let ctx = params.ctx;

    // Resolve adaptive to concrete operation.
    let operation = match params.method {
        TransferMethod::Adaptive => super::resolve_adaptive_transfer(&info.mode)?,
        TransferMethod::Merge => Operation::Merge,
        TransferMethod::FastForwardTarget => Operation::FastForwardTarget,
        TransferMethod::FastForwardSource => Operation::FastForwardSource,
        TransferMethod::MergeAbandonOld => Operation::MergeAbandonOld,
        TransferMethod::Rebase => Operation::Rebase,
        TransferMethod::Squash => Operation::Squash,
    };

    // Freeze the bookmark plan before any gate runs (see close.rs for the
    // reasoning); the gates below re-prove this plan rather than accepting one
    // planned after the fact.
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

    // Strict validation: the transfer plan spans more than SyncModeInfo
    // (target entries, selected method semantics), so any op-head movement
    // since `info` was computed bails. Heads and lca come from the
    // validated info, never from the possibly stale `info`.
    let validated = super::validate_head_info(
        ctx,
        info,
        params.source_name,
        params.target_name,
        false,
        Some(guard),
    )?;

    // Execution-time freshness + protection (all workspaces, fail-loud):
    // broad descendant-first snapshot + op-history revalidation.
    let fresh = super::prepare_execution_freshness(
        params.ctx,
        &validated,
        params.source_name,
        params.source_path,
        params.target_name,
        params.target_path,
        true,
        true,
        None,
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
    let late_advisories: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
    let outcome = (|| -> Result<CloseTransferResult> {
        let src_hi = validated.src_head_info();
        let tgt_hi = validated.tgt_head_info();
        // The handles the protection phase assessed, not the caller's paths:
        // every jj call the operation makes inside these workspaces revalidates
        // them, and only an assessed handle carries the identity to compare
        // against.
        let src = operations::WsRef {
            ws: super::involved_workspace(&fresh.ws_paths, params.source_name)?,
            info: &src_hi,
        };
        let tgt = operations::WsRef {
            ws: super::involved_workspace(&fresh.ws_paths, params.target_name)?,
            info: &tgt_hi,
        };

        // Warnings from non-critical cleanup during operations.
        let mut op_warnings: Vec<String> = Vec::new();
        // Predict which third-party workspaces will become stale (post-phase,
        // pre-op query; reporting/resolution only, since the protection snapshot
        // already covered edit survival). A failed prediction warns rather than
        // aborting, and the warning goes to `late_advisories` so it survives a
        // later failure: `rebase` and `squash` can each fail after earlier
        // mutations succeeded.
        let (predicted_stale, prediction_advisory) =
            super::prediction_or_advisory(super::predict_stale_workspaces(
                ctx,
                operation,
                &validated,
                &[],
                &[params.source_name, params.target_name],
            ));
        if let Some(advisory) = prediction_advisory {
            late_advisories.borrow_mut().push(advisory);
        }
        // The merge this operation created, if any; `NewMerge` resolves to it.
        let mut merge_id: Option<String> = None;
        // Failures on the two workspaces this operation directly mutates.
        let mut step_errors: Vec<super::types::PostOperationError> = Vec::new();

        // Execute the operation.
        match operation {
            Operation::FastForwardTarget => {
                // Safety: target @ is moved to a new child of source's head. The old
                // target @ stays as an ancestor, but unsnapshot'd edits would be
                // attributed to the new revision.
                if tgt_hi.trivial_id.is_none() {
                    let tgt_revset = jj_utils::ws_head_revset(params.target_name);
                    if let jj_utils::RevisionSafety::AtRisk { change_id } =
                        jj_utils::check_working_copy_safety(ctx, &tgt_revset, tgt.ws)?
                    {
                        bail!(
                            "target workspace {} has undescribed work in {change_id}; \
                         describe the revision first",
                            params.target_name,
                        );
                    }
                }
                op_warnings.extend(
                    operations::fast_forward(
                        ctx,
                        tgt,
                        src.name(),
                        src.info,
                        params.author,
                        &fresh.recovery,
                    )?
                    .warnings,
                );
                // Step source forward; otherwise the two workspaces share one `@`.
                if let Err(e) = jj_utils::step_head(ctx, src.ws, None, params.author) {
                    step_errors.push(super::types::PostOperationError::from_anyhow(&e));
                }
            }
            Operation::FastForwardSource => {
                // Safety: source @ is moved to a new child of target's head.
                if src_hi.trivial_id.is_none() {
                    let src_revset = jj_utils::ws_head_revset(params.source_name);
                    if let jj_utils::RevisionSafety::AtRisk { change_id } =
                        jj_utils::check_working_copy_safety(ctx, &src_revset, src.ws)?
                    {
                        bail!(
                            "source workspace {} has undescribed work in {change_id}; \
                         describe the revision first",
                            params.source_name,
                        );
                    }
                }
                op_warnings.extend(
                    operations::fast_forward(
                        ctx,
                        src,
                        tgt.name(),
                        tgt.info,
                        params.author,
                        &fresh.recovery,
                    )?
                    .warnings,
                );
                // Step target forward; otherwise the two workspaces share one `@`.
                if let Err(e) = jj_utils::step_head(ctx, tgt.ws, None, params.author) {
                    step_errors.push(super::types::PostOperationError::from_anyhow(&e));
                }
            }
            Operation::Merge => {
                let outcome = operations::merge(ctx, src, tgt, params.author, &fresh.recovery)?;
                merge_id = outcome.merge_id;
                op_warnings.extend(outcome.warnings);
            }
            Operation::MergeAbandonOld => {
                let outcome = operations::merge_abandon_parents_old(
                    ctx,
                    src,
                    tgt,
                    params.author,
                    &fresh.recovery,
                )?;
                merge_id = outcome.merge_id;
                op_warnings.extend(outcome.warnings);
            }
            Operation::Rebase => {
                operations::rebase(
                    ctx,
                    src.info,
                    tgt,
                    &validated.lca,
                    params.author,
                    &fresh.recovery,
                )?;
            }
            Operation::Squash => {
                let outcome = operations::squash(
                    ctx,
                    src,
                    tgt,
                    plan.squash_range()?,
                    params.author,
                    &fresh.recovery,
                )?;
                merge_id = outcome.merge_id;
                op_warnings.extend(outcome.warnings);
            }
            _ => bail!("unexpected operation for transfer: {operation:?}"),
        }

        // Each workspace's `@` was rewritten from the other via
        // --ignore-working-copy, which legitimately leaves it stale. This is not
        // a workaround for jj's sibling-op false positives (jj #9314). Source
        // and target are directly mutated, so leaving either stale is a failure
        // of the operation, not a warning.
        for workspace in [src.ws, tgt.ws] {
            if let Err(e) = jujutsu::update_workspace_stale(ctx, workspace) {
                step_errors.push(super::types::PostOperationError::from_anyhow(&e));
            }
        }
        // Resolve predicted third-party stale workspaces, excluding any that
        // were already stale pre-op (the protection phase's skip-set).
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

        let stale_warnings =
            super::post_op_stale(params.ctx, &fresh.ws_paths, &fresh.stale_skipped);
        let mut warnings = op_warnings;
        warnings.extend(third_party_stale);
        let mut post_errors = step_errors;
        // All materializations (operation arms, update-stale, predicted-stale
        // resolution) are done: restore Finder metadata and report link
        // fidelity. An identity refusal on an involved workspace goes to
        // `post_errors`, so `post_errors` must exist before the restore.
        super::fold_restore(
            fresh.xattr_guard.restore(params.ctx, &fresh.ws_paths),
            &mut warnings,
            &mut post_errors,
        );

        // Post-op: singular bookmarks, from the plan frozen before the operation.
        let bm_result = super::apply_bookmark_plan(
            ctx,
            &plan,
            merge_id.as_deref(),
            params.source_name,
            Vec::new(),
        );
        post_errors.extend(bm_result.errors);

        for chain in [&src_hi.trivial_ids, &tgt_hi.trivial_ids] {
            let ids: Vec<&str> = chain.iter().map(String::as_str).collect();
            if let Err(e) = jj_utils::abandon_trivial_heads(ctx, &ids) {
                post_errors.push(super::types::PostOperationError::from_anyhow(&e));
            }
        }

        Ok(CloseTransferResult {
            stale_warnings,
            warnings,
            post_errors,
            resolved_operation: operation,
            predicted_stale,
            pending_remove_path: None,
            closes_current: false,
        })
    })();
    let mut advisories = advisories;
    advisories.extend(late_advisories.into_inner());
    *undo_start = fresh.recovery.undo_start();
    super::attach_git_export(ctx, super::attach_advisories(outcome, advisories))
}
