use anyhow::Result;
use std::path::{Path, PathBuf};

use crate::workspace_link::RepoContext;
use crate::{jj_utils, jujutsu, operations};

use super::types::SyncModeInfo;

/// Parameters for a sync operation, matching `CloseParams`/`TransferParams`.
pub struct SyncParams<'a> {
    /// The repository this operation is anchored to, and the sole provider of
    /// its root. See `CloseParams::ctx`.
    pub ctx: &'a RepoContext,
    pub source_name: &'a str,
    pub source_path: &'a Path,
    pub target_name: &'a str,
    pub target_path: &'a Path,
    pub workspace_path_template: &'a str,
    pub repo_name: &'a str,
    pub author: Option<&'a str>,
    /// Config gate for the post-op Finder-metadata restore writes
    /// (`preserve-finder-xattrs`); fidelity warnings are unconditional.
    pub preserve_finder_xattrs: bool,
}

/// Owned-data mirror of `SyncParams`, used to shuttle a deferred sync
/// invocation from a TUI key-handler into the `run_tui` drain block (see
/// `PendingHandoff::Sync`). Carries the `SyncModeInfo` too, which the borrowed
/// struct does not: `sync_with_info` takes it as a separate argument.
pub struct SyncParamsOwned {
    pub info: SyncModeInfo,
    pub source_name: String,
    pub source_path: PathBuf,
    pub target_name: String,
    pub target_path: PathBuf,
    pub workspace_path_template: String,
    pub repo_name: String,
    pub author: Option<String>,
    pub preserve_finder_xattrs: bool,
}

/// Execute sync between two workspaces.
///
/// Detects sync mode, validates head info, calls `operations::sync`,
/// and handles post-op cleanup (staleness + bookmark advancement).
pub fn sync(params: &SyncParams<'_>) -> Result<operations::SyncOutcome> {
    let info = super::detect_sync_mode(params.ctx, params.source_name, params.target_name)?;
    sync_with_info(params, &info)
}

/// Execute sync with pre-computed sync info (TUI path).
pub fn sync_with_info(
    params: &SyncParams<'_>,
    info: &SyncModeInfo,
) -> Result<operations::SyncOutcome> {
    sync_with_undo(params, info, &mut None)
}

/// Return the recovery point alongside the result, even on partial failure.
/// A refusal before the first change has no undo entry.
pub(crate) fn sync_with_undo(
    params: &SyncParams<'_>,
    info: &SyncModeInfo,
    undo_start: &mut Option<jujutsu::OpHeadId>,
) -> Result<operations::SyncOutcome> {
    *undo_start = None;
    let ctx = params.ctx;

    // Freeze the bookmark plan up front, from the same info the preview was
    // built from, and hand it to every gate that forgives op-head movement.
    // Planning after the gates would mean the gates could only prove the
    // *heads* unchanged, which says nothing about bookmark state.
    let plan = super::plan_bookmarks(
        ctx,
        super::ResolvedOperation::Sync,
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

    // Lenient validation: SyncModeInfo is the complete sync plan, so an
    // op-head move with a plan-equivalent re-detection may proceed (with the
    // fresh info). Anything else bails.
    let validated = super::validate_head_info(
        ctx,
        info,
        params.source_name,
        params.target_name,
        true,
        Some(guard),
    )?;

    // Execution-time freshness + protection (all workspaces, fail-loud).
    // Sync rewrites no interior revisions, but its required src/tgt
    // snapshots and its own fast-forward/merge can rebase a third-party
    // workspace whose `@` descends from src/tgt. The broad descendant-first
    // snapshot captures those edits before they could be staled.
    let fresh = super::prepare_execution_freshness(
        ctx,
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
    // exit path gets the advisories attached.
    let outcome = (|| -> Result<operations::SyncOutcome> {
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

        // Both outcomes share one tail, differing only by `mutated`:
        // `AlreadyInSync` still needs its Finder-metadata guard restored and the
        // post-op staleness scan, because the protection phase's descendant-first
        // snapshots can stale a workspace even when nothing was synced.
        let (mut warnings, mut post_errors, merge_id, mutated) = match operations::sync(
            ctx,
            src,
            tgt,
            &validated.lca,
            params.author,
            &fresh.recovery,
        )? {
            operations::SyncOutcome::Done {
                warnings,
                post_errors,
                merge_id,
            } => (warnings, post_errors, merge_id, true),
            operations::SyncOutcome::AlreadyInSync {
                warnings,
                post_errors,
            } => (warnings, post_errors, None, false),
        };

        if mutated {
            // Each workspace's `@` was rewritten from the other via
            // --ignore-working-copy, which legitimately leaves it stale. This is
            // not a workaround for jj's sibling-op false positives (jj #9314).
            // These two are the directly mutated workspaces, so leaving one stale
            // is a failure of the operation, not a warning.
            for workspace in [src.ws, tgt.ws] {
                if let Err(e) = jujutsu::update_workspace_stale(ctx, workspace) {
                    post_errors.push(super::types::PostOperationError::from_anyhow(&e));
                }
            }
        }
        // Materializations are done: restore Finder metadata and report link
        // fidelity. An identity refusal on src or tgt goes to `post_errors`,
        // since those are the workspaces this operation rewrote.
        super::fold_restore(
            fresh.xattr_guard.restore(ctx, &fresh.ws_paths),
            &mut warnings,
            &mut post_errors,
        );
        if mutated {
            // Place both singular bookmarks from the frozen plan.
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
        }
        // WC-behind report: third-party workspaces staled by the sync (no
        // predicted-stale resolution, since sync rewrites no interior revisions).
        warnings.extend(super::post_op_stale(
            ctx,
            &fresh.ws_paths,
            &fresh.stale_skipped,
        ));

        Ok(if mutated {
            operations::SyncOutcome::Done {
                warnings,
                post_errors,
                merge_id,
            }
        } else {
            operations::SyncOutcome::AlreadyInSync {
                warnings,
                post_errors,
            }
        })
    })();
    *undo_start = fresh.recovery.undo_start();
    super::attach_git_export(ctx, super::attach_advisories(outcome, advisories))
}
