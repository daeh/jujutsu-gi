use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::mutation_rev::{self, MutationRev};
use crate::state_dir::StateDir;
use crate::workspace_link::{AssessedWorkspace, RepoContext, is_identity_refusal};
use crate::{hooks, jj_json, jujutsu};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeadRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    #[serde(deserialize_with = "jj_json::commit_id")]
    commit_id: String,
    #[serde(rename = "empty")]
    is_empty: bool,
    #[serde(rename = "merge")]
    is_merge: bool,
    description: String,
}

const TMPL_ID_EMPTY_MERGE_DESC: &str = r#"json({"change_id" => change_id, "commit_id" => commit_id, "empty" => empty, "merge" => parents.len() > 1, "description" => description}) ++ "\n""#;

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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeldRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    held: bool,
}

/// `held`: a workspace's working-copy commit is this revision or descends from it.
const TMPL_ID_HELD: &str = r#"json({"change_id" => change_id, "held" => self.contained_in("::working_copies()")}) ++ "\n""#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscardRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    #[serde(deserialize_with = "jj_json::change_ids")]
    parents: Vec<String>,
    divergent: bool,
    discarded: bool,
}

/// `discarded`: jj abandons this revision when the one workspace on it is
/// forgotten. That is jj's own rule (jj 0.48.0, `lib/src/repo.rs:1371-1378`):
/// empty, no description, a visible head, and no other workspace, local
/// bookmark, or local tag on it.
/// (`working_copies` is empty when the repository has one workspace.)
const TMPL_ID_PARENTS_DISCARDED: &str = r#"json({"change_id" => change_id, "parents" => parents.map(|c| c.change_id()), "divergent" => self.divergent(), "discarded" => empty && description.len() == 0 && working_copies.len() < 2 && self.contained_in("visible_heads() ~ bookmarks() ~ tags()")}) ++ "\n""#;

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

/// Parse [`TMPL_CHANGE_ID`] output into validated change ids, in jj's order.
///
/// The result feeds an abandonment decision, so anything that is not a
/// change id must fail here: a stray stdout warning, a truncated id or a
/// repeated row would otherwise become a "revision" and reach `jj abandon`.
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
/// `change_id()` matches nothing for a missing id and all commits for a
/// divergent one. Take one row per change for this existence check only.
pub fn filter_existing_revisions<'a>(
    ctx: &RepoContext,
    change_ids: &[&'a str],
) -> Result<Vec<&'a str>> {
    if change_ids.is_empty() {
        return Ok(Vec::new());
    }
    let revset = change_ids
        .iter()
        .map(|id| format!("latest(change_id({id}))"))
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

/// Requested revisions that still exist, in the original order within each list.
/// `held` contains registered workspaces' working-copy commits and their
/// ancestors. The remaining revisions go in `free`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Survivors<'a> {
    pub free: Vec<&'a str>,
    pub held: Vec<&'a str>,
}

/// Use a single view of the repository to check which of `ids` still exist
/// and which are in use by a workspace.
///
/// Every workspace counts: `default`, one whose directory is missing, and one
/// that was registered after the caller last listed them.
pub fn survivors<'a>(ctx: &RepoContext, ids: &[&'a str]) -> Result<Survivors<'a>> {
    if ids.is_empty() {
        return Ok(Survivors::default());
    }
    let revset = ids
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
            TMPL_ID_HELD,
        ],
    )?;
    parse_survivors(&out, ids)
}

/// Parse [`TMPL_ID_HELD`] output. `free` goes to `jj abandon`, so a repeated or
/// unrequested id is an error, as in [`filter_existing_revisions`].
fn parse_survivors<'a>(out: &str, requested: &[&'a str]) -> Result<Survivors<'a>> {
    let mut found = Vec::new();
    let mut held_ids = HashSet::new();
    for record in jj_json::json_lines::<HeldRecord>(out, "surviving revisions")? {
        anyhow::ensure!(
            !found.contains(&record.change_id),
            "surviving revisions reports {} more than once",
            record.change_id
        );
        if record.held {
            held_ids.insert(record.change_id.clone());
        }
        found.push(record.change_id);
    }
    let (held, free) = keep_requested_survivors(requested, &found)?
        .into_iter()
        .partition(|id| held_ids.contains(*id));
    Ok(Survivors { free, held })
}

/// Return the IDs that [`survivors`] found in use by a registered workspace.
/// Ignore revisions that no longer exist.
pub fn held_by_any_workspace(ctx: &RepoContext, ids: &[&str]) -> Result<HashSet<String>> {
    Ok(survivors(ctx, ids)?
        .held
        .into_iter()
        .map(str::to_string)
        .collect())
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
    Ok(trivial_head(ctx, revset)?.map(|head| head.change_id))
}

fn trivial_head(ctx: &RepoContext, revset: &str) -> Result<Option<HeadRecord>> {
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
        Ok(Some(head))
    } else {
        Ok(None)
    }
}

/// The callers handle absence; a malformed or extra record fails closed.
fn parse_head_record(stdout: &str, what: &str) -> Result<HeadRecord> {
    jj_json::json_line(stdout, what)
}

/// What a close expects of its source's `@`, to tell whether the source moved
/// or gained work before it was forgotten.
///
/// jj keeps the view of every operation, so this also answers for a workspace
/// that is forgotten by now.
pub struct SourceChain<'a> {
    ctx: &'a RepoContext,
    ws_name: &'a str,
    planned: &'a WorkspaceHeadInfo,
    since: jujutsu::OpHeadId,
    /// [`Self::at`] `since`.
    records: Vec<WalkRecord>,
}

impl<'a> SourceChain<'a> {
    /// Read the chain at operation `since`. `None` if it is not `planned`.
    pub fn read(
        ctx: &'a RepoContext,
        ws_name: &'a str,
        planned: &'a WorkspaceHeadInfo,
        since: jujutsu::OpHeadId,
    ) -> Result<Option<Self>> {
        let mut chain = Self {
            ctx,
            ws_name,
            planned,
            since,
            records: Vec::new(),
        };
        chain.records = chain.at(&chain.since)?;
        if !chain.has_planned_ids(&chain.records) {
            return Ok(None);
        }
        for head in chain.trivial_part(&chain.records) {
            // By commit id: the change may be divergent.
            let trivial = head.empty
                && head.parents == 1
                && is_trivial_description(ctx, &head.commit_id, &head.description)?;
            if !trivial {
                return Ok(None);
            }
        }
        Ok(Some(chain))
    }

    /// Whether the effective head is `@` itself, empty and undescribed. jj may
    /// then abandon it along with the workspace; see [`describe_empty_merge`].
    pub fn may_lose_head(&self) -> bool {
        self.planned.trivial_ids.is_empty()
            && self
                .records
                .first()
                .is_some_and(|head| head.empty && head.description.is_empty())
    }

    /// The workspace's `@` at operation `op` and its ancestors down to where the
    /// effective head is planned to be, newest first. Empty if the workspace was
    /// not registered then.
    ///
    /// The range is a depth, not a change id: a divergent one names no single
    /// commit, and `present()` does not suppress that error
    /// (jj 0.48.0, `lib/src/revset.rs:3159-3176`). The limit matters only below
    /// a merge, which is a difference in itself.
    fn at(&self, op: &jujutsu::OpHeadId) -> Result<Vec<WalkRecord>> {
        let planned = (self.planned.trivial_ids.len() + 1).to_string();
        let out = jujutsu::run_jj_read(
            self.ctx,
            &[
                "log",
                "--at-operation",
                op.as_str(),
                "--no-graph",
                "--limit",
                &planned,
                "--revision",
                &format!(
                    "ancestors(present({}), {planned})",
                    ws_head_revset(self.ws_name)
                ),
                "--template",
                TMPL_ID_EMPTY_PARENTS_DESC,
            ],
        )?;
        jj_json::json_lines(&out, "workspace head at an operation")
    }

    fn has_planned_ids(&self, records: &[WalkRecord]) -> bool {
        records.iter().map(|head| &head.change_id).eq(self
            .planned
            .trivial_ids
            .iter()
            .chain([&self.planned.effective_head]))
    }

    /// The records above the effective head.
    fn trivial_part<'r>(&self, records: &'r [WalkRecord]) -> &'r [WalkRecord] {
        &records[..self.planned.trivial_ids.len().min(records.len())]
    }

    /// Whether the workspace had a different chain at any operation since the
    /// read that has it registered.
    ///
    /// Abandon needs the exact commit checked for safety. The other methods
    /// use the effective head by change id, so an edit to that head is safe.
    /// They still need the trivial commits above it to remain trivial.
    ///
    /// An operation that forked before the read (a long fetch, say) shows an
    /// older chain. It counts only if it differs from its own parent, which
    /// means that it moved the source itself.
    pub fn changed_since(&self, abandon: bool) -> Result<bool> {
        // Abandon would discard edits even to the effective head. Require
        // the exact commit checked for safety, including its ancestry.
        let same = |a: &[WalkRecord], b: &[WalkRecord]| {
            if abandon {
                a.first().map(|r| &r.commit_id) == b.first().map(|r| &r.commit_id)
            } else {
                same_content(a, b)
            }
        };
        for op in jujutsu::operations_since(self.ctx, &self.since)? {
            let records = self.at(&op.id)?;
            if records.is_empty()
                || (abandon && same(&records, &self.records))
                || (!abandon
                    && self.has_planned_ids(&records)
                    && same_content(
                        self.trivial_part(&records),
                        self.trivial_part(&self.records),
                    ))
            {
                continue;
            }
            if op.forked {
                let mut inherited = false;
                for parent in &op.parents {
                    inherited |= same(&self.at(parent)?, &records);
                }
                if inherited {
                    continue;
                }
            }
            return Ok(true);
        }
        Ok(false)
    }
}

/// Equal in everything but the commit ids, which change when an ancestor is
/// rewritten.
fn same_content(a: &[WalkRecord], b: &[WalkRecord]) -> bool {
    fn content(r: &WalkRecord) -> (&str, bool, usize, &str) {
        (&r.change_id, r.empty, r.parents, &r.description)
    }
    a.iter().map(content).eq(b.iter().map(content))
}

/// All head data needed by sync/close dialogs for a single workspace.
#[derive(PartialEq, Eq)]
pub struct WorkspaceHeadInfo {
    /// Change ID of the effective head (@ if non-trivial, @- if trivial).
    pub effective_head: String,
    /// Change ID of the actual @ (always the literal working-copy revision).
    pub actual_head: String,
    /// Pin content as well as the change before reassigning a working copy.
    pub actual_commit: String,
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
    let read = |revset: &str| {
        jujutsu::run_jj_read(
            ctx,
            &[
                "log",
                "--no-graph",
                "--revision",
                revset,
                "--template",
                TMPL_ID_EMPTY_MERGE_DESC,
            ],
        )
    };
    let stdout = read(&head_revset)?;
    if stdout.is_empty() {
        // An interior working copy is never treated as a trivial head.
        let actual = parse_head_record(&read(&ws_at)?, "workspace working copy")?;
        return Ok(WorkspaceHeadInfo {
            effective_head: actual.change_id.clone(),
            actual_head: actual.change_id,
            actual_commit: actual.commit_id,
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
            actual_commit: head.commit_id,
            trivial_id: Some(change_id),
            trivial_ids,
        })
    } else {
        // @ is a head but not trivial. Effective head = actual head.
        // No extra call needed; we already have change_id from the template output.
        Ok(WorkspaceHeadInfo {
            effective_head: change_id.clone(),
            actual_head: change_id,
            actual_commit: head.commit_id,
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
/// it. A bookmark or a divergent change stops cleanup. Bookmark policy is
/// the caller's responsibility, and a change id cannot tell us which of
/// several commits to abandon.
///
/// Stop without error at a workspace's working-copy commit or any of its
/// ancestors. Abandoning it could move the workspace and drop the revision's
/// description. The mutation checks again that the commit is the same,
/// is still empty, and is unused by any workspace.
pub fn abandon_trivial_heads(ctx: &RepoContext, change_ids: &[&str]) -> Result<()> {
    let existing = filter_existing_revisions(ctx, change_ids)?;
    for id in existing {
        if jujutsu::cleanup_is_pinned(ctx, id)? {
            break;
        }
        let head = trivial_head(ctx, id)?;
        // Check workspace use before reporting a missing head. A workspace
        // may have added a descendant, making this an interior revision.
        if !held_by_any_workspace(ctx, &[id])?.is_empty() {
            break;
        }
        let head = head.with_context(|| format!("revision is no longer a trivial head: {id}"))?;
        jujutsu::abandon_revisions(ctx, &[MutationRev::change(id)?], Some(&head.commit_id))?;
        // A guarded abandon of nothing succeeds. Do not walk past a
        // revision jj kept and try to remove its parent.
        if !filter_existing_revisions(ctx, &[id])?.is_empty() {
            break;
        }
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

        // A divergent change has several commits. Follow the one just read.
        current_revset = format!("parents({commit_id})");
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
    jujutsu::run_jj_ws_live_once(ctx, ws, &["new", "--message", &msg])?;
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
    heads: &[(&str, &str)],
    op: Op,
    desc: Option<&str>,
    author: Option<&str>,
) -> Result<String> {
    let current = MutationRev::workspace_head(ws.name());
    let msg = make_desc(op, desc);
    jujutsu::guarded_new(
        ctx,
        ws,
        heads,
        std::slice::from_ref(parent.unwrap_or(&current)),
        &msg,
        author,
    )?;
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

/// Give the workspace's `@` a description if jj would abandon it when the
/// workspace is forgotten and it is `head`, the effective head. Returns whether
/// it did.
///
/// That can only be an empty merge: ji walks past every other empty,
/// undescribed commit. The merge records which lines the user joined, so it is
/// kept, under the same marker as a merge ji makes. Its change id stays.
///
/// Call it only if [`SourceChain::may_lose_head`]. A merge that becomes empty
/// and undescribed after that read is not described, and jj abandons it.
pub fn describe_empty_merge(ctx: &RepoContext, ws: &AssessedWorkspace, head: &str) -> Result<bool> {
    let out = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &ws_head_revset(ws.name()),
            "--template",
            TMPL_ID_PARENTS_DISCARDED,
        ],
    )?;
    let record: DiscardRecord = jj_json::json_line(&out, "forgotten workspace head")?;
    if !record.discarded || record.change_id != head {
        return Ok(false);
    }
    let joined: Vec<&str> = record
        .parents
        .iter()
        .map(|id| &id[..id.len().min(4)])
        .collect();
    let msg = make_desc(Op::Merge, Some(&joined.join(" + ")));
    // The change id cannot reach another commit if `@` moves meanwhile, but a
    // divergent one does not resolve at all.
    let head = if record.divergent {
        MutationRev::workspace_head(ws.name())
    } else {
        MutationRev::change(head)?
    };
    jujutsu::run_jj_ws_live_once(
        ctx,
        ws,
        &["describe", "--message", &msg, "--", head.as_arg()],
    )
    .context("describing the empty merge the workspace is on, so that jj keeps it")?;
    Ok(true)
}

/// Move a workspace's `@` onto an existing commit (no new commit created).
///
/// Runs `jj edit <commit>` inside the given workspace. Unlike `make_head`,
/// this does not create a child; it reassigns `@` to an existing revision.
pub fn edit_workspace_head(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    commit: &MutationRev,
    expected: (&str, &str),
    verify: impl Fn() -> Result<()>,
) -> Result<()> {
    let heads = [expected];
    let operand = commit.guarded(&heads)?;
    verify()?;
    jujutsu::run_jj_ws_live(ctx, ws, &["edit", &operand], verify)
        .map_err(|e| jujutsu::guard_failure(ctx, &heads, e))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Squash range
// ---------------------------------------------------------------------------

/// Squash combines the commits in `lca..src_eff`, excluding every other
/// workspace's working-copy commit and its ancestors.
///
/// Planning, preview, and execution use the same range. Two ranges are equal
/// when their fork point, ordered revisions, and destination match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SquashRange {
    /// The last common ancestor of source and target it was resolved against.
    pub lca: String,
    /// Newest first, as `jj log` lists them. Never empty.
    pub revisions: Vec<MutationRev>,
    /// The member the others are folded into. It keeps its change id, so it is
    /// also where a close leaves the source's singular bookmark.
    pub destination: MutationRev,
}

/// Named heads include a second workspace on the source commit. jj
/// resolves them in the mutation's own view and refuses a vanished name.
pub(crate) fn workspace_ancestors(
    ctx: &RepoContext,
    except: Option<&str>,
) -> Result<Option<String>> {
    let heads = jujutsu::list_workspace_entries(ctx)?
        .iter()
        .filter(|entry| Some(entry.name.as_str()) != except)
        .map(|entry| ws_head_revset(&entry.name))
        .collect::<Vec<_>>()
        .join(" | ");
    Ok((!heads.is_empty()).then(|| format!("::({heads})")))
}

/// What squashing `source` combines, or `None` if there is nothing: the sync
/// state is unknown, `src_eff` is the LCA (`InSync` and `TargetOnly`), or other
/// workspaces use every commit.
///
/// What the other workspaces use is closed under ancestry, so the range is
/// always the top of the chain. The destination is its latest root, unless a
/// commit outside the range was merged in above that root: folding the merge
/// into the root would cut that commit off, so the destination is then
/// `src_eff`, which descends from all of them.
pub fn find_squash_range(
    ctx: &RepoContext,
    source: &str,
    lca: &str,
    src_eff: &str,
) -> Result<Option<SquashRange>> {
    if lca.is_empty() || src_eff.is_empty() || lca == src_eff {
        return Ok(None);
    }
    let mut range = format!("{lca}..{src_eff}");
    if let Some(held) = workspace_ancestors(ctx, Some(source)).context("resolve squash range")? {
        range.push_str(" ~ ");
        range.push_str(&held);
    }
    let revisions = mutation_rev::resolve_changes(ctx, &range).context("resolve squash range")?;
    if revisions.is_empty() {
        return Ok(None);
    }

    let own = mutation_rev::union(&revisions);
    // `src_eff` descends from the root, so it is the one head when selected.
    let root = format!("latest(roots({own}))");
    let merged_in = format!("parents({own}) ~ ({own}) ~ ::{root}");
    let destination = resolve_change_id(
        ctx,
        &format!("heads({root} | ({src_eff} & ({merged_in})::))"),
    )
    .and_then(|id| MutationRev::change(&id))
    .context("resolve squash destination")?;
    Ok(Some(SquashRange {
        lca: lca.to_string(),
        revisions,
        destination,
    }))
}

/// [`find_squash_range`] for an operation that needs one.
///
/// A concrete method can be forced in any sync state, so an empty range is
/// reachable. A squash with nothing to squash is a planning error, raised here
/// before anything mutates.
pub fn resolve_squash_range(
    ctx: &RepoContext,
    source: &str,
    lca: &str,
    src_eff: &str,
) -> Result<SquashRange> {
    anyhow::ensure!(
        !lca.is_empty() && !src_eff.is_empty(),
        "cannot squash: the sync state between the two workspaces is unknown"
    );
    anyhow::ensure!(
        lca != src_eff,
        "cannot squash: the source workspace has no revisions of its own \
         (it is at the last common ancestor of the two workspaces)"
    );
    find_squash_range(ctx, source, lca, src_eff)?
        .context("cannot squash: every commit in the source range is shared with another workspace")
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
        hooks::derive_bookmark_from_ws_name(ctx, workspace_path_template, repo_name, ws_name)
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
/// in [`StateDir`] is guarded, not just the call: a function handed an
/// already-proven path could only check once, at entry, and a directory replaced
/// between two of its steps would pass.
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
    const NOT_OURS: &'static str = "the directory is no longer this repository's";

    /// The workspace's directory, unproven. For messages only.
    pub(crate) fn root(&self) -> &'a Path {
        match *self {
            Self::Repo(ctx) => ctx.root(),
            Self::Workspace(_, ws) => ws.root(),
            Self::CurrentWorkspace(ctx) => ctx.current_workspace_root(),
        }
    }

    /// Re-prove the workspace. Called before every filesystem operation in
    /// [`StateDir`].
    pub(crate) fn prove(&self) -> Result<()> {
        match *self {
            Self::Repo(ctx) => ctx.ensure_current(),
            Self::Workspace(ctx, ws) => ctx.ensure_workspace(ws),
            Self::CurrentWorkspace(ctx) => ctx.ensure_current_workspace().map(drop),
        }
        .context(Self::NOT_OURS)
    }

    /// Re-prove the workspace and open its directory.
    pub(crate) fn open_root(&self) -> Result<std::os::fd::OwnedFd> {
        let opened = match *self {
            Self::Repo(ctx) => ctx.open_root(),
            Self::Workspace(ctx, ws) => ctx.open_workspace_root(ws),
            Self::CurrentWorkspace(ctx) => ctx.open_current_workspace(),
        };
        opened.map_err(|e| {
            if is_identity_refusal(&e) {
                e.context(Self::NOT_OURS)
            } else {
                e
            }
        })
    }
}

/// Ensure the `.ji` per-workspace directory exists with a `.gitignore`, and
/// return the `.ji` path.
///
/// The path is for reading and for messages. ji's own files go through
/// [`StateDir`], which refuses a symlinked `.ji` and one that is itself a
/// checkout.
pub fn ensure_ji_dir(target: JiDir<'_>) -> Result<PathBuf> {
    Ok(StateDir::open(&target)?.path().to_path_buf())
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

        let head = serde_json::json!({"change_id": id, "commit_id": "0".repeat(40), "empty": true, "merge": false, "description": "a\n\u{1e}\u{1f}description"});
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
    fn same_content_ignores_rewritten_commit_ids_but_preserves_order_and_description() {
        let head = |change, commit: char, description: &str| WalkRecord {
            change_id: cid(change),
            commit_id: commit.to_string().repeat(40),
            empty: true,
            parents: 1,
            description: description.to_string(),
        };
        let original = [head('k', 'a', "wip"), head('l', 'b', "")];
        let mut rewritten = [head('k', 'c', "wip"), head('l', 'd', "")];
        assert!(same_content(&original, &rewritten));
        assert!(!same_content(&original, &rewritten[..1]));
        rewritten.reverse();
        assert!(!same_content(&original, &rewritten));
        rewritten.reverse();
        rewritten[0].description.push('\n');
        assert!(!same_content(&original, &rewritten));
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
    fn survivors_are_split_strictly() {
        let (k, l, m) = (cid('k'), cid('l'), cid('m'));
        let row =
            |id: &str, held: bool| serde_json::json!({"change_id": id, "held": held}).to_string();
        let requested = [k.as_str(), l.as_str(), m.as_str()];
        // jj's order is not the requested one, and `m` is gone.
        assert_eq!(
            parse_survivors(
                &format!("{}\n{}", row(&l, true), row(&k, false)),
                &requested
            )
            .unwrap(),
            Survivors {
                free: vec![&k],
                held: vec![&l],
            }
        );
        assert_eq!(
            parse_survivors("", &requested).unwrap(),
            Survivors::default()
        );
        for (raw, guard) in [
            (
                format!("{}\n{}", row(&k, false), row(&k, true)),
                "more than once",
            ),
            (row(&cid('n'), false), "not among"),
            (serde_json::json!({"change_id": k}).to_string(), "held"),
            (
                serde_json::json!({"change_id": k, "held": "false"}).to_string(),
                "boolean",
            ),
        ] {
            let error = parse_survivors(&raw, &requested).unwrap_err();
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
        let good = serde_json::json!({"change_id": cid('k'), "commit_id": "0".repeat(40), "empty": true, "merge": false, "description": "d"});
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
    fn discard_record_rejects_a_malformed_parent_change_id() {
        // Byte four is inside the second parent's multibyte character.
        let record = serde_json::json!({
            "change_id": cid('k'),
            "parents": [cid('l'), "mmménnn"],
            "divergent": false,
            "discarded": true,
        });
        let error =
            jj_json::json_line::<DiscardRecord>(&record.to_string(), "forgotten workspace head")
                .unwrap_err();
        assert!(
            format!("{error:#}").contains("invalid change id"),
            "{error:#}"
        );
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
                r#"json({"change_id" => change_id, "commit_id" => commit_id, "empty" => empty, "merge" => parents.len() > 1, "description" => description}) ++ "\n""#,
            ),
            (
                TMPL_ID_BOOKMARKS_DESC,
                r#"json({"change_id" => change_id, "has_bookmarks" => bookmarks.len() > 0, "description" => description}) ++ "\n""#,
            ),
            (
                TMPL_ID_EMPTY,
                r#"json({"change_id" => change_id, "empty" => empty}) ++ "\n""#,
            ),
            (
                TMPL_ID_HELD,
                r#"json({"change_id" => change_id, "held" => self.contained_in("::working_copies()")}) ++ "\n""#,
            ),
            (
                TMPL_ID_PARENTS_DISCARDED,
                r#"json({"change_id" => change_id, "parents" => parents.map(|c| c.change_id()), "divergent" => self.divergent(), "discarded" => empty && description.len() == 0 && working_copies.len() < 2 && self.contained_in("visible_heads() ~ bookmarks() ~ tags()")}) ++ "\n""#,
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
        let chains = jujutsu::workspace_chains(&ctx).unwrap();
        let (_, chain) = chains.iter().find(|(name, _)| name == "feature").unwrap();
        let ids: Vec<&str> = chain.iter().map(|r| r.change_id.as_str()).collect();
        assert_eq!(ids, [&feature_id]);
        assert_eq!(
            held_by_any_workspace(&ctx, &[&feature_id, &"k".repeat(32)]).unwrap(),
            HashSet::from([feature_id])
        );
        assert_eq!(held_by_any_workspace(&ctx, &[]).unwrap(), HashSet::new());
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
