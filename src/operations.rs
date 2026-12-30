use anyhow::{Context, Result, bail};
use std::fmt::Write as _;
use std::path::Path;

use crate::commands::create::{CreateInput, ensure_contained, input_refusal};
use crate::mutation_rev::{self, MutationRev};
use crate::workspace_link::{AssessedWorkspace, RepoContext};
use crate::{jj_utils, jj_utils::WorkspaceHeadInfo, jujutsu};

/// A workspace as the operations layer consumes it: the assessed handle plus
/// pre-computed head info.
///
/// The handle, not a name and a path: every jj call this layer makes runs
/// inside one of these workspaces, and the builders revalidate the handle
/// against the anchored repository before dispatching. A name/path pair could
/// not carry the identity revalidation compares against. The name comes from
/// the handle, so a revset built from it and the directory the command runs in
/// cannot disagree.
#[derive(Clone, Copy)]
pub struct WsRef<'a> {
    pub ws: &'a AssessedWorkspace,
    pub info: &'a WorkspaceHeadInfo,
}

impl<'a> WsRef<'a> {
    pub fn name(&self) -> &'a str {
        self.ws.name()
    }

    pub fn root(&self) -> &'a Path {
        self.ws.root()
    }
}

/// What an operation leaves for its caller: non-critical cleanup warnings, and
/// the change id of the merge it created, when it created one.
///
/// The merge id is read back from the creating workspace's `@` after `jj new`
/// (which prints no machine-readable id and takes no `--template`), and it is
/// the single value every `BookmarkDestination::NewMerge` resolves to. An
/// operation that creates no merge leaves it `None`; a plan that expects one
/// then fails loudly rather than placing a bookmark somewhere plausible.
#[derive(Debug, Default)]
pub struct OperationOutcome {
    pub warnings: Vec<String>,
    pub merge_id: Option<String>,
}

impl OperationOutcome {
    fn from_warnings(warnings: Vec<String>) -> Self {
        Self {
            warnings,
            merge_id: None,
        }
    }

    fn merged(merge_id: String, warnings: Vec<String>) -> Self {
        Self {
            warnings,
            merge_id: Some(merge_id),
        }
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Where to send the user when a mutating step fails part-way.
#[derive(Clone, Debug, Default)]
pub struct Recovery(std::cell::OnceCell<jujutsu::OpHeads>);

impl Recovery {
    /// Arm once, after explicit snapshots and immediately before mutation.
    /// Every read or identity error propagates; later calls keep the first point.
    /// A mutating jj command's own auto-snapshot can still capture an edit that
    /// arrives after arming, so that edit cannot be included in this restore point.
    pub fn arm(&self, ctx: &RepoContext) -> Result<()> {
        if self.0.get().is_none() {
            let heads = jujutsu::read_op_heads(ctx)?;
            let _ = self.0.set(heads);
        }
        Ok(())
    }

    /// An already armed recovery point, without reading a repository.
    pub fn from_heads(heads: &jujutsu::OpHeads) -> Self {
        Self(std::cell::OnceCell::from(heads.clone()))
    }

    /// Only a single, proven pre-mutation head can be a history entry.
    pub(crate) fn undo_start(&self) -> Option<jujutsu::OpHeadId> {
        self.0.get().and_then(jujutsu::OpHeads::single).cloned()
    }

    fn hint(&self) -> String {
        match self.0.get().and_then(jujutsu::OpHeads::single) {
            Some(op) => format!(
                " (jj op restore {} undoes this command and later changes, \
                 including saved file edits)",
                &op.as_str()[..12]
            ),
            None => " (see jj op log to recover)".to_string(),
        }
    }

    #[cfg(test)]
    pub(crate) fn observed_head_count(&self) -> Option<usize> {
        self.0.get().map(|heads| heads.as_slice().len())
    }
}

/// Whether jj refused because a workspace is no longer where it was planned to be.
fn workspace_moved(error: &anyhow::Error) -> bool {
    error.is::<jujutsu::ChangedHead>()
        || error
            .downcast_ref::<jujutsu::JjCommandError>()
            .is_some_and(jujutsu::JjCommandError::empty_operand)
}

/// Omit recovery advice if an identity check blocked the first call before
/// dispatch or if a workspace moved. Retry from the workspace's current
/// position even after a completed squash. A restore would undo the move.
///
/// Protective snapshots and stale repairs don't count as earlier changes.
/// A failure after dispatch or partway through a mutation can require recovery.
fn step_failed<'r>(
    step: &'static str,
    earlier_change: bool,
    recovery: &'r Recovery,
) -> impl FnOnce(anyhow::Error) -> anyhow::Error + 'r {
    move |error| {
        let refused = workspace_moved(&error)
            || (!earlier_change && crate::workspace_link::is_identity_refusal(&error));
        let hint = if refused && !jj_utils::after_change(&error) {
            String::new()
        } else {
            recovery.hint()
        };
        error.context(format!("{step} failed{hint}"))
    }
}

/// Settle the source before deciding what can be abandoned. Anchor the
/// source proof before the checks, so a rewrite during them counts too.
pub(crate) fn forget_for_abandon<'a>(
    ctx: &RepoContext,
    ws: &'a AssessedWorkspace,
    advisories: &LateAdvisories,
    recovery: &Recovery,
    check: impl FnOnce() -> Result<()>,
) -> Result<Forgotten<'a>> {
    settle_workspace(ctx, ws)?;
    let settled = jujutsu::require_single_op_head(ctx).context("forget failed")?;
    let head = jj_utils::resolve_workspace_head_info(ctx, ws.name())?;
    let chain = jj_utils::SourceChain::read(ctx, ws.name(), &head, settled)?
        .context("source changed before abandon; please retry")?;
    check()?;
    recovery.arm(ctx).context("forget failed")?;
    let forgotten = Forgotten::before_forget(ws);
    let warnings = jujutsu::workspace_forget_snapshotted(ctx, ws)
        .map_err(step_failed("forget", false, recovery))?;
    advisories.jj_warnings(warnings);
    forgotten.verify_source(&chain, "abandon", true)?;
    Ok(forgotten)
}

/// Resolve staleness and snapshot pending edits before forgetting the workspace.
///
/// The staleness classification propagates: a `jj workspace forget` follows,
/// and forgetting a workspace whose staleness could not be established would
/// discard whatever the repair was there to capture.
fn settle_workspace(ctx: &RepoContext, ws: &AssessedWorkspace) -> Result<()> {
    if jujutsu::is_workspace_stale(ctx, ws).with_context(|| {
        format!(
            "checking whether workspace {} is stale before forgetting it",
            ws.name()
        )
    })? == jujutsu::StaleProbe::Stale
    {
        let _ = jujutsu::update_workspace_stale(ctx, ws);
    }
    jujutsu::snapshot_ws(ctx, ws).context("forget failed")
}

/// The source of a close, forgotten.
pub(crate) struct Forgotten<'a> {
    ws: &'a AssessedWorkspace,
    /// Whether `jj workspace forget` unlinks a Git worktree. Use jj's test
    /// (jj 0.48.0, `lib/src/git.rs:2065-2068`).
    was_git_worktree: bool,
    /// The empty merge ji described to keep it, if any.
    described: Option<&'a str>,
    squashed: bool,
}

impl<'a> Forgotten<'a> {
    fn before_forget(ws: &'a AssessedWorkspace) -> Self {
        Self {
            ws,
            was_git_worktree: ws.root().join(".git").is_file(),
            described: None,
            squashed: false,
        }
    }

    fn verify_source(
        &self,
        chain: &jj_utils::SourceChain<'_>,
        step: &'static str,
        abandon: bool,
    ) -> Result<()> {
        chain
        .changed_since(abandon)
        .context("checking whether the workspace gained work before it was forgotten")
        .and_then(|changed| {
            anyhow::ensure!(
                !changed,
                "the workspace moved or gained work before it was forgotten, after this close was \
                 planned"
            );
            Ok(())
        })
        .map_err(self.step_failed(step))
    }

    /// The command that brings back the Git worktree, which no jj operation
    /// does, as the end of a list of commands.
    fn then_relink(&self) -> String {
        if self.was_git_worktree {
            format!(
                ", then `jj git colocation enable` in {}",
                crate::approvals::render_path(self.ws.root())
            )
        } else {
            String::new()
        }
    }

    /// A failed checkout can follow a committed operation. Only a check or
    /// a known refusal lets us recommend reverting specific operations.
    pub(crate) fn step_failed(
        &self,
        step: &'static str,
    ) -> impl FnOnce(anyhow::Error) -> anyhow::Error {
        move |error| {
            let failed = error
                .downcast_ref::<jujutsu::JjCommandError>()
                .is_some_and(|e| {
                    e.close_mutation
                        && !e.empty_operand()
                        && !e.primary_diagnostic().is_some_and(is_revset_refusal)
                });
            let described = self.described.map_or_else(String::new, |merge| {
                format!("; ji had also {}", described_merge(merge))
            });
            let advice = if failed || jj_utils::after_change(&error) {
                "jj may have recorded the step before it failed. Check `jj op log` before deciding what to revert"
            } else if self.squashed {
                "ji squashed the source revisions. Use the IDs from `jj op log` to revert both operations newest first. Run `jj op revert <operation>` for the squash, then again for `forget workspace`"
            } else {
                "the close stopped before changing anything else. To restore the registration and keep intervening work, run `jj op revert <operation>` with the id of the `forget workspace` operation in `jj op log`"
            };
            error.context(format!(
                "{step} failed: workspace {} was forgotten{described} ({advice}{})",
                crate::approvals::render_line(self.ws.name()),
                self.then_relink(),
            ))
        }
    }
}

fn described_merge(merge: &str) -> String {
    format!("described the empty merge {merge}, so that jj would keep it")
}

/// Forget the source of a close that still uses its effective head in `step`,
/// proving that the source had no other work.
///
/// jj abandons an empty, undescribed `@` along with its workspace. If that is
/// the effective head, ji describes it first ([`jj_utils::describe_empty_merge`]).
///
/// The source can gain work after the last freshness check. Check for new
/// work before running `jj workspace forget`, then inspect the operation log
/// for changes made while that command ran.
///
/// ji runs `jj workspace forget` without a snapshot. Minimize the gap after
/// [`settle_workspace`] because edits saved in that interval stay on disk
/// without being recorded in jj.
///
/// `recovery` is armed when this returns.
pub(crate) fn forget_source<'a>(
    ctx: &RepoContext,
    src: WsRef<'a>,
    step: &'static str,
    advisories: &LateAdvisories,
    recovery: &Recovery,
) -> Result<Forgotten<'a>> {
    let mut forgotten = Forgotten::before_forget(src.ws);
    settle_workspace(ctx, src.ws)?;
    let settled = jujutsu::require_single_op_head(ctx).context("forget failed")?;
    let chain = jj_utils::SourceChain::read(ctx, src.name(), src.info, settled)
        .context("forget failed")?
        .with_context(|| {
            format!(
                "workspace {} changed since this close was planned; please retry",
                crate::approvals::render_line(src.name())
            )
        })?;
    recovery.arm(ctx).context("forget failed")?;
    if chain.may_lose_head()
        && jj_utils::describe_empty_merge(ctx, src.ws, &src.info.effective_head)
            .map_err(step_failed("forget", false, recovery))?
    {
        forgotten.described = Some(&src.info.effective_head);
    }
    let warnings =
        jujutsu::workspace_forget_snapshotted(ctx, src.ws).map_err(|e| {
            match forgotten.described {
                Some(merge) => step_failed("forget", true, recovery)(
                    e.context(format!("ji had already {}", described_merge(merge))),
                ),
                None => step_failed("forget", false, recovery)(e),
            }
        })?;
    advisories.jj_warnings(warnings);
    forgotten.verify_source(&chain, step, false)?;
    Ok(forgotten)
}

/// Advisories that must outlive a later failed step of a compound operation.
#[derive(Default)]
pub struct LateAdvisories(std::cell::RefCell<Vec<String>>);

impl LateAdvisories {
    pub fn push(&self, line: String) {
        self.0.borrow_mut().push(line);
    }

    pub fn jj_warnings(&self, lines: Vec<String>) {
        self.0.borrow_mut().extend(
            lines
                .iter()
                .map(|line| format!("jj: {}", crate::approvals::render_line(line))),
        );
    }

    pub fn into_inner(self) -> Vec<String> {
        self.0.into_inner()
    }
}

/// Format a merge detail string: `"name1@id1 + name2@id2"` (IDs truncated to 4 chars).
pub(crate) fn merge_detail(name1: &str, id1: &str, name2: &str, id2: &str) -> String {
    format!(
        "{}@{} + {}@{}",
        name1,
        &id1[..id1.len().min(4)],
        name2,
        &id2[..id2.len().min(4)],
    )
}

/// The revisions a squash will fold, with their descriptions, for the message.
///
/// Fetched by the caller rather than in [`squash_chain`] so each fetches at the
/// point that is safe for it: `squash_close` must do it before
/// `forget_source`, since a failure after that would strand the source
/// unregistered, while `squash` has mutated nothing yet and can simply
/// propagate.
fn chain_descriptions(
    ctx: &RepoContext,
    range: &jj_utils::SquashRange,
) -> Result<Vec<(String, String)>> {
    jujutsu::revision_descriptions(ctx, &mutation_rev::union(&range.revisions))
        .context("fetch revision descriptions")
}

/// Squash `range` into its destination, with a numbered description built from
/// `full_descs`.
///
/// `range` was resolved earlier, so it is checked again right before the
/// squash. A commit inserted since would otherwise be left out of the merge.
/// `jj squash` is a separate process, so a change between the check and the
/// squash is not seen.
///
/// `forgotten` is the source of a close. A transfer has none, and has changed
/// nothing yet.
fn squash_chain(
    ctx: &RepoContext,
    src: WsRef<'_>,
    tgt: WsRef<'_>,
    range: &jj_utils::SquashRange,
    full_descs: &[(String, String)],
    forgotten: Option<&Forgotten<'_>>,
    recovery: &Recovery,
) -> Result<()> {
    let detail = merge_detail(
        src.name(),
        &src.info.effective_head,
        tgt.name(),
        &tgt.info.effective_head,
    );
    let mut squash_msg = jj_utils::make_desc(jj_utils::Op::Squash, Some(&detail));
    let total = full_descs.len();
    for (i, (change_id, desc)) in full_descs.iter().rev().enumerate() {
        let _ = write!(
            squash_msg,
            "\n\n### (ji::squash) revision {} of {} ({}) ###\n\n{}",
            i + 1,
            total,
            change_id,
            desc
        );
    }

    if let Some(forgotten) = forgotten {
        ensure_range_unused(ctx, range)
            .and_then(|()| ensure_range_current(ctx, src, range))
            .map_err(forgotten.step_failed("squash"))?;
    } else {
        ensure_range_current(ctx, src, range)?;
        recovery.arm(ctx)?;
    }
    jujutsu::squash_into(
        ctx,
        &range.revisions,
        &range.destination,
        &squash_msg,
        forgotten
            .is_none()
            .then_some((src.name(), &src.info.actual_commit)),
    )
    .map_err(|e| {
        let selected_nothing = e
            .downcast_ref::<jujutsu::JjCommandError>()
            .is_some_and(jujutsu::JjCommandError::empty_operand);
        let e = if selected_nothing {
            e.context(RANGE_CHANGED)
        } else {
            e
        };
        match forgotten {
            Some(forgotten) => forgotten.step_failed("squash")(e),
            None => step_failed("squash", false, recovery)(e),
        }
    })?;
    Ok(())
}

const RANGE_CHANGED: &str = "the commits to squash changed, or another workspace did; please retry";

/// Fail if resolving what a squash of `src` combines no longer gives `range`.
fn ensure_range_current(
    ctx: &RepoContext,
    src: WsRef<'_>,
    range: &jj_utils::SquashRange,
) -> Result<()> {
    let live =
        jj_utils::resolve_squash_range(ctx, src.name(), &range.lca, &src.info.effective_head)?;
    anyhow::ensure!(live == *range, RANGE_CHANGED);
    Ok(())
}

/// Fail if a workspace now uses any commit in `range`. The source has
/// already been forgotten, so another workspace may have moved since
/// planning, or someone may have registered the source again.
fn ensure_range_unused(ctx: &RepoContext, range: &jj_utils::SquashRange) -> Result<()> {
    let ids: Vec<&str> = range.revisions.iter().map(MutationRev::as_arg).collect();
    let held = jj_utils::survivors(ctx, &ids)
        .context("checking whether another workspace uses the commits to squash")?
        .held;
    anyhow::ensure!(
        held.is_empty(),
        "a workspace now depends on {}",
        held.join(", "),
    );
    Ok(())
}

/// Step a workspace forward, reporting a failure as a post-operation error.
///
/// The step is load-bearing: without it the two workspaces are left sharing
/// one `@`, which is the state sync exists to avoid. Discarding the result
/// hid that.
fn step_or_post_error(
    ctx: &RepoContext,
    ws: WsRef<'_>,
    author: Option<&str>,
) -> Vec<crate::commands::types::PostOperationError> {
    match jj_utils::step_head(ctx, ws.ws, None, author) {
        Ok(_) => Vec::new(),
        Err(e) => vec![crate::commands::types::PostOperationError::from_anyhow(&e)],
    }
}

/// Abandon trivial heads from the given workspaces (non-critical cleanup).
/// Returns warnings from cleanup failures; bookmarked heads are retained for
/// the command layer to handle according to its bookmark policy.
fn find_abandon_trivial_heads(ctx: &RepoContext, workspaces: &[&WorkspaceHeadInfo]) -> Vec<String> {
    // A bookmark or another workspace stops cleanup of just its own chain.
    workspaces
        .iter()
        .filter_map(|ws| ws.trivial_id.as_deref())
        .filter_map(|id| jj_utils::abandon_trivial_heads(ctx, &[id]).err())
        .map(|e| format!("{e:#}"))
        .collect()
}

// ---------------------------------------------------------------------------
// Workspace creation
// ---------------------------------------------------------------------------

/// Whether creating a workspace moved the *source* workspace forward, and how
/// to put it back.
///
/// Two states rather than one `Option`, because "never progressed" and
/// "progressed but the step could not be named" call for opposite handling: the
/// first needs no repair, the second must be left strictly alone and reported.
/// Collapsing them would let an unwind mutate a workspace it cannot identify.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceProgress {
    /// The source was branched from without being touched (cases 1 and 2).
    NotProgressed,
    /// The source was stepped forward (case 3).
    Progressed {
        /// The exact commit the source sat on before the step, captured after
        /// the mandatory snapshot, so it names the revision that already
        /// holds the user's pending edits.
        restore_commit: String,
        /// The exact step, or `None` when the read-back failed.
        step: Option<jujutsu::WorkspaceHeadRecord>,
    },
}

/// Create a new workspace branching from `branch_rev`, a revset evaluated in
/// `entry_ws`. Only `source_ws` is ever stepped.
///
/// 1. If `branch_rev` is not a graph head, branch directly from it.
/// 2. If it is a head but trivial (empty WIP), branch from its parent.
/// 3. If it is a head with real work, branch from it and step the source
///    workspace forward, leaving the two working-copy commits as siblings
///    rather than parent and child.
///
/// Case 3's step is a graph-shape preference, not an invariant jj imposes:
/// jj's view maps workspace names to commits many-to-one, and `jj workspace
/// add` always creates a fresh child regardless.
///
/// `contained_in` is the workspace `new_ws_path` must be inside, for nested
/// creation. It is checked again after the revision is resolved, because that
/// takes several jj processes, during which a directory on the way can be moved.
///
/// On success, return the point before the first change (step or add).
/// Returns what it did to the source *alongside* the result, not inside it: a
/// failed `jj workspace add` in case 3 leaves the source already stepped
/// forward, and a caller that only learns about the error cannot put it back.
#[allow(clippy::too_many_arguments)]
pub fn create_workspace(
    ctx: &RepoContext,
    entry_ws: &AssessedWorkspace,
    source_ws: &AssessedWorkspace,
    branch_rev: &str,
    new_ws_path: &crate::workspace_link::RetainedDir,
    msg: &str,
    author: Option<&str>,
    contained_in: Option<&AssessedWorkspace>,
) -> (SourceProgress, Result<Option<jujutsu::OpHeadId>>) {
    let mut progress = SourceProgress::NotProgressed;
    let recovery = Recovery::default();
    let junction = match resolve_junction(
        ctx,
        entry_ws,
        source_ws,
        branch_rev,
        author,
        &mut progress,
        &recovery,
    ) {
        Ok(junction) => junction,
        Err(e) => return (progress, Err(e)),
    };
    if let Some(workspace) = contained_in
        && let Err(e) = ensure_contained(workspace, new_ws_path.operational_path())
    {
        return (progress, Err(e));
    }

    let added = recovery
        .arm(ctx)
        .and_then(|()| jujutsu::create_workspace(ctx, new_ws_path, &junction, msg))
        .map_err(workspace_add_refusal)
        .context("jj workspace add failed")
        .map(|()| recovery.undo_start());
    (progress, added)
}

/// `error` from `jj workspace add`, marked as the destination's fault when jj
/// refused it as taken: a workspace of that name exists, or the directory is
/// not empty. jj raises both before writing to the destination
/// (jj 0.48.0, `cli/src/commands/workspace/add.rs:138-143`)
/// (jj 0.48.0, `cli/src/commands/workspace/add.rs:177-183`), so a partly
/// initialized destination, or any later failure, never matches. Anything
/// else, including a message a later jj words differently, is returned as is.
fn workspace_add_refusal(error: anyhow::Error) -> anyhow::Error {
    if primary_diagnostics(&error).any(is_workspace_add_collision) {
        input_refusal(CreateInput::Destination, error)
    } else {
        error
    }
}

/// `error` from resolving the user's revision, marked as the revision's fault
/// on positive evidence only: jj resolved it to other than one revision, or
/// jj itself refused the revset as unparsable or unresolvable
/// (jj 0.48.0, `lib/src/revset.rs:96-145`)
/// (jj 0.48.0, `cli/src/command_error.rs:856-872`). Backend
/// and other errors are returned as is.
#[expect(
    clippy::redundant_closure_for_method_calls,
    reason = "the method path would be `<dyn std::error::Error + 'static>::is::<T>`"
)]
fn revision_refusal(error: anyhow::Error) -> anyhow::Error {
    let refused = error
        .chain()
        .any(|cause| cause.is::<jujutsu::RevisionCountError>())
        || primary_diagnostics(&error).any(is_revset_refusal);
    if refused {
        input_refusal(CreateInput::Revision, error)
    } else {
        error
    }
}

/// The primary diagnostics of the jj command failures in `error`'s chain.
fn primary_diagnostics(error: &anyhow::Error) -> impl Iterator<Item = &str> {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<jujutsu::JjCommandError>())
        .filter_map(jujutsu::JjCommandError::primary_diagnostic)
}

/// `text` is `prefix`, something, then `suffix`, exactly.
fn matches_template(text: &str, prefix: &str, suffix: &str) -> bool {
    text.len() > prefix.len() + suffix.len() && text.starts_with(prefix) && text.ends_with(suffix)
}

fn is_workspace_add_collision(diagnostic: &str) -> bool {
    diagnostic == "Destination path exists and is not an empty directory"
        || matches_template(diagnostic, "Workspace named '", "' already exists")
}

fn is_revset_refusal(diagnostic: &str) -> bool {
    const TEMPLATES: [(&str, &str); 6] = [
        ("Revision `", "` doesn't exist"),
        ("Workspace `", "` doesn't have a working-copy commit"),
        ("Commit ID prefix `", "` is ambiguous"),
        ("Change ID prefix `", "` is ambiguous"),
        ("Change ID `", "` is divergent"),
        ("Name `", "` is conflicted"),
    ];
    diagnostic.starts_with("Failed to parse revset: ")
        || diagnostic == "An empty string is not a valid revision"
        || TEMPLATES
            .iter()
            .any(|(prefix, suffix)| matches_template(diagnostic, prefix, suffix))
}

/// Resolve the revision the new workspace branches from, evaluating the user's
/// revset in `entry_ws`. Steps the source forward when that revision is a head
/// with real work (case 3), and records it in `progress` as it happens.
fn resolve_junction(
    ctx: &RepoContext,
    entry_ws: &AssessedWorkspace,
    source_ws: &AssessedWorkspace,
    branch_rev: &str,
    author: Option<&str>,
    progress: &mut SourceProgress,
    recovery: &Recovery,
) -> Result<String> {
    // The user's revset, resolved once under their config; ji's own reads
    // below use the exact id.
    let branch =
        jujutsu::resolve_user_revision(ctx, entry_ws, branch_rev).map_err(revision_refusal)?;
    let branch_rev = branch.as_str();
    if !jj_utils::is_head(ctx, branch_rev).context("check if branch revision is a head")? {
        // Interior revision: branch directly.
        return jj_utils::resolve_change_id(ctx, branch_rev).context("resolve branch revision");
    }
    if jj_utils::is_trivial_head(ctx, branch_rev).context("check if branch revision is trivial")? {
        // Trivial head: junction is the parent.
        let parent_revset = format!("({branch_rev})-");
        return jj_utils::resolve_change_id(ctx, &parent_revset)
            .context("resolve parent of trivial head");
    }

    // Non-trivial head: junction is this revision; step source forward.
    let junction =
        jj_utils::resolve_change_id(ctx, branch_rev).context("resolve branch revision")?;
    // Snapshot source before stepping to capture pending edits into current @.
    jujutsu::snapshot_ws(ctx, source_ws)?;
    // Capture where to put the source back *before* moving it. A failure here
    // is fatal rather than best-effort: proceeding would step the source
    // forward with no recorded way back.
    let restore_commit = jujutsu::workspace_head_commit_id(ctx, source_ws)
        .context("record the source workspace's current revision before stepping it forward")?;
    let step_msg = jj_utils::make_desc(jj_utils::Op::Step, None);
    recovery.arm(ctx)?;
    let stepped = jujutsu::progress_workspace(ctx, source_ws, &step_msg, author)
        .context("step source workspace forward")?;
    *progress = SourceProgress::Progressed {
        restore_commit,
        step: stepped.step,
    };
    if let Some(e) = stepped.after_new {
        return Err(e).context("step source workspace forward");
    }
    Ok(junction)
}

// ---------------------------------------------------------------------------
// Sync
// ---------------------------------------------------------------------------

/// Outcome of a sync operation.
///
/// `warnings` and `post_errors` are kept apart: a warning is something the
/// user may want to know, while a post-operation error is a command that
/// failed on a workspace the operation directly mutated, and makes `ji sync`
/// exit non-zero. In one list, bookmark and cleanup failures would exit zero.
#[derive(Debug)]
pub enum SyncOutcome {
    /// The two workspaces already pointed at the same revision, so nothing was
    /// mutated. It still carries warnings: the protection phase runs either
    /// way, and its skips and post-op staleness are the user's to see.
    ///
    /// It also carries `post_errors`: "nothing was mutated" describes the sync,
    /// not the run. The protection phase snapshots every workspace and the
    /// Finder-metadata restore runs on this branch too, so a failure on the
    /// source or target is reachable here and must not exit zero.
    AlreadyInSync {
        warnings: Vec<String>,
        post_errors: Vec<crate::commands::types::PostOperationError>,
    },
    Done {
        warnings: Vec<String>,
        post_errors: Vec<crate::commands::types::PostOperationError>,
        /// The merge sync created, when it diverged rather than fast-forwarded.
        merge_id: Option<String>,
    },
}

/// Converge two workspaces.
///
/// Uses pre-computed head info to determine the sync strategy (fast-forward
/// or merge) via the last common ancestor, then executes the operation.
///
/// `lca` is the caller's validated last common ancestor, not a fresh
/// derivation. Re-deriving it here made this a second operation producer: the
/// bookmark plan is built from the caller's sync state, so a re-derivation
/// that disagreed would run a direction the plan did not describe.
///
/// Callers are responsible for resolving workspace staleness afterward.
pub fn sync(
    ctx: &RepoContext,
    src: WsRef<'_>,
    tgt: WsRef<'_>,
    lca: &str,
    author: Option<&str>,
    recovery: &Recovery,
) -> Result<SyncOutcome> {
    let src_head = &src.info.effective_head;
    let tgt_head = &tgt.info.effective_head;

    let src_at_lca = src_head == lca;
    let tgt_at_lca = tgt_head == lca;

    if src_at_lca && tgt_at_lca {
        return Ok(SyncOutcome::AlreadyInSync {
            warnings: Vec::new(),
            post_errors: Vec::new(),
        });
    }

    if tgt_at_lca {
        // Safety: target @ is moved to new child of source's head.
        if tgt.info.trivial_id.is_none() {
            let tgt_revset = jj_utils::ws_head_revset(tgt.name());
            if let jj_utils::RevisionSafety::AtRisk { change_id } =
                jj_utils::check_working_copy_safety(ctx, &tgt_revset, tgt.ws)?
            {
                bail!(
                    "workspace {ws_name} has undescribed work in {change_id}; \
                     describe the revision first",
                    ws_name = tgt.name()
                );
            }
        }
        let outcome = fast_forward(ctx, tgt, src.name(), src.info, author, recovery)?;
        let post_errors = step_or_post_error(ctx, src, author);
        return Ok(SyncOutcome::Done {
            warnings: outcome.warnings,
            post_errors,
            merge_id: outcome.merge_id,
        });
    }

    if src_at_lca {
        // Safety: source @ is moved to new child of target's head.
        if src.info.trivial_id.is_none() {
            let src_revset = jj_utils::ws_head_revset(src.name());
            if let jj_utils::RevisionSafety::AtRisk { change_id } =
                jj_utils::check_working_copy_safety(ctx, &src_revset, src.ws)?
            {
                bail!(
                    "workspace {ws_name} has undescribed work in {change_id}; \
                     describe the revision first",
                    ws_name = src.name()
                );
            }
        }
        let outcome = fast_forward(ctx, src, tgt.name(), tgt.info, author, recovery)?;
        let post_errors = step_or_post_error(ctx, tgt, author);
        return Ok(SyncOutcome::Done {
            warnings: outcome.warnings,
            post_errors,
            merge_id: outcome.merge_id,
        });
    }

    let outcome = merge(ctx, src, tgt, author, recovery)?;
    Ok(SyncOutcome::Done {
        warnings: outcome.warnings,
        post_errors: Vec::new(),
        merge_id: outcome.merge_id,
    })
}

/// Fast-forward the `behind` workspace to `ahead_head`.
///
/// `behind.info.trivial_id` is trusted as pre-computed, which avoids a redundant
/// `check_trivial_head` call.
///
/// Callers are responsible for resolving workspace staleness afterward.
pub fn fast_forward(
    ctx: &RepoContext,
    behind: WsRef<'_>,
    ahead_name: &str,
    ahead: &WorkspaceHeadInfo,
    author: Option<&str>,
    recovery: &Recovery,
) -> Result<OperationOutcome> {
    let ahead_head = &ahead.effective_head;
    // 1. Create FF revision: moves behind's @ to a new revision on ahead_head.
    let detail = format!(
        "{behind_name}@ to {ahead_name}@{ahead_head}",
        behind_name = behind.name()
    );
    recovery.arm(ctx)?;
    jj_utils::make_head(
        ctx,
        behind.ws,
        Some(&MutationRev::change(ahead_head)?),
        &[
            (behind.name(), &behind.info.actual_commit),
            (ahead_name, &ahead.actual_commit),
        ],
        jj_utils::Op::FastForward,
        Some(&detail),
        author,
    )
    .map_err(step_failed("fast-forward", false, recovery))?;

    // 2. Abandon the old trivial head now that the new structure is in place.
    Ok(OperationOutcome::from_warnings(find_abandon_trivial_heads(
        ctx,
        &[behind.info],
    )))
}

/// The source is already on the merge. The target must still be on its planned commit.
///
/// Returns a warning if the source was stepped but its step could not be named
/// or given its author.
fn step_after_merge(
    ctx: &RepoContext,
    src: WsRef<'_>,
    tgt: WsRef<'_>,
    merge_id: &str,
    author: Option<&str>,
) -> Result<Vec<String>> {
    let step_msg = jj_utils::make_desc(jj_utils::Op::Step, None);
    let stepped = jujutsu::progress_workspace(ctx, src.ws, &step_msg, author)
        .with_context(|| format!("step {}", src.name()))?;
    jujutsu::guarded_new(
        ctx,
        tgt.ws,
        &[(tgt.name(), &tgt.info.actual_commit)],
        &[MutationRev::change(merge_id)?],
        &step_msg,
        author,
    )
    .with_context(|| format!("step {}", tgt.name()))?;
    Ok(stepped
        .after_new
        .map(|e| format!("step {}: {e:#}", src.name()))
        .into_iter()
        .collect())
}

/// Merge two workspaces using pre-computed effective heads.
///
/// Callers are responsible for resolving workspace staleness afterward.
pub fn merge(
    ctx: &RepoContext,
    src: WsRef<'_>,
    tgt: WsRef<'_>,
    author: Option<&str>,
    recovery: &Recovery,
) -> Result<OperationOutcome> {
    let src_eff = &src.info.effective_head;
    let tgt_eff = &tgt.info.effective_head;

    // 1. Create merge with effective heads as parents.
    let detail = merge_detail(src.name(), src_eff, tgt.name(), tgt_eff);
    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));
    recovery.arm(ctx)?;
    let merge_id = jujutsu::new_merge(
        ctx,
        src.ws,
        src.info,
        Some((tgt.ws, tgt.info)),
        &[MutationRev::change(src_eff)?, MutationRev::change(tgt_eff)?],
        &merge_msg,
        author,
    )
    .map_err(step_failed("merge", false, recovery))?;

    // 2. Step both workspaces forward from the merge.
    let mut warnings = step_after_merge(ctx, src, tgt, &merge_id, author)?;

    // 3. Abandon trivial heads (non-critical cleanup).
    warnings.extend(find_abandon_trivial_heads(ctx, &[src.info, tgt.info]));

    Ok(OperationOutcome::merged(merge_id, warnings))
}

// ---------------------------------------------------------------------------
// Close (forget source, merge into target)
// ---------------------------------------------------------------------------

/// Forget the source, then merge the planned effective heads in the target workspace.
///
/// Callers are responsible for resolving workspace staleness afterward.
pub fn merge_close(
    ctx: &RepoContext,
    src: WsRef<'_>,
    tgt: WsRef<'_>,
    author: Option<&str>,
    advisories: &LateAdvisories,
    recovery: &Recovery,
) -> Result<OperationOutcome> {
    let src_eff = &src.info.effective_head;
    let tgt_eff = &tgt.info.effective_head;

    // 1. Forget source workspace, after a snapshot of its own.
    let forgotten = forget_source(ctx, src, "merge", advisories, recovery)?;

    // 2. Create merge with effective heads as parents (in target workspace).
    // new_merge auto-snapshots target (runs without --ignore-working-copy).
    let detail = merge_detail(src.name(), src_eff, tgt.name(), tgt_eff);
    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));
    let merge_id = jujutsu::new_merge(
        ctx,
        tgt.ws,
        tgt.info,
        None,
        &[MutationRev::change(src_eff)?, MutationRev::change(tgt_eff)?],
        &merge_msg,
        author,
    )
    .map_err(forgotten.step_failed("merge"))?;

    // 3. Abandon trivial heads (non-critical cleanup).
    let warnings = find_abandon_trivial_heads(ctx, &[src.info, tgt.info]);

    Ok(OperationOutcome::merged(merge_id, warnings))
}

/// Forget source, squash `range` into one commit, and merge that with target.
///
/// Check the planned `range` before forgetting the source. If it changes
/// while `jj workspace forget` runs, stop before squashing.
///
/// Callers are responsible for resolving workspace staleness afterward.
pub fn squash_close(
    ctx: &RepoContext,
    src: WsRef<'_>,
    tgt: WsRef<'_>,
    range: &jj_utils::SquashRange,
    author: Option<&str>,
    advisories: &LateAdvisories,
    recovery: &Recovery,
) -> Result<OperationOutcome> {
    let tgt_eff = &tgt.info.effective_head;

    ensure_range_current(ctx, src, range)?;
    // Read the descriptions before anything is forgotten. This query is strict
    // about record framing, and a failure after `forget_source` would leave
    // the source unregistered with no squash and no merge.
    let full_descs = chain_descriptions(ctx, range)?;

    // 1. Forget source workspace, after a snapshot of its own.
    let mut forgotten = forget_source(ctx, src, "squash", advisories, recovery)?;

    // 2-3. Squash the source's own commits into one.
    squash_chain(
        ctx,
        src,
        tgt,
        range,
        &full_descs,
        Some(&forgotten),
        recovery,
    )?;
    // With only the destination, jj has nothing to fold and records no squash.
    forgotten.squashed = range.revisions.len() > 1;

    // 4. Create merge with squashed source and target (in target workspace).
    let detail = merge_detail(src.name(), range.destination.as_arg(), tgt.name(), tgt_eff);
    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));
    let merge_id = jujutsu::new_merge(
        ctx,
        tgt.ws,
        tgt.info,
        None,
        &[range.destination.clone(), MutationRev::change(tgt_eff)?],
        &merge_msg,
        author,
    )
    .map_err(forgotten.step_failed("merge"))?;

    // 5. Abandon trivial heads.
    let warnings = find_abandon_trivial_heads(ctx, &[src.info, tgt.info]);

    Ok(OperationOutcome::merged(merge_id, warnings))
}

/// Fast-forward target to source's effective head, then forget source.
///
/// Target's `@` is reassigned directly to `src_effective_head` with `jj edit`
/// (no new commit). Target's old trivial head, if any, is abandoned.
///
/// Callers are responsible for resolving workspace staleness afterward.
pub fn fast_forward_close(
    ctx: &RepoContext,
    src: WsRef<'_>,
    tgt: &AssessedWorkspace,
    tgt_info: &WorkspaceHeadInfo,
    advisories: &LateAdvisories,
    recovery: &Recovery,
) -> Result<OperationOutcome> {
    // 1. Forget source workspace. src_effective_head remains in the graph.
    let forgotten = forget_source(ctx, src, "fast-forward", advisories, recovery)?;

    // 2. Move target's @ directly onto src_effective_head (no new commit).
    let head = MutationRev::change(&src.info.effective_head)?;
    jj_utils::edit_workspace_head(
        ctx,
        tgt,
        &head,
        (tgt.name(), &tgt_info.actual_commit),
        || mutation_rev::refuse_id_shaped_refs(ctx),
    )
    .map_err(forgotten.step_failed("fast-forward"))?;

    // 3. Abandon target's old trivial head, if any.
    Ok(OperationOutcome::from_warnings(find_abandon_trivial_heads(
        ctx,
        &[tgt_info],
    )))
}

/// Rebase source's unique chain onto target's effective head.
///
/// Produces linear history: source commits are replayed on top of the target
/// head instead of creating a merge commit. Only the target is stepped forward;
/// the source stays at its rebased effective head.
///
/// Callers are responsible for resolving workspace staleness afterward.
pub fn rebase(
    ctx: &RepoContext,
    src_info: &WorkspaceHeadInfo,
    tgt: WsRef<'_>,
    lca: &str,
    author: Option<&str>,
    recovery: &Recovery,
) -> Result<OperationOutcome> {
    let src_eff = &src_info.effective_head;
    let tgt_eff = &tgt.info.effective_head;

    // 1. Rebase source's unique chain onto target's effective head.
    // `roots()` is resolved by an isolated read, so a user alias cannot change
    // which revisions move.
    let source_revset = format!("roots({lca}..{src_eff})");
    let (source, onto) = mutation_rev::resolve_changes(ctx, &source_revset)
        .and_then(|source| Ok((source, MutationRev::change(tgt_eff)?)))
        .map_err(step_failed("rebase", false, recovery))?;
    recovery.arm(ctx)?;
    jujutsu::rebase_source(ctx, &source, &onto).map_err(step_failed("rebase", false, recovery))?;

    // 2. Step target forward (no-op if already has trivial head).
    jj_utils::step_head(ctx, tgt.ws, None, author)?;

    Ok(OperationOutcome::default())
}

/// Squash source's own commits ([`jj_utils::SquashRange`]) into one, then
/// confluence-merge with the target.
///
/// `range` is what planning resolved. If it has changed since, this
/// fails before the squash.
///
/// Callers are responsible for resolving workspace staleness afterward.
pub fn squash(
    ctx: &RepoContext,
    src: WsRef<'_>,
    tgt: WsRef<'_>,
    range: &jj_utils::SquashRange,
    author: Option<&str>,
    recovery: &Recovery,
) -> Result<OperationOutcome> {
    let tgt_eff = &tgt.info.effective_head;

    // Preserve pending target edits before the squash itself.
    jujutsu::snapshot_ws(ctx, tgt.ws)?;

    // 1-2. Squash the source's own commits into one. Nothing has been mutated
    // yet beyond the target snapshot, so a failed query simply propagates
    // rather than needing a recovery policy.
    let full_descs = chain_descriptions(ctx, range)?;
    squash_chain(ctx, src, tgt, range, &full_descs, None, recovery)?;

    // A squash can replace the source's working copy with an empty child
    // of the destination. Verify that new head, then pin it for the merge.
    let squashed = jj_utils::resolve_workspace_head_info(ctx, src.name())?;
    anyhow::ensure!(
        squashed.effective_head == range.destination.as_arg(),
        "source workspace changed after the squash; please retry"
    );
    // 3. Create merge with squashed source and target.
    let detail = merge_detail(src.name(), range.destination.as_arg(), tgt.name(), tgt_eff);
    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&detail));
    recovery.arm(ctx)?;
    let merge_id = jujutsu::new_merge(
        ctx,
        src.ws,
        &squashed,
        Some((tgt.ws, tgt.info)),
        &[range.destination.clone(), MutationRev::change(tgt_eff)?],
        &merge_msg,
        author,
    )
    .map_err(step_failed("merge", true, recovery))?;

    // 5. Step both workspaces forward from the merge.
    let mut warnings = step_after_merge(ctx, src, tgt, &merge_id, author)?;

    // 6. Abandon both trivial heads.
    // Source trivial head is outside the squash range (beyond src_eff)
    // and persists as an orphan after the squash. Must explicitly abandon.
    warnings.extend(find_abandon_trivial_heads(ctx, &[src.info, tgt.info]));

    Ok(OperationOutcome::merged(merge_id, warnings))
}

/// Merge using actual `@` heads, with pre-computed head info.
///
/// Callers are responsible for resolving workspace staleness afterward.
pub fn merge_abandon_parents_old(
    ctx: &RepoContext,
    src: WsRef<'_>,
    tgt: WsRef<'_>,
    author: Option<&str>,
    recovery: &Recovery,
) -> Result<OperationOutcome> {
    let src_head = &src.info.actual_head;
    let tgt_head = &tgt.info.actual_head;
    let src_eff = &src.info.effective_head;
    let tgt_eff = &tgt.info.effective_head;

    // 1. Create merge with actual heads as parents.
    let merge_detail = format!(
        "{tgt_name}@{tgt_eff} into {src_name}@{src_eff}",
        tgt_name = tgt.name(),
        src_name = src.name()
    );
    let merge_msg = jj_utils::make_desc(jj_utils::Op::Merge, Some(&merge_detail));
    recovery.arm(ctx)?;
    let merge_id = jujutsu::new_merge(
        ctx,
        src.ws,
        src.info,
        Some((tgt.ws, tgt.info)),
        &[
            MutationRev::change(src_head)?,
            MutationRev::change(tgt_head)?,
        ],
        &merge_msg,
        author,
    )
    .map_err(step_failed("merge", false, recovery))?;

    // 2. Step both workspaces forward from the merge.
    let step_msg = jj_utils::make_desc(jj_utils::Op::Step, None);
    jujutsu::new_on_in_workspace(
        ctx,
        src.ws,
        &MutationRev::change(&merge_id)?,
        &step_msg,
        author,
    )
    .with_context(|| format!("step {}", src.name()))?;
    jujutsu::new_on_in_workspace(
        ctx,
        tgt.ws,
        &MutationRev::change(&merge_id)?,
        &step_msg,
        author,
    )
    .with_context(|| format!("step {}", tgt.name()))?;

    // 3. Abandon trivial heads; jj rebases the merge onto their parents.
    let warnings = find_abandon_trivial_heads(ctx, &[src.info, tgt.info]);

    Ok(OperationOutcome::merged(merge_id, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jujutsu::{OpHeadId, OpHeads};

    #[test]
    fn recovery_from_one_head_names_its_twelve_hex_prefix() {
        let id = OpHeadId::parse(&"0123456789abcdef".repeat(8)).unwrap();
        let recovery = Recovery::from_heads(&OpHeads::sorted_for_test(vec![id]));
        assert_eq!(
            recovery.hint(),
            " (jj op restore 0123456789ab undoes this command and later changes, \
             including saved file edits)"
        );
    }

    #[test]
    fn recovery_from_two_heads_uses_the_fallback_hint() {
        let ids = ["a", "b"]
            .map(|hex| OpHeadId::parse(&hex.repeat(128)).unwrap())
            .to_vec();
        let recovery = Recovery::from_heads(&OpHeads::sorted_for_test(ids));
        assert_eq!(recovery.hint(), " (see jj op log to recover)");
    }

    fn jj_failure(stderr: &str) -> anyhow::Error {
        anyhow::Error::new(jujutsu::JjCommandError::for_test(
            &["log", "--revision", "x"],
            stderr,
        ))
        .context("resolving revision x")
    }

    fn refused(error: anyhow::Error) -> Option<crate::commands::create::CreateInput> {
        crate::commands::create::refused_input(&error)
    }

    const REVSET_REFUSALS: [&str; 8] = [
        "Failed to parse revset: Syntax error",
        "Revision `zz` doesn't exist",
        "Workspace `nosuch` doesn't have a working-copy commit",
        "An empty string is not a valid revision",
        "Commit ID prefix `ab` is ambiguous",
        "Change ID prefix `ab` is ambiguous",
        "Change ID `abcd` is divergent",
        "Name `main` is conflicted",
    ];

    #[test]
    fn revset_refusals_are_revision_input() {
        use crate::commands::create::CreateInput;
        for message in REVSET_REFUSALS {
            for stderr in [
                format!("Error: {message}"),
                format!("Error: {message}\nCaused by:  --> 1:4\nHint: Did you mean `za`?"),
                format!("Warning: Deprecated config\nError: {message}"),
            ] {
                assert_eq!(
                    refused(revision_refusal(jj_failure(&stderr))),
                    Some(CreateInput::Revision),
                    "{stderr:?}"
                );
            }
        }
        let count = anyhow::Error::new(jujutsu::RevisionCountError::for_test("all()", 3));
        assert_eq!(
            refused(revision_refusal(count)),
            Some(CreateInput::Revision)
        );
    }

    #[test]
    fn a_phrase_outside_the_primary_diagnostic_does_not_match() {
        for stderr in [
            "Error: Unexpected error from commit backend\nCaused by: Revision `zz` doesn't exist",
            "Error: Something else\nHint: Revision `zz` doesn't exist",
            "Error: Revision `zz` doesn't exist, and more",
            "Hint: Revision `zz` doesn't exist",
        ] {
            assert_eq!(
                refused(revision_refusal(jj_failure(stderr))),
                None,
                "{stderr:?}"
            );
        }
    }

    #[test]
    fn backend_and_other_jj_errors_are_not_input() {
        for stderr in [
            "Error: Unexpected error from commit backend",
            "Error: Failed to load repo",
            "Internal error: something",
        ] {
            assert_eq!(
                refused(revision_refusal(jj_failure(stderr))),
                None,
                "{stderr:?}"
            );
        }
    }

    #[test]
    fn spawn_and_decode_failures_are_not_input() {
        for error in [
            anyhow::anyhow!("failed to run jj log"),
            anyhow::anyhow!("invalid utf-8"),
            anyhow::anyhow!("user revision: expected value at line 1 column 1"),
        ] {
            assert_eq!(refused(revision_refusal(error)), None);
            assert_eq!(
                refused(workspace_add_refusal(anyhow::anyhow!("failed to run jj"))),
                None
            );
        }
    }

    #[test]
    fn workspace_add_collisions_are_destination_input() {
        use crate::commands::create::CreateInput;
        for stderr in [
            "Error: Workspace named 'feat' already exists",
            "Hint: check a large file\nError: Workspace named 'feat' already exists",
            "Warning: skipped files\nHint: check them\nError: Destination path exists and is not an empty directory",
            "Error: Destination path exists and is not an empty directory",
        ] {
            let error = anyhow::Error::new(jujutsu::JjCommandError::for_test(
                &["workspace", "add", "/x/feat"],
                stderr,
            ));
            assert_eq!(
                refused(workspace_add_refusal(error)),
                Some(CreateInput::Destination),
                "{stderr:?}"
            );
        }
    }

    #[test]
    fn other_workspace_add_failures_are_not_input() {
        for stderr in [
            "Error: Failed to create Git worktree",
            "Error: Failed to create Git worktree\nHint: try again\nError: Workspace named 'feat' already exists",
            "Internal error: failed\nCaused by:\nError: Workspace named 'feat' already exists",
            "Error: Workspace named 'feat' already exists in another way",
            "Error: Revision `zz` doesn't exist",
        ] {
            let error = anyhow::Error::new(jujutsu::JjCommandError::for_test(
                &["workspace", "add", "/x/feat"],
                stderr,
            ));
            assert_eq!(refused(workspace_add_refusal(error)), None, "{stderr:?}");
        }
    }

    #[test]
    fn earlier_operational_failures_are_not_input() {
        // Only the add's own error is read for collisions: a failure before it
        // (here, stepping the source forward) is never one.
        let stepped = anyhow::anyhow!("step source workspace forward")
            .context("Workspace named 'feat' already exists");
        assert_eq!(refused(revision_refusal(stepped)), None);
    }
}
