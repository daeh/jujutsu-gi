use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::mutation_rev::MutationRev;
use crate::workspace_link::{AssessedWorkspace, RepoContext};
use crate::{hooks, jj_json, jujutsu};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeadRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    #[serde(rename = "empty")]
    is_empty: bool,
    #[serde(rename = "merge")]
    is_merge: bool,
    description: String,
}

const TMPL_ID_EMPTY_MERGE_DESC: &str = r#"json({"change_id" => change_id, "empty" => empty, "merge" => parents.len() > 1, "description" => description}) ++ "\n""#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BookmarksDescRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    #[serde(rename = "has_bookmarks")]
    has_bookmark: bool,
    description: String,
}

const TMPL_ID_BOOKMARKS_DESC: &str = r#"json({"change_id" => change_id, "has_bookmarks" => bookmarks.len() > 0, "description" => description}) ++ "\n""#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeIdRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
}

const TMPL_CHANGE_ID: &str = r#"json({"change_id" => change_id}) ++ "\n""#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChainEmptinessRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    empty: bool,
}

const TMPL_ID_EMPTY: &str = r#"json({"change_id" => change_id, "empty" => empty}) ++ "\n""#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptinessRecord {
    empty: bool,
}

const TMPL_EMPTY: &str = r#"json({"empty" => empty}) ++ "\n""#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WalkRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    #[serde(deserialize_with = "jj_json::commit_id")]
    commit_id: String,
    empty: bool,
    parents: usize,
    description: String,
}

const TMPL_ID_EMPTY_PARENTS_DESC: &str = r#"json({"change_id" => change_id, "commit_id" => commit_id, "empty" => empty, "parents" => parents.len(), "description" => description}) ++ "\n""#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderedDescriptionRecord {
    rendered: String,
}

fn new_description_template(template: &str) -> String {
    format!(r#"json({{"rendered" => stringify({template})}}) ++ "\n""#)
}

// ---------------------------------------------------------------------------
// Structured descriptions
// ---------------------------------------------------------------------------

/// Namespace prefix for ji-generated commit descriptions.
pub const PREFIX: &str = "ji::";

/// Operation types for structured commit descriptions.
pub enum Op {
    Step,
    FastForward,
    Merge,
    Squash,
}

impl Op {
    /// The canonical operation name.
    pub fn operation(&self) -> &'static str {
        match self {
            Self::Step => "step-forward",
            Self::FastForward => "fast-forward",
            Self::Merge => "merge",
            Self::Squash => "squash",
        }
    }
}

/// Build a structured commit description.
///
/// Returns `"({PREFIX}{label})"` when `detail` is `None` or empty,
/// or `"({PREFIX}{label}) {detail}"` otherwise.
pub fn make_desc(op: Op, detail: Option<&str>) -> String {
    let operation = op.operation();
    match detail.filter(|s| !s.is_empty()) {
        Some(d) => format!("({PREFIX}{operation}) {d}"),
        None => format!("({PREFIX}{operation})"),
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Build the `"<ws_name>"` revset fragment for a workspace (without the `@` suffix).
fn ws_at_revset(ws_name: &str) -> String {
    format!(r#""{}""#, jujutsu::escape_revset_string(ws_name))
}

/// Change IDs of revisions unique to a workspace relative to default
/// (`"default"@.."<ws>"@`), the same set `list_workspaces` builds its
/// per-workspace revision lists from (`jujutsu::RICH_LIST_TEMPLATE`, there as
/// `default@..commit_id(<working-copy commit>)`). Neither names a workspace by
/// change id, so a divergent working-copy change cannot make the query
/// unresolvable. Not an LCA-relative range: the LCA is
/// source-vs-target and diverges from this definition for non-default targets.
pub fn workspace_unique_change_ids(ctx: &RepoContext, ws_name: &str) -> Result<Vec<String>> {
    let revset = format!("{}..{}", ws_head_revset("default"), ws_head_revset(ws_name));
    let out = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &revset,
            "--template",
            TMPL_CHANGE_ID,
        ],
    )?;
    // jj's log order (newest first); a query, so there is no requested order.
    parse_change_ids(&out, "workspace revisions")
}

/// Parse [`TMPL_CHANGE_ID`] output into validated change ids, in jj's order.
///
/// Both callers feed an abandonment decision, so anything that is not a
/// change id must fail here: a stray stdout warning, a truncated id or a
/// repeated row would otherwise become a "revision", either aborting a
/// legitimate close through a set mismatch or reaching `jj abandon`.
fn parse_change_ids(out: &str, what: &str) -> Result<Vec<String>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut ids = Vec::new();
    for record in jj_json::json_lines::<ChangeIdRecord>(out, what)? {
        let id = record.change_id;
        anyhow::ensure!(
            seen.insert(id.clone()),
            "{what} reports {id} more than once"
        );
        ids.push(id);
    }
    Ok(ids)
}

/// Build the `"<ws_name>"@` revset for a workspace's working-copy commit.
pub fn ws_head_revset(ws_name: &str) -> String {
    format!("{}@", ws_at_revset(ws_name))
}

/// Query a single revision's `change_id`, in full.
///
/// A bare `change_id` template renders the complete 32-character reversed-hex
/// identity (jj 0.48.0, `git-backend/src/git_backend.rs:92`)
/// (jj 0.48.0, `cli/src/commit_templater.rs:3052-3061`).
///
/// Errors if the revset matches more than one revision. A revset matching
/// *zero* revisions is not an error: it returns an empty string, so
/// callers that require a revision must check for it.
pub(crate) fn resolve_change_id(ctx: &RepoContext, revset: &str) -> Result<String> {
    let output = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            revset,
            "--template",
            TMPL_CHANGE_ID,
        ],
    )?;
    Ok(
        jj_json::json_opt_line::<ChangeIdRecord>(&output, &format!("revision {revset}"))?
            .map(|record| record.change_id)
            .unwrap_or_default(),
    )
}

/// Filter a list of change IDs to only those that still exist in the repo.
///
/// Wraps each ID in `present()` so that missing IDs resolve to `none()`
/// instead of erroring (a bare union revset fails on any missing member).
pub fn filter_existing_revisions<'a>(
    ctx: &RepoContext,
    change_ids: &[&'a str],
) -> Result<Vec<&'a str>> {
    if change_ids.is_empty() {
        return Ok(Vec::new());
    }
    let revset = change_ids
        .iter()
        .map(|id| format!("present({id})"))
        .collect::<Vec<_>>()
        .join(" | ");
    let out = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &revset,
            "--template",
            TMPL_CHANGE_ID,
        ],
    )?;
    let found = parse_change_ids(&out, "surviving revisions")?;
    keep_requested_survivors(change_ids, &found)
}

/// Reduce jj's answer to the requested ids that survived, in the requested
/// order.
///
/// Separate from its caller so tests can reach both rules.
///
/// A result outside the requested set is corruption, not an extra candidate.
/// Every id returned goes to `jj abandon`, and the revset is a union of
/// `present(<id>)` over exactly the requested ids, so jj cannot legitimately
/// answer with anything else.
///
/// The requested order matters: `abandon_trivial_heads` abandons sequentially
/// from tip toward base and re-checks between steps, so jj's log order is not
/// interchangeable with the caller's. Filtering the input rather than returning
/// jj's rows keeps that order.
fn keep_requested_survivors<'a>(requested: &[&'a str], found: &[String]) -> Result<Vec<&'a str>> {
    let asked: HashSet<&str> = requested.iter().copied().collect();
    for id in found {
        anyhow::ensure!(
            asked.contains(id.as_str()),
            "surviving revisions reports {id}, which was not among the revisions asked about"
        );
    }
    let found: HashSet<&str> = found.iter().map(String::as_str).collect();
    Ok(requested
        .iter()
        .copied()
        .filter(|id| found.contains(id))
        .collect())
}

/// Check whether a revision's description is trivial.
///
/// Returns `true` if any of:
/// - empty
/// - single word (no whitespace)
/// - a single line starting with `(ji::` (ji-generated marker)
/// - matches jj's configured `templates.new_description` for this revision
fn is_trivial_description(ctx: &RepoContext, revset: &str, desc: &str) -> Result<bool> {
    let d = desc.trim();
    if d.is_empty() {
        return Ok(true);
    }
    if !d.contains(char::is_whitespace) {
        return Ok(true);
    }
    if !d.contains('\n') && d.starts_with(&format!("({PREFIX}")) {
        return Ok(true);
    }
    matches_default_new_description(ctx, revset, d)
}

/// Check if `desc` matches the description jj's `templates.new_description`
/// would generate for `revset`.
///
/// A failed config query or render is an error, not `false`. Answering "not
/// the default" without an answer would make the revision non-trivial, which
/// sync and close treat as work to preserve rather than a placeholder to skip.
///
/// Uses `config get`, which exits 1 both for an unset key and for a failed
/// query. That is safe here because `templates.new_description` has a built-in
/// default (jj 0.48.0, `cli/src/config/templates.toml:21`), so the unset case
/// does not arise and every nonzero exit is a failure.
///
/// Not `jj config list --include-defaults`: jj supports command-conditioned
/// configuration via `--when.commands`
/// (jj 0.48.0, `cli/tests/test_config_command.rs:1711-1759`), so `config list` can resolve
/// a different value than the `jj new` this predicts. That would make a
/// described revision look jj-generated and feed it to trivial-head cleanup,
/// which is worse than the boundary-whitespace fidelity `config list` offers.
/// Neither query exactly emulates what `jj new` would resolve.
fn matches_default_new_description(ctx: &RepoContext, revset: &str, desc: &str) -> Result<bool> {
    let template = jujutsu::run_jj(ctx, &["config", "get", "templates.new_description"])
        .context("querying templates.new_description")?;
    if template.is_empty() {
        return Ok(false);
    }

    let template = new_description_template(&template);
    let default_desc = jujutsu::run_jj(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            revset,
            "--template",
            &template,
        ],
    )
    .context("rendering templates.new_description")?;
    let record: RenderedDescriptionRecord =
        jj_json::json_line(&default_desc, "templates.new_description")?;
    Ok(desc.trim() == record.rendered.trim())
}

/// Returns `Some(change_id)` if the revision is a trivial head, `None` otherwise.
///
/// A revision is a trivial head iff it:
/// 0. is a graph head (no descendants)
/// 1. is empty (no file changes)
/// 2. is not a merge (single parent only)
/// 3. has a trivial description
pub fn check_trivial_head(ctx: &RepoContext, revset: &str) -> Result<Option<String>> {
    // Filter to heads only via revset: exclude revisions that are parents of
    // their own children (i.e. revisions that have descendants).
    let head_revset = format!("({revset}) ~ parents(children({revset}))");
    let template = TMPL_ID_EMPTY_MERGE_DESC;
    let stdout = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &head_revset,
            "--template",
            template,
        ],
    )?;

    // Empty output means the revision is not a head.
    if stdout.is_empty() {
        return Ok(None);
    }

    let head = parse_head_record(&stdout, "trivial-head")?;

    // Merge commits are never trivial: their @- resolves to multiple parents.
    if !head.is_empty || head.is_merge {
        return Ok(None);
    }

    if is_trivial_description(ctx, revset, &head.description)? {
        Ok(Some(head.change_id))
    } else {
        Ok(None)
    }
}

/// The callers handle absence; a malformed or extra record fails closed.
fn parse_head_record(stdout: &str, what: &str) -> Result<HeadRecord> {
    jj_json::json_line(stdout, what)
}

/// All head data needed by sync/close dialogs for a single workspace.
pub struct WorkspaceHeadInfo {
    /// Change ID of the effective head (@ if non-trivial, @- if trivial).
    pub effective_head: String,
    /// Change ID of the actual @ (always the literal working-copy revision).
    pub actual_head: String,
    /// If @ is a trivial head, its change ID; None otherwise.
    pub trivial_id: Option<String>,
    /// Consecutive trivial revisions skipped between the actual and effective
    /// heads, ordered from the actual head toward the effective head.
    pub trivial_ids: Vec<String>,
}

/// Resolve effective head, actual head, and triviality for a workspace in 1-2 jj calls.
///
/// Reuses data from `check_trivial_head`'s internal query, avoiding the 3-5 calls
/// required when invoking `find_effective_head` and `check_trivial_head` separately.
pub fn resolve_workspace_head_info(ctx: &RepoContext, ws_name: &str) -> Result<WorkspaceHeadInfo> {
    let ws = ws_at_revset(ws_name);
    let ws_at = format!("{ws}@");

    // Call 1: head check + data retrieval (same query as check_trivial_head).
    let head_revset = format!("({ws_at}) ~ parents(children({ws_at}))");
    let template = TMPL_ID_EMPTY_MERGE_DESC;
    let stdout = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &head_revset,
            "--template",
            template,
        ],
    )?;

    if stdout.is_empty() {
        // @ is not a graph head: not trivial, effective head = actual head = @.
        // Call 2: resolve @'s change_id.
        let actual = resolve_change_id(ctx, &ws_at)?;
        return Ok(WorkspaceHeadInfo {
            effective_head: actual.clone(),
            actual_head: actual,
            trivial_id: None,
            trivial_ids: Vec::new(),
        });
    }

    // Malformed output aborts rather than falling back to `@`: sync and close
    // act on the effective head, and a fallback would be indistinguishable from
    // the legitimate "`@` is not a graph head" case above.
    let head = parse_head_record(&stdout, "workspace head")?;
    let change_id = head.change_id;

    // @ is a graph head. We have its change_id. Check triviality.
    // Merge commits are never trivial: their @- resolves to multiple parents.
    let is_trivial =
        head.is_empty && !head.is_merge && is_trivial_description(ctx, &ws_at, &head.description)?;

    if is_trivial {
        // Walk back past any stacked trivial-content ancestors.
        let target = find_nontrivial_target(ctx, &format!("{ws}@-"))?;
        let mut trivial_ids = vec![change_id.clone()];
        trivial_ids.extend(target.skipped_trivial_ids);
        Ok(WorkspaceHeadInfo {
            effective_head: target.change_id,
            actual_head: change_id.clone(),
            trivial_id: Some(change_id),
            trivial_ids,
        })
    } else {
        // @ is a head but not trivial. Effective head = actual head.
        // No extra call needed; we already have change_id from the template output.
        Ok(WorkspaceHeadInfo {
            effective_head: change_id.clone(),
            actual_head: change_id,
            trivial_id: None,
            trivial_ids: Vec::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Returns `true` if the revision has no descendants (is a graph head).
pub fn is_head(ctx: &RepoContext, revset: &str) -> Result<bool> {
    let head_revset = format!("({revset}) ~ parents(children({revset}))");
    let out = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &head_revset,
            "--template",
            TMPL_CHANGE_ID,
        ],
    )?;
    Ok(jj_json::json_opt_line::<ChangeIdRecord>(&out, "head query")?.is_some())
}

/// Returns `true` if the revision identified by `revset` is a trivial head:
/// a graph head, empty, and with a trivial description.
pub fn is_trivial_head(ctx: &RepoContext, revset: &str) -> Result<bool> {
    Ok(check_trivial_head(ctx, revset)?.is_some())
}

// ---------------------------------------------------------------------------
// Revision safety checks
// ---------------------------------------------------------------------------

/// Result of a revision safety check.
#[derive(Debug)]
pub enum RevisionSafety {
    /// No risk of work loss.
    Safe,
    /// Revision has file changes but no description, so it is at risk of being lost.
    AtRisk { change_id: String },
}

/// Check whether orphaning a head revision would risk losing work.
///
/// Returns `AtRisk` only when all of:
/// 1. The revision is a graph head (no descendants)
/// 2. It has no local bookmarks (not findable by name)
/// 3. Its description is whitespace-only (user never described it)
/// 4. It is non-empty after snapshot (has file changes worth preserving)
///
/// Short-circuits cheapest checks first; snapshot is deferred to step 4.
///
/// `ws`: pass `Some` when checking `@` of a live workspace so jj auto-snapshots
/// pending working-directory edits before the emptiness query. Pass `None` for
/// already-committed revisions. The handle, not a path: the snapshotting query
/// runs *inside* that workspace and revalidates it first.
pub fn check_revision_safety(
    ctx: &RepoContext,
    revset: &str,
    ws: Option<&AssessedWorkspace>,
) -> Result<RevisionSafety> {
    // Step 1: head + bookmark + description: one jj call, --ignore-working-copy.
    let head_revset = format!("({revset}) ~ parents(children({revset}))");
    let template = TMPL_ID_BOOKMARKS_DESC;
    let out = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &head_revset,
            "--template",
            template,
        ],
    )?;

    if out.is_empty() {
        return Ok(RevisionSafety::Safe); // not a head
    }

    let Some(record) = parse_bookmarks_desc(&out, "revision safety")? else {
        return Ok(RevisionSafety::Safe); // not a head
    };
    if record.has_bookmark {
        return Ok(RevisionSafety::Safe); // findable by bookmark
    }
    if !record.description.trim().is_empty() {
        return Ok(RevisionSafety::Safe); // user described it
    }

    // Step 2: emptiness, with a snapshot if a workspace was provided.
    check_emptiness(ctx, revset, ws, &record.change_id)
}

/// Absence is safe; malformed data and additional records are errors.
fn parse_bookmarks_desc(out: &str, what: &str) -> Result<Option<BookmarksDescRecord>> {
    jj_json::json_opt_line(out, what)
}

/// Check whether displacing a working-copy revision would risk losing work.
///
/// Like [`check_revision_safety`] but skips the head check. Use when the
/// revision's descendants don't protect it from loss, e.g. `fast_forward_close`
/// displaces target `@` via `jj edit`, and the target `@` always has descendants
/// (the source chain) but the working-directory edits can still be lost.
///
/// `ws` triggers jj auto-snapshot before the emptiness query.
pub fn check_working_copy_safety(
    ctx: &RepoContext,
    revset: &str,
    ws: &AssessedWorkspace,
) -> Result<RevisionSafety> {
    // Step 1: bookmark + description: one jj call, --ignore-working-copy.
    let template = TMPL_ID_BOOKMARKS_DESC;
    let out = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            revset,
            "--template",
            template,
        ],
    )?;

    if out.is_empty() {
        return Ok(RevisionSafety::Safe); // revision doesn't exist
    }

    let Some(record) = parse_bookmarks_desc(&out, "working-copy safety")? else {
        return Ok(RevisionSafety::Safe); // revision doesn't exist
    };
    if record.has_bookmark {
        return Ok(RevisionSafety::Safe);
    }
    if !record.description.trim().is_empty() {
        return Ok(RevisionSafety::Safe);
    }

    // Step 2: emptiness, always snapshotting via the workspace.
    check_emptiness(ctx, revset, Some(ws), &record.change_id)
}

/// Check whether abandoning a chain of revisions would risk losing work.
///
/// Unlike [`check_revision_safety`], skips the head check because the entire
/// chain is being destroyed (interior nodes' descendants are also victims).
///
/// Returns change IDs of at-risk revisions (non-empty with whitespace-only
/// description).
pub fn check_chain_safety(
    ctx: &RepoContext,
    change_ids: &[&str],
    ws: Option<&AssessedWorkspace>,
) -> Result<Vec<String>> {
    if change_ids.is_empty() {
        return Ok(Vec::new());
    }

    // Step 1: bulk description query, --ignore-working-copy.
    // JSON strings keep multi-line descriptions inside their records.
    let revset = change_ids.join(" | ");
    let template = jujutsu::TMPL_ID_DESC;
    let out = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &revset,
            "--template",
            template,
        ],
    )?;

    // Strict framing: a forged record with an empty description would mark
    // another revision undescribed, and undescribed feeds disposability.
    let undescribed: Vec<String> = jujutsu::id_desc_records(&out)?
        .into_iter()
        .filter_map(|record| {
            record
                .description
                .trim()
                .is_empty()
                .then_some(record.change_id)
        })
        .collect();

    if undescribed.is_empty() {
        return Ok(Vec::new());
    }

    // Step 2: bulk emptiness query. With a workspace, snapshot it first so
    // pending edits count, then read under the isolated policy: a live read
    // would also carry the user's aliases.
    let empty_revset = undescribed.join(" | ");
    let args = [
        "log",
        "--no-graph",
        "--revision",
        &empty_revset,
        "--template",
        TMPL_ID_EMPTY,
    ];
    let empty_out = if let Some(ws) = ws {
        jujutsu::snapshot_ws(ctx, ws)?;
        jujutsu::run_jj_ws_read(ctx, ws, &args)?
    } else {
        jujutsu::run_jj_read(ctx, &args)?
    };

    parse_chain_emptiness(
        &empty_out,
        &undescribed.iter().map(String::as_str).collect::<Vec<_>>(),
    )
}

/// Parse [`TMPL_ID_EMPTY`] output into the change ids that are not empty:
/// the ones whose abandonment would lose work.
///
/// Every record must decode: a record that silently dropped out would not be
/// reported at risk, which is what lets the caller abandon it.
///
/// A requested id that is absent from the result is not an error:
/// `requested` was read by an earlier query, and a revision can legitimately be
/// abandoned or rewritten between the two. Absent means "no longer there to
/// lose". An id that is present but was never asked about is an error, since
/// this list decides what may be abandoned.
fn parse_chain_emptiness(out: &str, requested: &[&str]) -> Result<Vec<String>> {
    let asked: HashSet<&str> = requested.iter().copied().collect();
    let mut seen: HashSet<String> = HashSet::with_capacity(requested.len());
    let mut at_risk: Vec<String> = Vec::new();
    for record in jj_json::json_lines::<ChainEmptinessRecord>(out, "chain emptiness")? {
        let id = record.change_id;
        anyhow::ensure!(
            asked.contains(id.as_str()),
            "chain emptiness reports {id}, which was not among the revisions asked about"
        );
        anyhow::ensure!(
            seen.insert(id.clone()),
            "chain emptiness reports {id} more than once"
        );
        // Same reading as `check_emptiness`: an unparseable value is an error.
        if !record.empty {
            at_risk.push(id);
        }
    }
    Ok(at_risk)
}

/// Shared emptiness check for safety functions. With a workspace, snapshots it
/// and then reads in it; without one, reads recorded state. The read is always
/// isolated from the user's aliases.
///
/// An unparseable emptiness value is an error here and in
/// [`check_chain_safety`]: the answer was not obtained, and neither warning
/// nor abandoning is defensible without it.
fn check_emptiness(
    ctx: &RepoContext,
    revset: &str,
    ws: Option<&AssessedWorkspace>,
    change_id: &str,
) -> Result<RevisionSafety> {
    let args = [
        "log",
        "--no-graph",
        "--revision",
        revset,
        "--template",
        TMPL_EMPTY,
    ];
    let out = if let Some(ws) = ws {
        jujutsu::snapshot_ws(ctx, ws)?;
        jujutsu::run_jj_ws_read(ctx, ws, &args)?
    } else {
        jujutsu::run_jj_read(ctx, &args)?
    };

    if jj_json::json_line::<EmptinessRecord>(&out, "emptiness")?.empty {
        Ok(RevisionSafety::Safe)
    } else {
        Ok(RevisionSafety::AtRisk {
            change_id: change_id.to_string(),
        })
    }
}

/// Abandon the unreferenced prefix of a trivial chain.
///
/// IDs must be ordered from the former workspace tip toward its effective
/// head. Each revision is re-checked immediately before it is abandoned; doing
/// this sequentially makes the next interior revision a head before checking
/// it. A bookmark stops cleanup and is preserved exactly; bookmark policy is
/// the caller's responsibility.
pub fn abandon_trivial_heads(ctx: &RepoContext, change_ids: &[&str]) -> Result<()> {
    let existing = filter_existing_revisions(ctx, change_ids)?;
    for id in existing {
        if !jujutsu::local_bookmarks_on(ctx, id)?.is_empty() {
            break;
        }
        anyhow::ensure!(
            check_trivial_head(ctx, id)?.is_some(),
            "revision is no longer a trivial head: {id}"
        );
        jujutsu::abandon_revisions(ctx, &[MutationRev::change(id)?])?;
    }
    Ok(())
}

/// Return the change-id of the effective head for a workspace.
///
/// One definition, shared with planning: `@` when it is not a trivial graph
/// head, otherwise the first ancestor with content, walking back from `@-`.
/// This is [`resolve_workspace_head_info`]; the wrapper exists for callers that
/// want only the head.
///
/// There used to be a second, ungated walk here that started at `@` instead.
/// It disagreed with the gated one for an interior `@` that is empty and
/// trivially described, and again at the depth limit, so a single operation
/// could plan against one revision and place a bookmark on another.
pub fn find_effective_head(ctx: &RepoContext, ws_name: &str) -> Result<String> {
    Ok(resolve_workspace_head_info(ctx, ws_name)?.effective_head)
}

/// Maximum depth to walk backward through trivial-content ancestors.
const MAX_TRIVIAL_WALK: usize = 10;

/// Walk backward from `starting_revset` to find the first revision with
/// non-trivial content (non-empty or meaningful description).
///
/// Unlike `check_trivial_head`, this checks content, not graph position:
/// a revision doesn't need to be a graph head to be skipped. This applies
/// when `@` is trivial and `@-` is also empty: after `@` is abandoned, `@-`
/// becomes a trivial head. By walking past it now, we avoid placing bookmarks
/// on revisions that will become trivial heads after cleanup.
struct EffectiveTarget {
    change_id: String,
    skipped_trivial_ids: Vec<String>,
}

/// Parse one [`TMPL_ID_EMPTY_PARENTS_DESC`] record: change id, emptiness,
/// parent count, description.
///
/// Empty output is an error rather than a stopping condition. The walk only
/// continues from a revision it has just established has exactly one parent,
/// so `parents(<that id>)` matching nothing means the repository moved
/// underneath the walk. The previous iteration's id is not an answer to a
/// question about this one.
fn parse_walk_record(stdout: &str, revset: &str) -> Result<(String, String, bool, usize, String)> {
    let record: WalkRecord = jj_json::json_line(stdout, &format!("effective-head walk: {revset}"))?;
    Ok((
        record.change_id,
        record.commit_id,
        record.empty,
        record.parents,
        record.description,
    ))
}

fn find_nontrivial_target(ctx: &RepoContext, starting_revset: &str) -> Result<EffectiveTarget> {
    let template = TMPL_ID_EMPTY_PARENTS_DESC;

    let mut current_revset = starting_revset.to_string();
    let mut last_change_id = String::new();
    let mut skipped_trivial_ids = Vec::new();

    for _ in 0..MAX_TRIVIAL_WALK {
        let stdout = jujutsu::run_jj_read(
            ctx,
            &[
                "log",
                "--no-graph",
                "--revision",
                &current_revset,
                "--template",
                template,
            ],
        )?;

        // Malformed output aborts: this walk chooses which revision the
        // operation acts on, so it must not guess. An unreadable parent count in
        // particular must not read as zero, which the loop treats as the root.
        let (change_id, commit_id, is_empty, parent_count, desc) =
            parse_walk_record(&stdout, &current_revset)?;

        last_change_id.clone_from(&change_id);

        // Non-empty revision → has content, return it.
        if !is_empty {
            return Ok(EffectiveTarget {
                change_id: last_change_id,
                skipped_trivial_ids,
            });
        }

        // Merge → don't walk through (ambiguous parents), return it.
        // Root (no parents) → nowhere to go, return it.
        if parent_count != 1 {
            return Ok(EffectiveTarget {
                change_id: last_change_id,
                skipped_trivial_ids,
            });
        }

        // Non-trivial description → meaningful even if empty, return it.
        // The check renders under the user's config, so it gets the exact
        // commit just read, never the computed `parents(…)` revset, which a
        // user `parents()` alias could redirect.
        if !is_trivial_description(ctx, &commit_id, &desc)? {
            return Ok(EffectiveTarget {
                change_id: last_change_id,
                skipped_trivial_ids,
            });
        }

        // Trivial content: walk to parent.
        current_revset = format!("parents({change_id})");
        skipped_trivial_ids.push(change_id);
    }

    // At the depth limit, the deepest revision examined becomes the effective
    // target rather than being discarded as trivial.
    if skipped_trivial_ids.last() == Some(&last_change_id) {
        skipped_trivial_ids.pop();
    }
    Ok(EffectiveTarget {
        change_id: last_change_id,
        skipped_trivial_ids,
    })
}

/// Ensure the workspace has a fresh trivial head.
///
/// If `@` is already a trivial head, this is a no-op that returns the existing
/// `@`'s change-id.  Otherwise creates a `(ji::step-forward)` revision
/// and returns the new `@`'s change-id.
pub fn step_head(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    desc: Option<&str>,
    author: Option<&str>,
) -> Result<String> {
    let ws_at = format!("{}@", ws_at_revset(ws.name()));

    if is_trivial_head(ctx, &ws_at)? {
        return resolve_change_id(ctx, &ws_at);
    }

    let msg = make_desc(Op::Step, desc);
    // Run without --ignore-working-copy: jj auto-snapshots pending edits
    // into current @ before creating the new child.
    jujutsu::run_jj_ws_live(ctx, ws, &["new", "--message", &msg])?;
    if let Some(a) = author {
        jujutsu::metaedit_author_in_workspace(ctx, ws, a)?;
    }
    resolve_change_id(ctx, &ws_at)
}

/// Create a new revision on `parent` in the given workspace.
///
/// Runs `jj new "<parent>" --message "<desc>"` and returns the
/// change-id of the newly created `@`.
///
/// `parent` defaults to `"@"`.
pub fn make_head(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    parent: Option<&MutationRev>,
    op: Op,
    desc: Option<&str>,
    author: Option<&str>,
) -> Result<String> {
    // `@` is not aliasable; a given parent is exact by type.
    let parent = parent.map_or("@", MutationRev::as_arg);
    let msg = make_desc(op, desc);
    // Run without --ignore-working-copy: jj auto-snapshots pending edits
    // into current @ before creating the new revision.
    jujutsu::run_jj_ws_live(ctx, ws, &["new", "--message", &msg, "--", parent])?;
    if let Some(a) = author {
        jujutsu::metaedit_author_in_workspace(ctx, ws, a).context(AfterChange)?;
    }

    resolve_change_id(ctx, &format!("{}@", ws_at_revset(ws.name()))).context(AfterChange)
}

/// A compound helper already created a revision before this failure.
#[derive(Debug)]
pub(crate) struct AfterChange;

impl std::fmt::Display for AfterChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("after creating the new revision")
    }
}

pub(crate) fn after_change(error: &anyhow::Error) -> bool {
    error.downcast_ref::<AfterChange>().is_some()
}

/// Move a workspace's `@` onto an existing commit (no new commit created).
///
/// Runs `jj edit <commit>` inside the given workspace. Unlike `make_head`,
/// this does not create a child; it reassigns `@` to an existing revision.
pub fn edit_workspace_head(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    commit: &MutationRev,
) -> Result<()> {
    // Run without --ignore-working-copy: jj auto-snapshots pending edits
    // into current @ before reassigning working copy.
    jujutsu::run_jj_ws_live(ctx, ws, &["edit", commit.as_arg()])?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Squash root
// ---------------------------------------------------------------------------

/// Resolve the root of the source workspace's unique chain (`lca..src_eff`).
///
/// One definition, shared by planning and execution: it is both the revision a
/// squash collapses the chain into and (because a squash preserves that
/// revision's change id) the surviving revision a close-squash leaves the
/// source's singular bookmark on.
///
/// A concrete method can be forced in any sync state, so an *empty* chain is
/// reachable: in `InSync` and `TargetOnly` the source effective head **is** the
/// LCA, `lca..src_eff` is empty, and `roots()` of it selects nothing.
/// [`resolve_change_id`] rejects multiple revisions but not zero (it returns
/// an empty string), so without this check a forced squash plans an empty
/// destination and squashes into nothing. A squash with nothing to squash is a
/// planning error, raised here before anything mutates.
pub fn resolve_squash_root(
    ctx: &RepoContext,
    lca: &str,
    src_effective_head: &str,
) -> Result<String> {
    anyhow::ensure!(
        !lca.is_empty() && !src_effective_head.is_empty(),
        "cannot squash: the sync state between the two workspaces is unknown"
    );
    let root = resolve_change_id(ctx, &format!("latest(roots({lca}..{src_effective_head}))"))
        .context("resolve squash root")?;
    anyhow::ensure!(
        !root.is_empty(),
        "cannot squash: the source workspace has no revisions of its own \
         (it is at the last common ancestor of the two workspaces)"
    );
    Ok(root)
}

// ---------------------------------------------------------------------------
// Singular bookmark helpers
// ---------------------------------------------------------------------------

/// Identify the singular bookmark associated with a workspace name.
///
/// Uses the config's `workspace-path` template to derive a bookmark name,
/// then resolves it to the actual bookmark (handling `/` → `-` sanitization).
/// Returns `(actual_bookmark_name, current_change_id)` if found.
/// Fallible by design: a jj failure, a conflicted bookmark or an ambiguous
/// sanitized alias must be distinguishable from "this workspace has no singular
/// bookmark". Returning `Option` conflated them, so a transient jj error read as
/// absence and the bookmark was silently left where it was.
pub fn identify_singular_bookmark(
    ctx: &RepoContext,
    workspace_path_template: &str,
    repo_name: &str,
    ws_name: &str,
) -> Result<Option<jujutsu::ResolvedBookmark>> {
    let Some(derived) =
        hooks::derive_bookmark_from_ws_name(workspace_path_template, repo_name, ws_name)
    else {
        return Ok(None);
    };
    jujutsu::resolve_singular_bookmark(ctx, &derived)
}

// ---------------------------------------------------------------------------
// .ji directory
// ---------------------------------------------------------------------------

/// Which directory a `.ji` operation targets, and therefore which guard
/// re-proves it.
///
/// A target rather than a proven `&Path`, because every filesystem operation
/// is guarded, not just the call: a function handed an already-proven path
/// could only check once, at entry, and a directory replaced between two of
/// its steps would pass.
pub enum JiDir<'a> {
    /// The anchored repository's default workspace.
    Repo(&'a RepoContext),
    /// An assessed workspace of the anchored repository.
    Workspace(&'a RepoContext, &'a AssessedWorkspace),
    /// The workspace this operation was anchored *from*, where `JI_LOG=1`
    /// writes, and which no jj call would otherwise touch.
    CurrentWorkspace(&'a RepoContext),
}

impl<'a> JiDir<'a> {
    /// Re-prove and hand back the directory. Called before every filesystem
    /// operation below.
    fn prove(&self) -> Result<&'a Path> {
        match *self {
            Self::Repo(ctx) => {
                ctx.ensure_current()?;
                Ok(ctx.root())
            }
            Self::Workspace(ctx, ws) => {
                ctx.ensure_workspace(ws)?;
                Ok(ws.root())
            }
            Self::CurrentWorkspace(ctx) => ctx.ensure_current_workspace(),
        }
    }
}

/// Ensure the `.ji` per-workspace directory exists with a `.gitignore`, and
/// return the `.ji` path.
///
/// The `.ji` dir holds ji's per-workspace state (logs, diffs, etc.) and is
/// excluded from VCS via an inner `.gitignore`.
///
/// There is no bare-path form, not even a private one: a pathname alone does
/// not identify a repository, and any unguarded writer would bypass this choke
/// point.
///
/// The directory is re-proved before the `create_dir_all`, before the
/// `.gitignore` exclusive create (`create_new`, which is the probe and the
/// creation in one call), and before the write through the new handle: a
/// descriptor proves the object, not that it is still inside this
/// repository. The `stat`-level checks are cheap next to the syscalls they
/// bracket.
pub fn ensure_ji_dir(target: JiDir<'_>) -> Result<PathBuf> {
    const IDENTITY_CONTEXT: &str = "the directory is no longer this repository's";
    let ji_dir = target.prove().context(IDENTITY_CONTEXT)?.join(".ji");
    std::fs::create_dir_all(&ji_dir).context("failed to create .ji directory")?;

    let gitignore = ji_dir.join(".gitignore");
    target.prove().context(IDENTITY_CONTEXT)?;
    // `create_new` makes the existence check and the creation one operation.
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&gitignore)
    {
        Ok(mut file) => {
            use std::io::Write as _;
            target.prove().context(IDENTITY_CONTEXT)?;
            file.write_all(b"/*\n")
                .context("failed to write .ji/.gitignore")?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).context("failed to create .ji/.gitignore"),
    }
    Ok(ji_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utility_readers_accept_json_objects_and_reject_unknown_fields() {
        let id = "k".repeat(32);
        let record = serde_json::json!({"change_id": id});
        assert_eq!(
            parse_change_ids(&record.to_string(), "test").unwrap(),
            std::slice::from_ref(&id)
        );
        let mut extra = record.clone();
        extra["change_id"] = "l".repeat(32).into();
        extra["unexpected"] = true.into();
        let error = parse_change_ids(&format!("{record}\n{extra}"), "test").unwrap_err();
        assert!(format!("{error:#}").contains("unknown field"), "{error:#}");

        let head = serde_json::json!({"change_id": id, "empty": true, "merge": false, "description": "a\n\u{1e}\u{1f}description"});
        assert_eq!(
            parse_head_record(&head.to_string(), "test")
                .unwrap()
                .description,
            head["description"]
        );
        let bookmarks =
            serde_json::json!({"change_id": id, "has_bookmarks": false, "description": ""});
        assert!(
            parse_bookmarks_desc(&bookmarks.to_string(), "test")
                .unwrap()
                .is_some()
        );
        let empty = serde_json::json!({"change_id": id, "empty": false});
        assert_eq!(
            parse_chain_emptiness(&empty.to_string(), &[&id]).unwrap(),
            std::slice::from_ref(&id)
        );
        let walk = serde_json::json!({"change_id": id, "commit_id": "0".repeat(40), "empty": true, "parents": 1, "description": ""});
        assert_eq!(parse_walk_record(&walk.to_string(), "@").unwrap().3, 1);
    }

    #[test]
    fn is_head_rejects_multiple_revision_records() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["describe", "--message", "retained first head"]);
        env.jj(&root, &["new", "root()"]);
        let root = std::fs::canonicalize(root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let error = is_head(&ctx, "heads(all())").unwrap_err();
        assert!(format!("{error:#}").contains("at most one"), "{error:#}");
    }

    #[test]
    fn default_description_triviality_overrides_word_wrap_at_narrow_width() {
        let env = ji_test_support::TestEnv::new();
        let default_description =
            "a long default description with spaces that must stay on one line";
        env.add_config(&format!(
            "ui.log-word-wrap = true\n[templates]\nnew_description = '\"{default_description}\"'\n"
        ));
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["describe", "--message", default_description]);
        let root = std::fs::canonicalize(root).unwrap();
        let mut vars = env.env_map().clone();
        vars.insert("COLUMNS".into(), "20".into());
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(vars, env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let id = resolve_change_id(&ctx, "@").unwrap();
        assert_eq!(check_trivial_head(&ctx, "@").unwrap(), Some(id));

        env.jj(
            &root,
            &[
                "describe",
                "--message",
                "a different long description with spaces that records meaningful work",
            ],
        );
        assert_eq!(check_trivial_head(&ctx, "@").unwrap(), None);
    }

    #[test]
    fn default_description_render_rejects_multiple_records_and_template_errors() {
        let env = ji_test_support::TestEnv::new();
        env.add_config("[templates]\nnew_description = '\"a placeholder\"'\n");
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["new"]);
        let root = std::fs::canonicalize(root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let error = matches_default_new_description(&ctx, "@ | @-", "a placeholder").unwrap_err();
        assert!(format!("{error:#}").contains("exactly one"), "{error:#}");
        env.add_config("[templates]\nnew_description = 'no_such_keyword'\n");
        let error = matches_default_new_description(&ctx, "@", "a placeholder").unwrap_err();
        assert!(
            format!("{error:#}").contains("templates.new_description"),
            "{error:#}"
        );
    }

    fn cid(seed: char) -> String {
        seed.to_string().repeat(32)
    }

    #[test]
    fn a_failed_configuration_query_does_not_decide_triviality() {
        // A failed config read or render must be an error, not an answer in
        // either direction.
        //
        // The failure is induced with `set_phase_hook`, which fires before the
        // identity proof inside the config query's own command builder.
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["describe", "--message", "a described revision"]);
        let root = std::fs::canonicalize(&root).unwrap();
        let ctx = crate::workspace_link::RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();

        // The control: a multi-word description that is not jj's default is
        // non-trivial, and reaching that answer takes the config query.
        assert!(
            !is_trivial_description(&ctx, "@", "a described revision").unwrap(),
            "the control: a real description is not trivial"
        );

        // Break each query separately, so the render is covered on its own.
        for (label, break_at) in [("the config read", 0), ("the render", 1)] {
            let env = ji_test_support::TestEnv::new();
            // A non-empty `templates.new_description`, or the render is never
            // reached: jj's built-in default for that key is the empty string,
            // so `matches_default_new_description` returns before its second
            // query.
            env.add_config("[templates]\nnew_description = '\"placeholder\"'\n");
            let root = env.path().join("repo");
            std::fs::create_dir_all(&root).unwrap();
            env.jj(&root, &["git", "init", "--no-colocate"]);
            env.jj(&root, &["describe", "--message", "a described revision"]);
            let root = std::fs::canonicalize(&root).unwrap();
            let mut ctx = crate::workspace_link::RepoContext::anchor_between_with_env(
                &root,
                &root,
                jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
            )
            .unwrap();
            let moved = root.join(".jj");
            ctx.set_phase_hook(move |n| {
                if n == break_at {
                    std::fs::rename(moved.join("repo"), moved.join("repo-moved")).unwrap();
                }
            });
            assert!(
                is_trivial_description(&ctx, "@", "a described revision").is_err(),
                "{label} failing must not answer the question either way"
            );
        }
    }

    #[test]
    fn a_survivor_outside_the_requested_set_is_refused() {
        // Asserted on the production helper, so deleting either rule fails.
        let (a, b, c) = (cid('k'), cid('l'), cid('m'));
        let requested = [a.as_str(), b.as_str()];

        // Every id here goes to `jj abandon`; one nobody asked about must not.
        assert!(
            keep_requested_survivors(&requested, &[a.clone(), c]).is_err(),
            "an id outside the requested set is corruption, not an extra candidate"
        );

        // jj's order is not the caller's: `abandon_trivial_heads` abandons
        // sequentially from tip toward base. The fixture returns them reversed.
        let kept = keep_requested_survivors(&requested, &[b.clone(), a.clone()]).unwrap();
        assert_eq!(
            kept,
            vec![a.as_str(), b.as_str()],
            "the requested order is preserved, not the order jj answered in"
        );

        // And an id that is simply absent drops out.
        let kept = keep_requested_survivors(&requested, std::slice::from_ref(&b)).unwrap();
        assert_eq!(kept, vec![b.as_str()]);
    }

    #[test]
    fn the_two_emptiness_readers_agree_on_an_unparseable_value() {
        for value in [
            serde_json::json!(null),
            serde_json::json!("true"),
            serde_json::json!(1),
        ] {
            let one = serde_json::json!({"empty": value});
            let chain = serde_json::json!({"change_id": cid('k'), "empty": value});
            let error =
                jj_json::json_line::<EmptinessRecord>(&one.to_string(), "empty").unwrap_err();
            assert!(
                format!("{error:#}").contains("expected a boolean"),
                "{error:#}"
            );
            let error = parse_chain_emptiness(&chain.to_string(), &[&cid('k')]).unwrap_err();
            assert!(
                format!("{error:#}").contains("expected a boolean"),
                "{error:#}"
            );
        }
    }

    #[test]
    fn the_emptiness_site_itself_refuses_an_answer_it_cannot_read() {
        // Tested at `check_emptiness` itself, not only at the shared decoder,
        // so the site cannot grow its own comparison.
        //
        // A revset matching two revisions makes this reachable against a real
        // jj: the output holds two records where exactly one is expected, and
        // that must not be read as either empty or at risk.
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["describe", "--message", "base"]);
        env.jj(&root, &["new", "--message", "second"]);
        let root = std::fs::canonicalize(&root).unwrap();
        let ctx = crate::workspace_link::RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();

        // The control: one revision answers cleanly.
        assert!(
            check_emptiness(&ctx, "@", None, &cid('k')).is_ok(),
            "a single revision must still answer"
        );

        let err = check_emptiness(&ctx, "@ | @-", None, &cid('k'))
            .expect_err("two revisions produce two booleans and no answer");
        assert!(format!("{err:#}").contains("exactly one"), "{err:#}");
    }

    #[test]
    fn change_id_rows_are_validated_before_anything_can_be_abandoned() {
        let record = serde_json::json!({"change_id": cid('k')});
        let other = serde_json::json!({"change_id": cid('l')});
        assert_eq!(
            parse_change_ids(&format!("{record}\n{other}"), "test").unwrap(),
            [cid('k'), cid('l')]
        );
        assert_eq!(parse_change_ids("", "test").unwrap(), Vec::<String>::new());
        for (raw, guard) in [
            (
                serde_json::json!({"change_id": "kkkk"}).to_string(),
                "change id",
            ),
            (
                serde_json::json!({"change_id": "a".repeat(32)}).to_string(),
                "change id",
            ),
            (cid('k'), "invalid JSON"),
            (format!("{record}\n{record}"), "more than once"),
            (format!("{record}\n\n{other}"), "empty record"),
            (
                serde_json::json!({"change_id": cid('k'), "extra": true}).to_string(),
                "unknown field",
            ),
        ] {
            let error = parse_change_ids(&raw, "test").unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
    }

    #[test]
    fn malformed_safety_output_is_an_error_rather_than_safe() {
        let good =
            serde_json::json!({"change_id": cid('k'), "has_bookmarks": false, "description": ""});
        assert!(parse_bookmarks_desc("", "test").unwrap().is_none());
        assert!(
            parse_bookmarks_desc(&good.to_string(), "test")
                .unwrap()
                .is_some()
        );
        let error = parse_bookmarks_desc(&format!("{good}\n{good}"), "test").unwrap_err();
        assert!(error.to_string().contains("at most one"), "{error:#}");
        for (field, value, guard) in [
            ("change_id", serde_json::json!("invalid"), "change id"),
            (
                "has_bookmarks",
                serde_json::json!([null]),
                "expected a boolean",
            ),
            (
                "has_bookmarks",
                serde_json::json!("true"),
                "expected a boolean",
            ),
            ("description", serde_json::json!(null), "expected a string"),
            ("extra", serde_json::json!(true), "unknown field"),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            let error = parse_bookmarks_desc(&bad.to_string(), "test").unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
        let mut missing = good;
        missing.as_object_mut().unwrap().remove("description");
        let error = parse_bookmarks_desc(&missing.to_string(), "test").unwrap_err();
        assert!(format!("{error:#}").contains("missing field"), "{error:#}");
    }

    #[test]
    fn a_bookmark_is_jjs_own_answer_rather_than_one_inferred_here() {
        for has_bookmarks in [false, true] {
            let record = serde_json::json!({"change_id": cid('k'), "has_bookmarks": has_bookmarks, "description": ""});
            assert_eq!(
                parse_bookmarks_desc(&record.to_string(), "test")
                    .unwrap()
                    .unwrap()
                    .has_bookmark,
                has_bookmarks
            );
        }
    }

    #[test]
    fn chain_emptiness_drops_nothing_and_invents_nothing() {
        let rec = |id: &str, empty: bool| {
            serde_json::json!({"change_id": id, "empty": empty}).to_string()
        };
        let (a, b) = (cid('k'), cid('l'));
        let asked = [a.as_str(), b.as_str()];
        let good = rec(&a, true);
        assert_eq!(
            parse_chain_emptiness(&format!("{good}\n{}", rec(&b, false)), &asked).unwrap(),
            std::slice::from_ref(&b)
        );
        for (raw, guard) in [
            (
                serde_json::json!({"change_id": b}).to_string(),
                "missing field",
            ),
            (
                serde_json::json!({"change_id": b, "empty": true, "extra": ""}).to_string(),
                "unknown field",
            ),
            (
                serde_json::json!({"change_id": b, "empty": "true"}).to_string(),
                "expected a boolean",
            ),
            (rec(&cid('m'), false), "not among"),
            (rec(&a, false), "more than once"),
            (rec("invalid", false), "change id"),
        ] {
            let error = parse_chain_emptiness(&format!("{good}\n{raw}"), &asked).unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
        assert_eq!(parse_chain_emptiness(&rec(&a, false), &asked).unwrap(), [a]);
    }

    #[test]
    fn malformed_head_data_produces_no_executable_fallback() {
        let good = serde_json::json!({"change_id": cid('k'), "empty": true, "merge": false, "description": "d"});
        assert!(parse_head_record(&good.to_string(), "test").is_ok());
        let error = parse_head_record(&format!("{good}\n{good}"), "test").unwrap_err();
        assert!(error.to_string().contains("exactly one"), "{error:#}");
        for (field, value, guard) in [
            ("empty", serde_json::json!("true"), "expected a boolean"),
            ("merge", serde_json::json!(1), "expected a boolean"),
            ("change_id", serde_json::json!("invalid"), "change id"),
            ("extra", serde_json::json!(true), "unknown field"),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            let error = parse_head_record(&bad.to_string(), "test").unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
        let mut missing = good;
        missing.as_object_mut().unwrap().remove("description");
        let error = parse_head_record(&missing.to_string(), "test").unwrap_err();
        assert!(format!("{error:#}").contains("missing field"), "{error:#}");
    }

    #[test]
    fn a_walk_record_needs_a_real_parent_count() {
        let mut good = serde_json::json!({"change_id": cid('k'), "commit_id": "a".repeat(40), "empty": true, "parents": 1, "description": "d"});
        assert_eq!(
            parse_walk_record(&good.to_string(), "@").unwrap(),
            (cid('k'), "a".repeat(40), true, 1, "d".to_owned())
        );
        for bad in [
            serde_json::json!("many"),
            serde_json::json!("1"),
            serde_json::json!(-1),
        ] {
            good["parents"] = bad;
            let error = parse_walk_record(&good.to_string(), "@").unwrap_err();
            assert!(format!("{error:#}").contains("expected usize"), "{error:#}");
        }
        let error = parse_walk_record("", "@").unwrap_err();
        assert!(error.to_string().contains("exactly one"), "{error:#}");
    }

    #[test]
    fn utility_json_templates_match_record_fields() {
        for (template, expected) in [
            (
                TMPL_CHANGE_ID,
                r#"json({"change_id" => change_id}) ++ "\n""#,
            ),
            (
                TMPL_ID_EMPTY_MERGE_DESC,
                r#"json({"change_id" => change_id, "empty" => empty, "merge" => parents.len() > 1, "description" => description}) ++ "\n""#,
            ),
            (
                TMPL_ID_BOOKMARKS_DESC,
                r#"json({"change_id" => change_id, "has_bookmarks" => bookmarks.len() > 0, "description" => description}) ++ "\n""#,
            ),
            (
                TMPL_ID_EMPTY,
                r#"json({"change_id" => change_id, "empty" => empty}) ++ "\n""#,
            ),
            (TMPL_EMPTY, r#"json({"empty" => empty}) ++ "\n""#),
            (
                TMPL_ID_EMPTY_PARENTS_DESC,
                r#"json({"change_id" => change_id, "commit_id" => commit_id, "empty" => empty, "parents" => parents.len(), "description" => description}) ++ "\n""#,
            ),
        ] {
            assert_eq!(template, expected);
        }
        assert_eq!(
            new_description_template("description"),
            r#"json({"rendered" => stringify(description)}) ++ "\n""#
        );
    }

    /// The trivial-ancestor walk checks each description against the exact
    /// revision it read, so a user `parents()` alias cannot redirect the
    /// `templates.new_description` comparison to another revision.
    #[test]
    fn the_walk_checks_descriptions_on_the_exact_revision() {
        let env = ji_test_support::TestEnv::new();
        env.add_config(
            "[templates]\nnew_description = 'description'\n\
             [revset-aliases]\n\"parents(x)\" = \"root()\"\n",
        );
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::write(root.join("file"), "work\n").unwrap();
        env.jj(&root, &["commit", "--message", "real work"]);
        env.jj(&root, &["commit", "--message", "placeholder for later"]);
        env.jj(&root, &["describe", "--message", "another placeholder"]);
        let root = std::fs::canonicalize(root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let work = resolve_change_id(&ctx, "@--").unwrap();
        let target = find_nontrivial_target(&ctx, "@").unwrap();
        assert_eq!(
            target.change_id, work,
            "skipped {:?}",
            target.skipped_trivial_ids
        );
    }

    #[test]
    fn utility_json_readers_use_the_real_recorded_and_live_runners() {
        let env = ji_test_support::TestEnv::new();
        env.add_config("[templates]\nnew_description = 'description'\n");
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::write(root.join("file"), "work\n").unwrap();
        let hostile = "real work\n{\"change_id\":\"kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk\",\"empty\":true}\x1e\x1f";
        env.jj(&root, &["describe", "--message", hostile]);
        let root = std::fs::canonicalize(root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let ws = jujutsu::assess_default_workspace(&ctx).unwrap();
        let id = resolve_change_id(&ctx, "@").unwrap();
        assert!(is_head(&ctx, "@").unwrap());
        assert_eq!(resolve_change_id(&ctx, "none()").unwrap(), "");
        assert_eq!(check_trivial_head(&ctx, "@").unwrap(), None);
        assert_eq!(
            resolve_workspace_head_info(&ctx, "default")
                .unwrap()
                .actual_head,
            id
        );
        assert!(matches_default_new_description(&ctx, "@", hostile).unwrap());
        assert_eq!(find_nontrivial_target(&ctx, "@").unwrap().change_id, id);
        assert_eq!(filter_existing_revisions(&ctx, &[&id]).unwrap(), [&id]);
        assert!(matches!(
            check_revision_safety(&ctx, "@", None).unwrap(),
            RevisionSafety::Safe
        ));
        assert!(matches!(
            check_working_copy_safety(&ctx, "@", &ws).unwrap(),
            RevisionSafety::Safe
        ));
        assert_eq!(
            check_chain_safety(&ctx, &[&id], None).unwrap(),
            Vec::<String>::new()
        );
        env.jj(&root, &["describe", "--message", ""]);
        for workspace in [None, Some(&ws)] {
            assert_eq!(
                check_chain_safety(&ctx, &[&id], workspace).unwrap(),
                std::slice::from_ref(&id)
            );
            assert!(matches!(
                check_emptiness(&ctx, "@", workspace, &id).unwrap(),
                RevisionSafety::AtRisk { .. }
            ));
            assert!(matches!(
                check_revision_safety(&ctx, "@", workspace).unwrap(),
                RevisionSafety::AtRisk { .. }
            ));
        }
        assert!(matches!(
            check_working_copy_safety(&ctx, "@", &ws).unwrap(),
            RevisionSafety::AtRisk { .. }
        ));
        let feature = env.path().join("feature");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--name",
                "feature",
                "--revision",
                "@",
                feature.to_str().unwrap(),
            ],
        );
        env.jj(&feature, &["describe", "--message", hostile]);
        let feature_id = resolve_change_id(&ctx, "feature@").unwrap();
        assert_eq!(
            workspace_unique_change_ids(&ctx, "feature").unwrap(),
            [feature_id]
        );
    }

    #[test]
    fn a_ji_dir_write_refuses_a_repository_that_stopped_being_ours() {
        // A real context over a real tree, not `RepoContext::for_test`: a guard
        // test that passes because the path does not exist proves nothing.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        // Happy path first, so the refusal below cannot come from an unusable
        // fixture.
        let ji = ensure_ji_dir(JiDir::Repo(&ctx)).unwrap();
        assert!(ji.is_dir());
        assert!(ji.join(".gitignore").is_file());
        std::fs::remove_dir_all(&ji).unwrap();

        // Replace the root with a directory that is not a workspace at all.
        std::fs::remove_dir_all(repo_root.join(".jj")).unwrap();
        let err = ensure_ji_dir(JiDir::Repo(&ctx)).unwrap_err();
        assert!(
            crate::workspace_link::is_identity_refusal(&err),
            "expected an identity refusal, got: {err:#}"
        );
        assert!(
            !ji.exists(),
            "nothing may be created in a directory that stopped being ours"
        );
    }

    /// A repository whose default `@` is empty and undescribed, with a
    /// context and the assessed default workspace.
    fn safety_fixture() -> (
        ji_test_support::TestEnv,
        std::path::PathBuf,
        RepoContext,
        AssessedWorkspace,
    ) {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        let root = std::fs::canonicalize(root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let ws = jujutsu::assess_default_workspace(&ctx).unwrap();
        (env, root, ctx, ws)
    }

    /// Pending edits make an undescribed `@` at risk even when a user alias
    /// claims every revision is empty: the snapshot captures them and the
    /// emptiness read ignores the alias.
    #[test]
    fn working_copy_safety_sees_pending_edits_under_hostile_aliases() {
        let (env, root, ctx, ws) = safety_fixture();
        env.add_config("[template-aliases]\nempty = \"true\"\n");
        std::fs::write(root.join("f"), "pending\n").unwrap();
        assert!(matches!(
            check_working_copy_safety(&ctx, "@", &ws).unwrap(),
            RevisionSafety::AtRisk { .. }
        ));
    }

    #[test]
    fn chain_safety_sees_pending_edits_under_hostile_aliases() {
        let (env, root, ctx, ws) = safety_fixture();
        let id = resolve_change_id(&ctx, "@").unwrap();
        env.add_config("[template-aliases]\nempty = \"true\"\n");
        std::fs::write(root.join("f"), "pending\n").unwrap();
        assert_eq!(
            check_chain_safety(&ctx, &[&id], Some(&ws)).unwrap(),
            std::slice::from_ref(&id)
        );
    }

    /// Splitting the live read into a snapshot and a read keeps the stale
    /// refusal recognizable.
    #[test]
    fn a_stale_workspace_still_refuses_typed_during_a_safety_check() {
        let (env, root, ctx, ws) = safety_fixture();
        let obs = env.path().join("obs");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "obs",
                obs.to_str().unwrap(),
            ],
        );
        std::fs::write(root.join("f"), "v1\n").unwrap();
        env.jj(&root, &["status"]);
        std::fs::write(obs.join("f"), "v2\n").unwrap();
        env.jj(&obs, &["status"]);
        env.jj(&obs, &["restore", "--from", "@", "--into", "default@", "f"]);
        let err =
            check_working_copy_safety(&ctx, "@", &ws).expect_err("a stale default must refuse");
        assert!(jujutsu::error_chain_is_stale(&err), "{err:#}");
    }
}
