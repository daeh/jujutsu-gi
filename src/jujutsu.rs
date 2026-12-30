use crate::hooks::HookVars;
use crate::jj_json;
use crate::mutation_rev::MutationRev;
use crate::workspace_link::{AssessedWorkspace, RepoContext};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fmt::Write as _;
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const MIN_JJ_VERSION: &str = "0.48.0";
const JJ_INSTALL_URL: &str = "https://docs.jj-vcs.dev/latest/install-and-setup/";

pub struct Workspace {
    pub name: String,
    pub change_id: String,
    pub description: String,
    /// Bookmarks at the head of this workspace's revision chain: (name, `change_id`).
    pub bookmarks_at_head: Vec<(String, String)>,
    /// Bookmarks behind the head (in the ancestry but not at the head): (name, `change_id`).
    pub bookmarks_behind: Vec<(String, String)>,
    pub is_current: bool,
    /// Empty when jj did not supply a root; `root_diagnostic` then carries
    /// whatever reason is available, which may be jj's or ji's. See
    /// [`Self::root_state`].
    pub path: PathBuf,
    /// Why the root is unavailable: a rendering-failure diagnostic, or
    /// [`NO_RECORDED_ROOT`] when no path is recorded. See
    /// [`parse_workspace_entries`]. Carried through from [`WorkspaceEntry`], which
    /// `list_workspaces` reconstructs field by field.
    pub root_diagnostic: Option<String>,
    /// Revisions unique to this workspace (not shared with default). Empty for default workspace.
    pub revisions: Vec<RevisionInfo>,
    /// Epoch seconds of the most recent non-empty revision in this workspace's ancestry.
    pub last_modified: Option<i64>,
}

impl Workspace {
    /// The root as jj reported it, or an error if the record is impossible.
    /// Same contract as [`WorkspaceEntry::root_state`].
    pub fn root_state(&self) -> Result<WorkspaceRoot<'_>> {
        root_state_of(&self.name, &self.path, self.root_diagnostic.as_deref())
    }

    /// Classify a bookmark as at-head or behind by comparing its `change_id`
    /// against the first revision of this workspace's displayed list, falling
    /// back to the working-copy commit when that list is empty. Deliberately
    /// not an effective head: this drives a display column, and the displayed
    /// list is what the user is looking at.
    pub(crate) fn classify_bookmark(&mut self, name: String, change_id: String) {
        let head_id = self
            .revisions
            .first()
            .map(|r| r.change_id.as_str())
            .unwrap_or(&self.change_id);
        if head_id == change_id {
            self.bookmarks_at_head.push((name, change_id));
        } else {
            self.bookmarks_behind.push((name, change_id));
        }
    }
}

#[derive(Clone)]
pub struct RevisionInfo {
    pub change_id: String,
    pub description: String,
}

/// A single jj operation from `jj op log`.
#[derive(Clone, Debug)]
pub struct Operation {
    /// Validated, because it selects the target of `jj op restore`, which
    /// rewrites the whole repository state.
    pub id: OpHeadId,
    pub description: String,
    pub is_snapshot: bool,
    pub is_current: bool,
    /// jj's operation metadata, rendered `key: value` per line. Parsed but
    /// never displayed: jj records the creating command's whole argv here
    /// (`args: jj describe --message …`), so it is the field most likely to
    /// carry hostile bytes, and decoding it tests that JSON keeps such free
    /// text from forming extra records.
    pub attributes: String,
    /// When the operation started, as local `HH:MM`. jj formats it
    /// (`self.time().start().local().format("%H:%M")`), so ji never parses a
    /// timestamp serialization.
    pub time: String,
}

/// Maximum revisions that can be abandoned/squashed in one operation.
/// Safety cap to prevent catastrophic data loss from bad revsets.
const MAX_DESTRUCTIVE_REVISIONS: usize = 50;

// ---------------------------------------------------------------------------
// Structured template transport
// ---------------------------------------------------------------------------
//
// Machine templates emit one json({…}) object per line, with a serde schema
// beside each template. src/jj_json.rs deserializes raw lines as objects so
// duplicate/unknown fields and malformed ids fail closed. Field order is free.
// Workspace list and completion use try() for a root-free fallback record.
// The graph embeds a nonce-keyed JSON marker in its single ANSI render;
// file_show_raw uses an empty template to request only file bytes.
// Template-shape tests, a source census, and real-runner tests pin the transport.
// Production --template census: 34 sites here (30 JSON-lines, one graph render,
// one plain-text graph cross-check, one raw file show, one empty reconcile
// render), 15 in jj_utils.rs, two in mutation_rev.rs, and one in graph.rs.
// Update machine_json_templates_match_record_fields whenever adding a
// template or call site.

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdDescriptionRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    pub change_id: String,
    pub description: String,
}

pub(crate) const TMPL_ID_DESC: &str =
    r#"json({"change_id" => change_id, "description" => description}) ++ "\n""#;

/// Descriptions are JSON strings, so their contents cannot introduce records.
pub(crate) fn id_desc_records(output: &str) -> Result<Vec<IdDescriptionRecord>> {
    jj_json::json_lines(output, "change-id/description query")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeIdRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
}

const TMPL_CHANGE_ID: &str = r#"json({"change_id" => change_id}) ++ "\n""#;

/// Whether a field is shaped like the full change id a bare `change_id`
/// template renders: exactly 32 characters from jj's reverse-hex alphabet,
/// `k`–`z`. Both backends store a 16-byte change id and render it this way.
///
/// Record framing is established separately by the JSON object reader.
pub(crate) fn is_change_id(field: &str) -> bool {
    field.len() == 32 && field.bytes().all(|b| b.is_ascii_lowercase() && b >= b'k')
}

// ---------------------------------------------------------------------------
// Working-copy snapshot policy: taxonomy and census
// ---------------------------------------------------------------------------
//
// TOTAL RULE: a jj call auto-snapshots the working copy iff it omits
// `--ignore-working-copy`.
//   - omit (live):    `jj_cmd_wc`, `jj_cmd_ws_wc` (+ the `run_jj_ws_live`,
//                     `run_jj_ws_live_once`, and `run_live_retrying` wrappers)
//   - include (read): `jj_cmd`, `jj_cmd_at`, `jj_cmd_ws`, `jj_cmd_bootstrap`
//                     (+ `run_jj`, `run_jj_bootstrap_timeout`, and the raw
//                     readers consuming them)
//
// LOGGING RULE: every jj subprocess is recorded by `subprocess_log` except the
// two repository-discovery calls (`workspace_root_by_name`,
// `default_workspace_root_via`), which pass `LogPolicy::Unlogged` (rationale
// on `LogPolicy`).
// Every jj subprocess in production code is constructed via one of these
// builders (`run_jj*`, `run_jj_output`, and direct `.status()` calls all
// consume one); the only exceptions are the builder bodies themselves, the
// version-detection call built by `version_command`. Test fixtures go through the
// dev-dependency `ji-test-support` and construct no jj `Command` here. Pinned
// by the census test
// `jj_call_census_is_maintained` below.
//
// IDENTITY RULE: a repo-root call is built from the anchored `RepoContext`,
// never from a bare path. `jj_cmd` and `jj_cmd_wc` re-establish the repository
// immediately before they hand out the `Command`, so a repo-root subprocess
// cannot run against a repository that replaced the anchored one. That includes
// the reads a phase makes *before* any workspace is assessed, such as
// `commands::detect_sync_mode`. The check is
// filesystem-only, so it neither recurses through the builder nor costs a
// subprocess.
//   - `jj_cmd_at` is the single pre-context exception: `default_workspace_root_via`
//     asks a candidate workspace's repository for its default workspace, which
//     is the question whose answer *becomes* the context. It is private and its
//     call count is pinned.
//
// The same rule covers a workspace-path call, with the handle supplying what
// the root cannot: `jj_cmd_ws` takes `(&RepoContext, &AssessedWorkspace)` and
// calls `ctx.ensure_workspace` before handing out the `Command`. It needs both:
// a handle alone cannot revalidate, because proving attachment means
// re-running the resolver against the retained repository, which only the
// context holds. Two distinct failures are caught: the directory
// now leading to a different repository (which a cached path cannot see at
// all), and the directory having been replaced at the same pathname by another
// workspace of *this* repository (which attachment alone classifies `Attached`,
// so only the retained `DirIdentity` catches it).
// `jj_cmd_ws_wc` takes the same pair, for the same reason and with more at stake:
// everything built from it either mutates the workspace's working copy or
// probes it live, so a `Command` handed out against a directory that stopped
// being this repository's workspace would write to the wrong tree rather than
// merely read the wrong answer. Both builders are covered by construction; a
// caller-side `ctx.ensure_workspace` or `App::probe_staleness`'s per-root
// classification remains only where it gives the refusal a distinct channel,
// named at each such site.
//
// SOLE-PROVIDER RULE: guarding the builders is not enough on its own, because a
// caller that still *holds* a second root can assess against the context and act
// on the field. So the command APIs have none: `CloseParams`, `TransferParams`,
// `SyncParams` and `CreateParams` carry `ctx` and no `repo_root`, their owned
// mirrors carry neither, `App` owns the context instead of a root, and
// `tui::effect::execute` takes no root parameter. `ctx.root()` is the only
// spelling of the repo root anywhere below the entry points. The op heads are
// read by `read_op_heads`/`require_single_op_head`, which take the context like
// everything else, since they spawn no jj and no command builder sees them.
// They read the context's *resolved* repository directory rather than a
// `root()`-relative join, which is not the same path once the anchor is a
// linked workspace, and they propagate every failure rather than collapsing it
// into `None`.
//
// The context provides three paths, each with its own guard.
// `ctx.root()` is the default workspace (`ensure_current`);
// `ctx.current_workspace_root()` is the workspace the operation was anchored
// *from* (`ensure_current_workspace`), which is where `JI_LOG=1` writes and
// which no jj call would ever touch; and `ctx.retained_root()` hands the
// anchored root to a *deferred* action as a `RetainedDir` without re-reading the
// pathname. `RetainedDir::capture(ctx.root())` would retain whatever occupies
// it at capture time, which is the replacement the guard exists to catch.
//
// The same reasoning covers the two *deferred* actions that take a directory
// rather than a repository: a pending `remove_dir_all` after close, and the
// post-close `cd`. Neither acts through a jj call, so no builder guards them;
// both act an unbounded interval after the decision, across a confirmation
// prompt or the whole TUI event loop. Each therefore carries a `RetainedDir` captured before
// the close mutated anything and re-proves it immediately before acting:
// `commands::removal::remove_workspace_files` for the deletion (one
// implementation for all three delete sites, the creation unwind included) and
// `shell::apply_close_cd` for the directive. Before deleting files, ji
// checks the directory and workspace list for other workspaces and looks
// for the repository itself. A close with deletion also checks before
// changing anything. A concurrent registration can still escape both checks.
//
// FILESYSTEM RULE: the *immediate* repo-root and current-workspace filesystem
// accesses are guarded too, outside the builders: they spawn no jj at all, so
// no builder ever sees them. Configuration
// (`config::load_config`/`create_config`), the hook-approval store key
// (`approvals::repo_identity`), the undo/redo stack
// (`action_history::load`/`save`), everything else under `.ji`
// (`state_dir::StateDir`, which holds the directory open and proves before each
// operation relative to it), and the operation heads (`read_op_heads`, which
// proves before its `read_dir` and again before each advance of the directory
// iterator) each take the context and re-prove it. The unit is the *operation*,
// not the call: a proof precedes the directory creation, each read, and the
// file write, so a sequence re-proves between its own steps and a single entry
// check is not enough. `jj_utils::JiDir` exists to make that expressible: a
// function handed an already-proven `&Path` could only ever be guarded once.
// Pinned by
// `every_multi_step_filesystem_access_re_proves_between_its_steps`.
//
// COLOR RULE: every builder takes an `OutputMode` and passes exactly one
// `--color` flag; no call site adds its own. jj reads `ui.color` before
// `stdout.is_terminal()`, so without the flag a user's `ui.color = "always"`
// colors output ji parses, including the workspace-list root envelope and
// every `change_id` field. `OutputMode::Graph` (the TUI graph pass) is the
// single deliberate `--color always`.
//
// Variant taxonomy: which form belongs at a site:
//
// 1. Read recorded state ........ ignore-WC (`jj_cmd`/`jj_cmd_ws`/`run_jj`);
//    `git_dir` uses the repo-root builder and raw output for Git path bytes.
//    `git_for_each_ref` runs Git itself in that directory, ji's one direct
//    Git call, with the context's environment and no working directory.
//    `pending_git_refs` compares its answer with jj's own record to find refs
//    a live command would import, which no jj command reports without
//    importing them.
//    `resolve_user_revision` evaluates the user's revset in the workspace it
//    is given, under the user's config.
//    per-keystroke shell completion reads via `jj_cmd_bootstrap` +
//    `run_jj_bootstrap_timeout` (cwd-relative, no version check, no `-R`,
//    bounded ~9s timeout): `completion_workspaces`/`completion_local_bookmarks`.
//    Utility revision readers and the operation readers use JSON objects;
//    resolved_op_head reads exactly one id, stale_snapshot_log includes an id
//    array of parents, and preserved_stale_working_copy uses commit-id objects.
//    tracked_files requests typed JSON entries at @ for Finder capture.
//    `workspace_chains` reads every workspace's chain for abandon's live check.
//    After ji forgets the source, `jj_utils::survivors` checks which revisions
//    still exist and which are still in use. Trivial-head cleanup checks
//    for divergence and local bookmarks, then checks workspace use before
//    abandoning each revision. A squash close checks the commits it will combine.
//    `jj_utils::find_squash_range` lists the workspaces, then resolves the
//    source's unique commits and their squash destination. Squash repeats
//    this before `squash_into`. Close also does so before forgetting the source.
//    Abandon, trivial cleanup, and squash list registered names just before
//    dispatch so jj can exclude workspace ancestors without aliasable calls.
//    Before forgetting the source, close reads its head and the chain of
//    trivial commits below it. It then reads the intervening operations and
//    the chain at each one (`jj_utils::SourceChain`, pinned to an operation).
//    Abandon checks the workspace list for a restored source before touching
//    the bookmarks or reporting a failed abandon.
//    `snapshot_workspaces` verifies each involved directory with
//    `workspace_name_on_disk` before the entry snapshots. A close deleting
//    files verifies its source name again when retaining the .jj marker,
//    reads `git_dir`, lists workspaces inside the directory, and
//    checks gitlink ownership before suggesting a close. The
//    delete reads `git_dir` and the list again (`commands::removal`).
//    `anchor_colocated` asks jj's own colocation predicate through isolated
//    `run_jj_read`, without inspecting `.git` (bucket 1).
//    The stale scan resolves workspace_head_id once, then tracked_files_at and
//    file_show_raw read that immutable commit at scan and deferred save.
//    The shared file-show site suppresses the user template and passes an
//    escaped root-file literal after --. All reads retain ignore-WC policy.
// 2. Involved-workspace freshness (gate / CLI entry) ... explicit
//    `snapshot_ws` (conditional) via `commands::snapshot_workspaces`:
//    capture src/tgt pending edits descendant-first so the planned operation
//    reflects reality; stale involved copies refuse with repair guidance.
// 3. Execution-time freshness + third-party protection ... explicit
//    `snapshot_ws`, broad + fail-loud, descendant-first, in
//    `commands::prepare_execution_freshness`; assess every entry before
//    snapshotting. A positively unattached third-party workspace is skipped
//    with an advisory; `RootUnavailable` is the one deliberate exception
//    that also permits a skip without proving non-attachment. Either issue
//    is fatal for an involved workspace; an indeterminate assessment aborts.
//    Each attached workspace is re-proved immediately before its own
//    snapshot, capturing pending edits before a rewrite can rebase/stale
//    them. A jj-stale third-party workspace is left for `update-stale`;
//    any involved snapshot failure aborts. Undo and redo use the same
//    pass with no required tier so pending edits count as intervening work.
// 4. WC-behind detection (which workspaces need `update-stale`) ... live
//    `jj status` (`is_workspace_stale`/`stale_workspace_names`); the
//    conditional snapshot side effect is incidental (and load-bearing only
//    at the TUI dialog-open probe in `refresh()`).
//    All three stale-status APIs return `Result`: a `bool` has no channel
//    for "this is not the repository this operation anchored to", which
//    must not read as "not stale". Each caller's refusal behavior is
//    defined at the call site. `is_workspace_stale`/`stale_workspace_names`
//    take an assessed handle, so a *registered* workspace whose directory
//    vanished refuses rather than reporting "not stale".
//    **Attachment-gated.** The TUI's three workspace probes share
//    `App::probe_staleness`, which classifies each root against the anchored
//    `RepoContext` immediately before that root's own `jj status`; a
//    positively unattached workspace is never probed (for
//    `DifferentRepoDir` the probe would otherwise snapshot the *other*
//    repository), and an indeterminate one blocks mutating dialogs. The
//    fourth, `is_working_copy_stale` against the default workspace, is gated
//    on `RepoContext::ensure_current` in its `jj_cmd_wc` builder;
//    `App::probe_working_copy_stale` surfaces the refusal.
// 5. Safety inspection of the live WC ... explicit `snapshot_ws` then an
//    isolated ignore-WC `jj log` in the same workspace
//    (`jj_utils::check_revision_safety`/`check_working_copy_safety`/
//    `check_chain_safety`) forces pending edits into the emptiness test,
//    which must not see the user's aliases (a live read would).
// 6. Mutation that reads/writes the WC ... live builders; auto-snapshot
//    inherent (`op_restore`, `create_workspace`, `split_revision`,
//    `update_stale`, `update_workspace_stale`, `new_merge`;
//    `jj_utils::step_head`/`make_head`/`edit_workspace_head`/`describe_empty_merge` via
//    `run_jj_ws_live` or `run_jj_ws_live_once`).
// 7. Mutation under ignore-WC with freshness from a preceding explicit
//    snapshot ... `workspace_forget` (here) and `operations::forget_for_abandon`
//    via `workspace_forget_snapshotted`, the `operations.rs` squash
//    target snapshot and create's
//    step-source path.
//    Buckets 6–7 use the guarded builders and the command layer's re-proofs
//    at operation boundaries, as described by the IDENTITY RULE above.
// 8. Mutation under ignore-WC with *no* snapshot, deliberately ...
//    `workspace_forget_without_snapshot`: the TUI's orphan forget (no
//    directory left to snapshot) and the `ji new` unwind, which is undoing
//    the materialization a snapshot would otherwise capture. It belongs
//    here and not in bucket 7: there is no preceding snapshot and none is
//    wanted.
//    Both forget forms verify the recorded root's gitlink ownership before
//    dispatch and use --quiet, returning successful stderr as warning lines.
//    Every ignore-WC mutation uses `run_jj_mutation` or its warning-lines
//    variant, sharing `dispatch_jj_mutation`: only after builder revalidation
//    and caller safety checks does it mark the context immediately before spawn.
//    The sole exception is `export_git_refs`: plain `run_jj_warning_lines`
//    prevents an export from re-arming the flag. Command finalizers and the TUI
//    tail take that flag and export only when the anchor is colocated, before
//    recording a checkpoint. Live commands retain jj's own export policy.
//
// Census of live/snapshot call sites (update alongside the tripwire table
// in `jj_call_census_is_maintained` when adding/removing a site):
//   - `snapshot_ws`: `workspace_forget` (here), `operations::forget_for_abandon`
//     and `forget_source` (which arm recovery between the snapshot and forget
//     dispatch);
//     `commands::snapshot_required`, shared by entry (bucket 2) and
//     the protection phase's involved tier (bucket 3), plus the protection
//     phase's third-party tier in `commands::snapshot_attached`, shared
//     with undo and redo, which retains its skip classifier;
//     `commands::create` best-effort entry snapshot ahead of the
//     Finder-metadata capture (bucket 2; makes the capture's `file list`
//     see pending source files);
//     `operations.rs` create step-source and `squash` target (bucket 7);
//     the TUI's Split before its undo point (bucket 6);
//     `jj_utils::check_chain_safety` and `check_emptiness` ahead of their
//     isolated emptiness reads (bucket 5).
//   - `snapshot_ws` + `run_jj_ws_read`: `jj_utils::check_chain_safety`,
//     `check_emptiness` (shared by check_revision_safety/
//     check_working_copy_safety); both emptiness forms read JSON objects
//     under the isolated policy (bucket 5).
//   - `run_jj_ws_read` alone: `workspace_name_on_disk` (bucket 1).
//   - `run_jj_ws_live`: `snapshot_ws`, plus `guarded_new` and `edit_workspace_head`
//     (bucket 6). Each operand checks the planned heads after jj's own
//     snapshot, including on retries. `guard_failure` diagnoses refusals
//     with a single isolated workspace list.
//   - `run_jj_ws_live_once`: `step_head` and `describe_empty_merge`
//     (bucket 6). Their decisions depend on a prior reading of the graph.
//   - `run_live_retrying`: only `run_jj_ws_live` and `create_workspace`.
//     Rebuild after a sibling-operation refusal at the initial snapshot.
//     Restore, split, update-stale, and status probes stay single-shot.
//   - `jj_cmd_wc` (repo-live): `op_restore`, `create_workspace`,
//     `split_revision`, `update_stale`, `is_working_copy_stale`.
//   - CONFIG POLICY, orthogonal to the snapshot buckets: every machine read
//     runs with `JJ_CONFIG=` (`isolate`), so the user and system config layers,
//     and their template/revset aliases, cannot change its answer. Mutations,
//     snapshots, display renders (`op_show`, the graph), and reads of the
//     user's own settings keep the full user config. The functions allowed a
//     user-config builder are listed in `USER_CONFIG_FNS`, pinned by
//     `read_sites_use_the_read_policy`.
//   - `jj_read_cmd_ws` (workspace ignore-WC, isolated): `workspace_head_id`,
//     `tracked_files_at` (Finder and stale reads), `file_show_raw`.
//   - `jj_cmd_ws` (workspace ignore-WC, user config): `jj_read_cmd_ws`'s
//     delegation, `metaedit_author_in_workspace`, `new_on_in_workspace`,
//     `progress_workspace`, `resolve_user_revision` (a read, bucket 1).
//   - `jj_read_cmd` (repo ignore-WC, isolated): `run_jj_read`, `git_dir`;
//     `stale_snapshot_log` reads the bounded operation graph, and
//     `preserved_stale_working_copy` reads the workspace head at the snapshot
//     operation and checks its visibility at the current head (these
//     stale-recovery reads are pinned to an operation, bucket 1).
//   - `jj_cmd` (repo ignore-WC, user config): `jj_read_cmd`'s delegation,
//     `run_jj`, `log_graph_with_heads_inner` and its `graph_change_ids`
//     cross-check, `shortest_change_ids` (display prefixes, through `run_jj`), `workspace_forget_snapshotted`,
//     `workspace_forget_without_snapshot`, `rebase_source`, `squash_into`
//     (the last four mark construction refusals without changing their
//     ignore-WC policy).
//     `create_bookmark`, `bookmark_set_exact`, `bookmark_delete`,
//     `create_bookmark_at`, `abandon_revisions`, and `export_git_refs` are
//     repo ignore-WC mutations with user config. Bookmark creates and sets
//     take symbols, while deletion takes an exact pattern.
//     The graph uses one ANSI log call; its word-wrap pin comes from `OutputMode::Graph`.
//     The templates.log fallback is read once per session through run_jj
//     (config get, ignore-WC, bucket 1).
//     The textual census also counts two TestEnv builders in the recovery tests:
//     an ignore-WC registry read and an at-operation sibling write.
//   - `jj_cmd_at`: `jj_cmd`'s delegation and `default_workspace_root_via`;
//     `jj_cmd_bootstrap`: `workspace_root_by_name`, `completion_workspaces`,
//     `completion_local_bookmarks`. The completion readers use
//     `run_jj_bootstrap_timeout` (bucket 1).
//     The textual census includes two bootstrap fixtures exercising the
//     workspace and bookmark completion templates through that same runner.
//     It also includes the output-policy builder test, which spawns no command.
//   - `jj_cmd_ws_wc` (workspace-live): `run_jj_ws_live`, `run_jj_ws_live_once`,
//     `is_workspace_stale`, `update_workspace_stale`.
//   - `is_workspace_stale`: `stale_workspace_names` (batch), the TUI's
//     shared `App::probe_staleness` (which serves both the `refresh()`
//     dialog-open probe and the periodic/selection poll),
//     `operations::forget_for_abandon`, and `commands::snapshot_attached`'s
//     stale-skip classifier (bucket 3), and `commands::snapshot_required`
//     after an involved snapshot failure (buckets 2–3).
//   - `stale_workspace_names`: `commands::post_op_stale` (WC-behind
//     report). The TUI's selection poll does not call it: it needs the
//     per-root attachment gate, which only the per-path loop in
//     `App::probe_staleness` can apply.
//   - `update_workspace_stale`: post-op staleness resolution in
//     sync/close/transfer + `resolve_predicted_stale` + TUI stale actions,
//     `operations::forget_for_abandon`'s pre-forget repair,
//     `commands::create`'s post-add source repair, and the `ji new` unwind's
//     source restore (bucket 6; jj may rewrite files or create a recovery
//     commit, which is why the unwind proves the source is still its own
//     before calling it).
//     Source/target repairs loop over the two directly-mutated workspaces
//     (one call site each in sync/transfer, a shared helper in close) and
//     surface a failure as a post-operation error; the third-party
//     `resolve_predicted_stale` pass stays best-effort and returns warnings.

// ---------------------------------------------------------------------------
// Core helpers: all jj commands go through here
// ---------------------------------------------------------------------------

/// Color and wrapping policies for a jj invocation, owned by the command builders.
///
/// jj resolves color from `ui.color` *before* consulting `stdout.is_terminal()`
/// (`ColorChoice::Always => (true, false)`)
/// (jj 0.48.0, `cli/src/ui.rs:248-254`), so a captured pipe is colored
/// anyway for a user who sets `ui.color = "always"`. Omitting the flag lets the
/// user's config, not the terminal, decide whether our parsers see ANSI, so
/// every builder passes exactly one explicit flag.
///
/// Machine and graph output also disable `ui.log-word-wrap`: wrapping at the
/// terminal width can split JSON records and graph transport markers. The TUI
/// pane controls the graph's visible width. Interactive output keeps jj's own
/// color and wrapping policies.
///
/// The one call this does not cover is `jj --version` (`jj_version`), which
/// writes no labeled output (verified under `ui.color = "always"` on jj
/// 0.48.0) and is what the version check itself parses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputMode {
    /// Structured output this crate parses: `--color never`. ANSI decoration
    /// would corrupt every JSON record and encoded field, template-error
    /// diagnostics included.
    Machine,
    /// The TUI graph pass, whose ANSI *is* the payload: `--color always`.
    Graph,
    /// Output that goes straight to the user's terminal (the interactive
    /// `jj split` diff editor): no flag, so jj applies its own terminal policy.
    Interactive,
}

impl OutputMode {
    fn apply(self, cmd: &mut Command) {
        match self {
            Self::Machine => {
                cmd.args(["--color", "never", "--config", "ui.log-word-wrap=false"]);
            }
            Self::Graph => {
                cmd.args(["--color", "always", "--config", "ui.log-word-wrap=false"]);
            }
            Self::Interactive => {}
        }
    }
}

/// The environment jj (and hook) subprocesses run with.
///
/// [`Self::Inherited`] is what ships: jj sees the user's real environment.
/// [`Self::Exact`] exists for tests: it is how the hermetic boundary reaches the
/// integration-suite calls into this module that run **in-process** rather than
/// through the `ji` binary. Without it, those calls would create commits under
/// whatever identity the developer has configured.
///
/// The map is `Arc`-shared because [`RepoContext`] is `Clone` and is cloned per
/// operation.
#[derive(Clone, Debug, Default)]
pub enum JjEnv {
    /// Inherit the process environment. Production behavior.
    #[default]
    Inherited,
    /// Replace the environment wholesale, and default the working directory to
    /// a repository-free one. Tests only.
    Exact {
        vars: std::sync::Arc<BTreeMap<OsString, OsString>>,
        /// Working directory for builders that set none of their own.
        ///
        /// jj resolves a repository from the
        /// process working directory on *every* invocation, including
        /// `jj --version`, and then loads that repository's config. A fixture
        /// command left at the process cwd therefore lands on the developer's
        /// own repository while carrying the fixture's `XDG_CONFIG_HOME`. A real
        /// repository usually *has* a `config-id` whose metadata is absent from
        /// the fixture's store, so jj "repairs" it by writing a fresh entry
        /// there (jj 0.48.0, `config/src/secure_config.rs:382-389`): an
        /// allocation on what looks like a pure read.
        neutral_dir: PathBuf,
    },
}

impl JjEnv {
    /// Build an exact environment from a fixture's recipe.
    ///
    /// `neutral_dir` must contain no jj repository; a fixture's `TMPDIR` is
    /// the natural choice.
    #[must_use]
    pub fn exact(map: BTreeMap<OsString, OsString>, neutral_dir: PathBuf) -> Self {
        Self::Exact {
            vars: std::sync::Arc::new(map),
            neutral_dir,
        }
    }

    /// Apply to a command under construction.
    ///
    /// `Exact` clears first rather than merely overriding, so a variable absent
    /// from the recipe is absent from the child.
    ///
    /// Call this **before** setting a builder's own `current_dir`, so the
    /// neutral default is overridden where a real one is known.
    fn apply(&self, cmd: &mut Command) {
        self.apply_vars(cmd);
        if let Self::Exact { neutral_dir, .. } = self {
            cmd.current_dir(neutral_dir);
        }
    }

    /// The variables only, leaving `current_dir` alone.
    ///
    /// For subprocesses that are not jj and already have a working directory
    /// that matters: hook shells, which run *in the workspace*. Overriding
    /// their cwd with the neutral directory would silently relocate everything
    /// a hook writes.
    /// The value of `key` in the environment jj subprocesses receive.
    pub fn var(&self, key: &str) -> Option<OsString> {
        match self {
            Self::Inherited => std::env::var_os(key),
            Self::Exact { vars, .. } => vars.get(std::ffi::OsStr::new(key)).cloned(),
        }
    }

    /// The home directory a jj child resolves, where ji can know it.
    ///
    /// `Inherited` makes the call jj makes: jj takes its home from
    /// etcetera 0.11.0 `home_dir()` (jj 0.48.0, `cli/src/config.rs:377-381`), which is
    /// `std::env::home_dir()` (`src/lib.rs:112-113`): `HOME` when non-empty,
    /// else the passwd entry. `Exact` answers only from its own map; a child
    /// without a non-empty `HOME` there would consult passwd, which ji does not
    /// emulate for an explicit environment, so that is `None`.
    pub fn home_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Inherited => std::env::home_dir(),
            Self::Exact { vars, .. } => vars
                .get(std::ffi::OsStr::new("HOME"))
                .filter(|home| !home.is_empty())
                .map(PathBuf::from),
        }
    }

    pub(crate) fn apply_vars(&self, cmd: &mut Command) {
        if let Self::Exact { vars, .. } = self {
            cmd.env_clear();
            for (key, value) in vars.iter() {
                cmd.env(key, value);
            }
        }
    }
}

/// Build a `Command` targeting a repo via `--repository`, from a bare path.
/// Includes `--ignore-working-copy`. Sets `current_dir(repo)` so that any paths
/// in jj output are repo-root-relative.
///
/// **Pre-context exception, for the anchoring path only.** Every other repo-root
/// call goes through [`jj_cmd`], which re-validates the anchored
/// [`RepoContext`] first. This one exists because
/// [`default_workspace_root_via`] asks a *candidate* workspace's repository what
/// it calls its default workspace, which is step 3 of
/// `RepoContext::discover_from`, the question whose answer *becomes* the
/// context. It cannot take a context because none exists yet.
///
/// It is not `jj_cmd_bootstrap` because discovery needs `--repository`, which
/// the bootstrap builder omits. This function is private, resolves no identity
/// of its own, and its call count is pinned by `jj_call_census_is_maintained`.
fn jj_cmd_at(repo: &Path, color: OutputMode, env: &JjEnv) -> Command {
    let mut cmd = Command::new("jj");
    env.apply(&mut cmd);
    cmd.current_dir(repo)
        .arg("--repository")
        .arg(repo)
        .arg("--ignore-working-copy");
    color.apply(&mut cmd);
    cmd
}

/// The `JJ_CONFIG` every machine read runs with: empty, so jj loads no user
/// and no system config layer (jj 0.48.0, `cli/src/config.rs:294-299`)
/// (jj 0.48.0, `cli/src/config.rs:339-349`): the value is a path list with empty
/// entries dropped, and any value suppresses `/etc/jj`.
/// Their template and revset aliases therefore cannot change what a
/// read returns. Repo and workspace layers still load; `config_layers` guards
/// those. Needs no file and allocates nothing.
pub(crate) const ISOLATED_JJ_CONFIG: &str = "";

/// Run `cmd` without the user and system config layers. Applied after
/// [`JjEnv::apply`], so it also replaces a fixture's `JJ_CONFIG`.
///
/// Also pins the read to the current operation (`--at-operation=@`). A jj
/// that loads diverged operation heads merges them and publishes the merge,
/// rebasing commits as it does; under this config those commits would carry
/// no identity and no signing. Pinned, jj refuses instead ([`diverged_op_heads`])
/// and merges nothing; [`run_jj_read`] then lets jj merge under the user's
/// config and retries. A caller's own later `--at-operation` overrides this one
/// (jj takes the last occurrence).
fn isolate(cmd: &mut Command) {
    cmd.env("JJ_CONFIG", ISOLATED_JJ_CONFIG);
    cmd.arg("--at-operation=@");
}

/// jj's refusal to load `@` while the operation heads have diverged
/// (jj 0.48.0, `lib/src/op_walk.rs:65-70,87-104`).
pub(crate) fn diverged_op_heads(err: &anyhow::Error) -> bool {
    err.downcast_ref::<JjCommandError>()
        .and_then(JjCommandError::primary_diagnostic)
        == Some(r#"The "@" expression resolved to more than one operation"#)
}

/// Let jj merge diverged operation heads under the user's config (identity,
/// signing), by loading the repository once with a read that renders nothing
/// (`workspace list`, not `op log`, which callers use as a baseline read).
fn reconcile_op_heads(ctx: &RepoContext) -> Result<()> {
    run_jj(ctx, &["workspace", "list", "--template", ""])
        .map(|_| ())
        .context("merging concurrent jj operations under your jj config")
}

// One initial attempt and four chances for a concurrent writer to finish.
const RETRY_DELAYS_MS: [u64; 4] = [10, 20, 40, 80];

/// A concurrent writer can split the heads again between the merge and the
/// isolated read. Merge under the user's config before each new attempt.
fn read_reconciling<T>(ctx: &RepoContext, read: impl Fn() -> Result<T>) -> Result<T> {
    let mut result = read();
    for delay in RETRY_DELAYS_MS {
        if !result.as_ref().is_err_and(diverged_op_heads) {
            break;
        }
        thread::sleep(Duration::from_millis(delay));
        reconcile_op_heads(ctx)?;
        result = read();
    }
    result
}

/// [`jj_cmd`] for a machine read: `--ignore-working-copy`, user and system
/// config layers dropped ([`isolate`]). Never for a mutation, which needs the
/// user's identity, signing, and `immutable_heads()`.
fn jj_read_cmd(ctx: &RepoContext, color: OutputMode) -> Result<Command> {
    let mut cmd = jj_cmd(ctx, color)?;
    isolate(&mut cmd);
    Ok(cmd)
}

/// [`jj_cmd_ws`] for a machine read in an assessed workspace; see
/// [`jj_read_cmd`].
pub(crate) fn jj_read_cmd_ws(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    color: OutputMode,
) -> Result<Command> {
    let mut cmd = jj_cmd_ws(ctx, ws, color)?;
    isolate(&mut cmd);
    Ok(cmd)
}

/// Build a `Command` targeting the anchored repository. Includes
/// `--ignore-working-copy`.
///
/// Fallible by construction: the repository identity is re-established
/// immediately before the `Command` is handed out, so a repo-root subprocess
/// cannot be spawned against a repository that replaced the anchored one. The
/// check is filesystem-only (`RepoContext::ensure_current` →
/// `resolve_repo_reference`), so it neither recurses through this builder nor
/// costs a subprocess: three or four `stat` calls, cheap next to spawning jj.
fn jj_cmd(ctx: &RepoContext, color: OutputMode) -> Result<Command> {
    ctx.ensure_current()?;
    Ok(jj_cmd_at(ctx.root(), color, ctx.env()))
}

/// Build a `Command` targeting the anchored repository without
/// `--ignore-working-copy`. Use only for commands that must read/write the
/// working copy (Live policy).
///
/// Fallible for the same reason as [`jj_cmd`], with more at stake: everything
/// built here either mutates the repository or touches its working copy, so a
/// command handed out against a repository that replaced the anchored one
/// would write to the wrong repo instead of reading the wrong answer.
fn jj_cmd_wc(ctx: &RepoContext, color: OutputMode) -> Result<Command> {
    ctx.ensure_current()?;
    let root = ctx.root();
    let mut cmd = Command::new("jj");
    ctx.env().apply(&mut cmd);
    cmd.current_dir(root).arg("--repository").arg(root);
    color.apply(&mut cmd);
    Ok(cmd)
}

/// Build a `Command` targeting an **assessed** workspace via `current_dir`.
/// Includes `--ignore-working-copy`.
///
/// Fallible by construction, which needs the pair: a handle
/// alone cannot revalidate, because proving attachment means re-running the
/// resolver against the *retained* repository, which only the context holds. So
/// the workspace's identity is re-established immediately before the `Command`
/// is handed out, and a directory that stopped being this repository's
/// workspace, or was swapped for another one, cannot be handed to jj.
pub(crate) fn jj_cmd_ws(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    color: OutputMode,
) -> Result<Command> {
    ctx.ensure_workspace(ws)?;
    let mut cmd = Command::new("jj");
    ctx.env().apply(&mut cmd);
    cmd.current_dir(ws.root()).arg("--ignore-working-copy");
    color.apply(&mut cmd);
    Ok(cmd)
}

/// Build a `Command` targeting an **assessed** workspace via `current_dir`,
/// without `--ignore-working-copy`. Use only for commands that must read/write
/// the working copy (Live policy).
///
/// Fallible for the same reason as [`jj_cmd_ws`], with more at stake:
/// everything built here either mutates the workspace's working copy or probes
/// it live, so a command handed out against a directory that stopped being this
/// repository's workspace would write to the wrong tree instead of reading the
/// wrong answer.
fn jj_cmd_ws_wc(ctx: &RepoContext, ws: &AssessedWorkspace, color: OutputMode) -> Result<Command> {
    ctx.ensure_workspace(ws)?;
    let mut cmd = Command::new("jj");
    ctx.env().apply(&mut cmd);
    cmd.current_dir(ws.root());
    color.apply(&mut cmd);
    Ok(cmd)
}

/// Build a `Command` for early-bootstrap calls (e.g. `workspace_root_by_name`)
/// that run before we know which repo we are operating on. Includes
/// `--ignore-working-copy`. Routes through `run_jj_raw` (no version check)
/// so shell-integration commands that don't need jj can still call it.
fn jj_cmd_bootstrap(color: OutputMode, env: &JjEnv) -> Command {
    let mut cmd = Command::new("jj");
    env.apply(&mut cmd);
    cmd.arg("--ignore-working-copy");
    color.apply(&mut cmd);
    cmd
}

/// Run a jj command against the anchored repository with
/// `--ignore-working-copy` under the user's full config. For display and the
/// few reads of the user's own settings; machine reads use [`run_jj_read`]
/// and mutations use [`run_jj_mutation`].
pub(crate) fn run_jj(ctx: &RepoContext, args: &[&str]) -> Result<String> {
    run_jj_inner(ctx.env(), jj_cmd(ctx, OutputMode::Machine)?, args)
}

/// Run a machine read against the anchored repository: `--ignore-working-copy`,
/// user and system config layers dropped ([`jj_read_cmd`]).
pub fn run_jj_read(ctx: &RepoContext, args: &[&str]) -> Result<String> {
    read_reconciling(ctx, || {
        run_jj_inner(ctx.env(), jj_read_cmd(ctx, OutputMode::Machine)?, args)
    })
}

/// Snapshot the working copy of a specific workspace (captures pending edits).
///
/// Only a tree change creates a snapshot operation
/// (jj 0.48.0, `cli/src/cli_util.rs:1852-1862`). In a colocated workspace,
/// even a clean tree can see the op head move as jj imports or exports Git refs
/// (jj 0.48.0, `cli/src/cli_util.rs:1722-1786`).
///
/// Fails on a jj-stale working copy. Callers rely on this both as a safety
/// property (`workspace_forget`) and as a classifier (the execution-time
/// protection phase skips workspaces whose snapshot failed *because* they
/// are stale; see `commands::prepare_execution_freshness`).
pub fn snapshot_ws(ctx: &RepoContext, ws: &AssessedWorkspace) -> Result<()> {
    run_jj_ws_live(ctx, ws, &["util", "snapshot"], || Ok(()))?;
    Ok(())
}

/// A machine read in a workspace directory: `--ignore-working-copy`, user and
/// system config layers dropped ([`jj_read_cmd_ws`]). Pair it with
/// [`snapshot_ws`] when the read must see pending edits.
pub(crate) fn run_jj_ws_read(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    args: &[&str],
) -> Result<String> {
    read_reconciling(ctx, || {
        run_jj_inner(
            ctx.env(),
            jj_read_cmd_ws(ctx, ws, OutputMode::Machine)?,
            args,
        )
    })
}

/// Use a single attempt when the caller cannot repeat its planning checks.
pub(crate) fn run_jj_ws_live_once(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    args: &[&str],
) -> Result<String> {
    run_jj_inner(ctx.env(), jj_cmd_ws_wc(ctx, ws, OutputMode::Machine)?, args)
}

/// Run with auto-snapshot, checking the caller's preconditions again after
/// every wait and before rebuilding the command against the workspace.
pub(crate) fn run_jj_ws_live(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    args: &[&str],
    before_retry: impl Fn() -> Result<()>,
) -> Result<String> {
    run_live_retrying(
        ctx,
        args,
        || jj_cmd_ws_wc(ctx, ws, OutputMode::Machine),
        || before_retry().map(|()| true),
    )
}

/// Only for commands whose sibling-operation refusal comes from the initial
/// snapshot, before the command's own changes (jj 0.48.0,
/// `cli/src/cli_util.rs:1839-1856,3464-3470`). Rebuild after each wait so the
/// workspace is proved again. A guard can keep jj's refusal (`Ok(false)`)
/// or return a more specific explanation of why the command must stop.
fn run_live_retrying(
    ctx: &RepoContext,
    args: &[&str],
    build: impl Fn() -> Result<Command>,
    can_retry: impl Fn() -> Result<bool>,
) -> Result<String> {
    let mut result = run_jj_inner(ctx.env(), build()?, args);
    for delay in RETRY_DELAYS_MS {
        if !result.as_ref().is_err_and(|err| {
            err.downcast_ref::<JjCommandError>()
                .is_some_and(JjCommandError::sibling_operation)
        }) {
            break;
        }
        thread::sleep(Duration::from_millis(delay));
        if !can_retry()? {
            break;
        }
        result = run_jj_inner(ctx.env(), build()?, args);
    }
    result
}

/// Classify a spawn-time failure from `Command::output()`/`spawn()`.
///
/// `ErrorKind::NotFound` has **two** causes here and the error cannot tell them
/// apart: the jj binary is not on `PATH`, or the directory the child was told to
/// `chdir` into is gone. On Unix the child relays one errno back through a pipe
/// and does not say which syscall raised it, so there is nothing in `err` to
/// discriminate on.
///
/// Only one of the two can be established positively, as with `MissingRoot`
/// versus `RootUnavailable`: a directory reported absent is proof, and nothing
/// else is. So a proved-absent working directory is named, and any other state
/// keeps the install message, which is right in practice because an existing
/// `current_dir` means the `chdir` would have succeeded.
///
/// The probe runs *after* the failed spawn, so a directory deleted and
/// recreated in between reads as present and is reported as a missing binary.
fn classify_jj_spawn_failure(err: io::Error, args: &[&str], cwd: Option<&Path>) -> anyhow::Error {
    if err.kind() == io::ErrorKind::NotFound {
        if let Some(dir) = cwd
            && matches!(dir.try_exists(), Ok(false))
        {
            return anyhow::anyhow!(
                "could not run jj in {}: that directory does not exist",
                crate::approvals::render_path(dir)
            );
        }
        anyhow::anyhow!(
            "jj binary not found on PATH. Install jj from {JJ_INSTALL_URL}, then retry."
        )
    } else {
        anyhow::Error::new(err).context(format!("failed to run jj {}", args.join(" ")))
    }
}

/// A jj subprocess that started successfully but exited non-zero.
///
/// Keeps the user-facing invocation and stderr separate so partial-success
/// operations can report the command verbatim instead of parsing anyhow text.
#[derive(Debug)]
pub struct JjCommandError {
    /// A revision change used after a forget, as distinct from a failed check.
    pub(crate) close_mutation: bool,
    command: String,
    stderr: String,
}

impl JjCommandError {
    fn new(args: &[&str], stderr: &[u8]) -> Self {
        Self {
            close_mutation: matches!(
                args.first().copied(),
                Some("new" | "edit" | "squash" | "abandon")
            ),
            command: format_jj_command(args),
            stderr: String::from_utf8_lossy(stderr)
                .trim_end_matches(['\r', '\n'])
                .to_string(),
        }
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    pub fn stderr(&self) -> &str {
        &self.stderr
    }

    /// The primary user error, excluding the heading.
    pub fn primary_diagnostic(&self) -> Option<&str> {
        self.primary_line()?.strip_prefix("Error: ")
    }

    /// A guarded parent or edit/squash destination selected nothing, or names
    /// a workspace that is gone.
    pub(crate) fn empty_operand(&self) -> bool {
        self.primary_diagnostic().is_some_and(|message| {
            message == "No revisions found to use as parent"
                || (message.starts_with("Revset `")
                    && message.ends_with("` didn't resolve to any revisions"))
                || (message.starts_with("Workspace `")
                    && message.ends_with("` doesn't have a working-copy commit"))
        })
    }

    /// Skip status, warnings, and leading hints. Only the first error
    /// heading counts, never a later hint or cause
    /// (jj 0.48.0, `cli/src/command_error.rs:1236-1291`).
    fn primary_line(&self) -> Option<&str> {
        self.stderr.lines().find(|line| {
            line.starts_with("Error:")
                || line.starts_with("Config error:")
                || line.starts_with("Internal error:")
                || line.starts_with("Caused by:")
        })
    }

    /// jj prints this as an internal error with two short operation hashes
    /// (jj 0.48.0, `cli/src/command_error.rs:302-315,1229-1244` and
    /// `cli/src/cli_util.rs:4013-4015`). Never match a cause, hint, or argv.
    pub(crate) fn sibling_operation(&self) -> bool {
        let Some((repo, wc)) = self
            .primary_line()
            .and_then(|line| line.strip_prefix("Internal error: The repo was loaded at operation "))
            .and_then(|rest| {
                rest.split_once(", which seems to be a sibling of the working copy's operation ")
            })
        else {
            return false;
        };
        let short_hash =
            |id: &str| id.len() == 12 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        short_hash(repo) && short_hash(wc)
    }

    #[cfg(test)]
    pub(crate) fn for_test(args: &[&str], stderr: &str) -> Self {
        Self::new(args, stderr.as_bytes())
    }
}

impl fmt::Display for JjCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed: {}", self.command, self.stderr)
    }
}

impl std::error::Error for JjCommandError {}

fn format_jj_command(args: &[&str]) -> String {
    let mut words = Vec::with_capacity(args.len() + 1);
    words.push("jj".to_string());
    words.extend(args.iter().map(|arg| shell_quote_word(arg)));
    words.join(" ")
}

/// Control characters cannot be displayed literally on one line. A backslash
/// inside single quotes can escape another backslash or quote in fish.
pub(crate) fn portable_shell_name(name: &str) -> bool {
    !name.contains('\\') && !name.chars().any(char::is_control)
}

pub(crate) fn shell_quote_name(name: &str) -> Option<String> {
    portable_shell_name(name).then(|| shell_quote_word(name))
}

pub(crate) fn shell_quote_word(word: &str) -> String {
    if !word.is_empty()
        && !word.starts_with('=')
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_=+./:@,".contains(c))
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}

/// Classify a non-zero exit from a jj subprocess. Detects the common
/// "not in a jj repo" stderr substring and points the user at `ji init`.
fn classify_jj_nonzero(args: &[&str], stderr: &[u8]) -> anyhow::Error {
    let stderr_str = String::from_utf8_lossy(stderr);
    if stderr_str.contains("There is no jj repo in") || stderr_str.contains("no jj repo") {
        anyhow::anyhow!(
            "not inside a jj repository. Run `ji init` to create one, or cd into an existing jj repo.\n(jj stderr: {})",
            stderr_str.trim()
        )
    } else {
        anyhow::Error::new(JjCommandError::new(args, stderr))
    }
}

/// Run a jj subprocess without a version check. Used by:
/// - the bootstrap path (`workspace_root_by_name`) so shell-integration
///   commands like `ji config shell install` don't require a working jj.
/// - the version check itself (`jj_version()`), to avoid recursion.
///
/// **stdout encoding invariant:** parsed as UTF-8 because jj structured
/// templates guarantee it. Callers that need to handle commands which may
/// emit arbitrary filenames (e.g. non-UTF-8 OS paths on platforms that
/// allow them) must instead use `run_jj_output`, which returns the raw
/// `Output`, and parse stdout as `OsStr` / `&[u8]` directly.
fn run_jj_raw(cmd: Command, args: &[&str]) -> Result<String> {
    Ok(run_jj_raw_untrimmed(cmd, args, LogPolicy::Logged)?
        .trim()
        .to_string())
}

/// Whether a raw jj call is recorded by `subprocess_log`.
///
/// Repository discovery is `Unlogged`. `JI_LOG=1` cannot record discovery: the
/// log lives in the current workspace's `.ji`, and which directory that is is
/// what discovery answers. Recording it under `JI_LOG=<path>` alone would make
/// the two modes capture different call sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogPolicy {
    Logged,
    Unlogged,
}

/// `run_jj_raw` without the trim, for output whose surrounding whitespace is
/// data. The only such reader is `workspace_root_by_name`: `jj workspace root`
/// writes raw path bytes plus exactly one newline
/// (jj 0.48.0, `cli/src/commands/workspace/root.rs:78-80`), so a root
/// ending in a space, `\r` or `\n` is mangled by `trim`, `trim_end` and
/// `lines().next()` alike; each eats a different subset.
fn run_jj_raw_untrimmed(mut cmd: Command, args: &[&str], log: LogPolicy) -> Result<String> {
    let start = Instant::now();
    // Read before the spawn: `output()` borrows `cmd` mutably, so the closure
    // cannot ask it afterwards.
    let cwd = cmd.get_current_dir().map(Path::to_path_buf);
    let output = cmd
        .args(args)
        .output()
        .map_err(|e| classify_jj_spawn_failure(e, args, cwd.as_deref()))?;
    if log == LogPolicy::Logged {
        crate::subprocess_log::log_subprocess(&args.join(" "), start.elapsed());
    }
    if !output.status.success() {
        return Err(classify_jj_nonzero(args, &output.stderr));
    }
    String::from_utf8(output.stdout).context("invalid utf-8")
}

pub(crate) fn run_jj_inner(env: &JjEnv, cmd: Command, args: &[&str]) -> Result<String> {
    check_min_jj_version_once(env, cmd.get_current_dir())?;
    run_jj_raw(cmd, args)
}

/// Every ignore-WC mutation except explicit export reaches this dispatch point.
/// Builders and caller-specific safety checks must succeed first. Keep the flag
/// even on failure: a failing subprocess may already have changed repository state.
fn dispatch_jj_mutation(
    ctx: &RepoContext,
    mut cmd: Command,
    args: &[&str],
) -> Result<std::process::Output> {
    check_min_jj_version_once(ctx.env(), cmd.get_current_dir())?;
    cmd.args(args);
    let cwd = cmd.get_current_dir().map(Path::to_path_buf);
    let start = Instant::now();
    ctx.mark_iwc_mutation_dispatched();
    let output = cmd
        .output()
        .map_err(|e| classify_jj_spawn_failure(e, args, cwd.as_deref()))?;
    crate::subprocess_log::log_subprocess(&args.join(" "), start.elapsed());
    if !output.status.success() {
        return Err(classify_jj_nonzero(args, &output.stderr));
    }
    Ok(output)
}

fn run_jj_mutation(ctx: &RepoContext, cmd: Command, args: &[&str]) -> Result<String> {
    let output = dispatch_jj_mutation(ctx, cmd, args)?;
    Ok(String::from_utf8(output.stdout)
        .context("invalid utf-8")?
        .trim()
        .to_string())
}

fn run_jj_mutation_warning_lines(
    ctx: &RepoContext,
    cmd: Command,
    args: &[&str],
) -> Result<Vec<String>> {
    let output = dispatch_jj_mutation(ctx, cmd, args)?;
    Ok(String::from_utf8_lossy(&output.stderr)
        .split_terminator('\n')
        .map(str::to_string)
        .collect())
}

/// Run a bootstrap jj command (`--ignore-working-copy`, no `-R`, no version
/// check) under a wall-clock timeout, for per-keystroke shell completion.
///
/// Snapshot policy: bucket 1 (reads recorded state): `cmd` must come from
/// `jj_cmd_bootstrap(..)` so `--ignore-working-copy` is present.
///
/// Polls the child's exit against the deadline, so the prompt can't freeze even
/// if jj closes stdout but never exits, which waiting on `.output()` or on the
/// reader's EOF would allow. stderr is discarded; stdout drains on a reader
/// thread so a full pipe can't deadlock the child. On timeout the child is
/// killed, reaped, and the reader detached. Returns the trimmed stdout, or an
/// error (timeout, spawn failure, nonzero exit) the caller turns into an empty
/// candidate list. Call sites pass `--no-pager` so no pager grandchild lingers
/// on the stdout pipe.
fn run_jj_bootstrap_timeout(mut cmd: Command, args: &[&str], timeout: Duration) -> Result<String> {
    use std::io::Read as _;
    let start = Instant::now();
    let cwd = cmd.get_current_dir().map(Path::to_path_buf);
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| classify_jj_spawn_failure(e, args, cwd.as_deref()))?;

    let mut stdout = child.stdout.take().expect("stdout was piped");
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("ji-jj-stdout".to_string())
        .spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
    let reader = match spawned {
        Ok(reader) => reader,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow::Error::new(e).context("spawning the jj completion stdout reader"));
        }
    };

    // Poll for exit against the deadline; kill if it overruns.
    let deadline = start + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait(); // reap (SIGKILL is uninterruptible)
                    drop(reader); // detach; never block on a grandchild-held pipe
                    anyhow::bail!("jj completion query timed out after {timeout:?}");
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(reader);
                return Err(anyhow::Error::new(e).context("waiting on jj completion query"));
            }
        }
    };
    // Exited in time. Take the drained stdout, but don't block forever if
    // something still holds the pipe open.
    let bytes = match rx.recv_timeout(Duration::from_secs(1)) {
        Ok(buf) => {
            let _ = reader.join(); // reader has sent, so join returns immediately
            buf
        }
        Err(_) => Vec::new(),
    };
    // Nonzero exit = a failed query (e.g. not in a repo); don't parse the
    // partial output it left behind.
    if !status.success() {
        anyhow::bail!("jj completion query exited unsuccessfully ({status})");
    }
    crate::subprocess_log::log_subprocess(&args.join(" "), start.elapsed());
    Ok(String::from_utf8(bytes)
        .context("invalid utf-8")?
        .trim()
        .to_string())
}

/// Run a `Command`, log the invocation if logging is enabled, and return the
/// raw `Output`. For call sites that bypass `run_jj_inner`.
///
/// Performs the same one-shot version check as `run_jj_inner`, but reports
/// a failed version check as an `io::Error` so the existing `io::Result`
/// signature is preserved.
pub(crate) fn run_jj_output(
    env: &JjEnv,
    cmd: &mut Command,
    label: &str,
) -> io::Result<std::process::Output> {
    if let Err(e) = check_min_jj_version_once(env, cmd.get_current_dir()) {
        return Err(io::Error::other(e.to_string()));
    }
    let start = Instant::now();
    let cwd = cmd.get_current_dir().map(Path::to_path_buf);
    let result = cmd.output().map_err(|e| {
        let kind = e.kind();
        let friendly = classify_jj_spawn_failure(e, &[label], cwd.as_deref()).to_string();
        io::Error::new(kind, friendly)
    });
    crate::subprocess_log::log_subprocess(label, start.elapsed());
    result
}

// ---------------------------------------------------------------------------
// jj version detection
// ---------------------------------------------------------------------------

static JJ_VERSION: OnceLock<Result<semver::Version, String>> = OnceLock::new();
static VERSION_CHECK_DONE: OnceLock<Result<(), String>> = OnceLock::new();

/// Parse `jj --version` output (format: "jj 0.48.0").
fn parse_jj_version_output(stdout: &str) -> Result<semver::Version> {
    let version_str = stdout
        .trim()
        .strip_prefix("jj ")
        .with_context(|| format!("unexpected `jj --version` output: {stdout:?}"))?;
    semver::Version::parse(version_str)
        .with_context(|| format!("could not parse jj version: {version_str:?}"))
}

/// Cached `jj --version` result. Skips the version check itself to avoid
/// recursion. Failure is cached as a String (Version is not Clone-friendly
/// across an Err alternative; storing String makes this OnceLock-safe).
fn jj_version(env: &JjEnv, cwd: Option<&Path>) -> Result<semver::Version> {
    JJ_VERSION
        .get_or_init(|| {
            run_jj_raw(version_command(env, cwd), &["--version"])
                .and_then(|out| parse_jj_version_output(&out))
                .map_err(|e| format!("{e:#}"))
        })
        .clone()
        .map_err(anyhow::Error::msg)
}

/// `jj --version` in `cwd`, the directory of the command the check gates.
///
/// Which jj a bare `jj` names can depend on the working directory: a relative
/// `PATH` entry resolves against it, and version-manager shims select a version
/// from it. Running the probe where the gated command runs makes both resolve
/// the same jj. It also keeps a test's probe inside its fixture: jj loads the
/// repository at its working directory even for `--version` (see
/// [`JjEnv::Exact`]'s `neutral_dir`). Left at the process cwd, an
/// inherited-environment test would run it inside this checkout under the
/// suite's jailed config store, and jj would rewrite the real repository's
/// `config-id`.
fn version_command(env: &JjEnv, cwd: Option<&Path>) -> Command {
    let mut cmd = Command::new("jj");
    env.apply(&mut cmd);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    cmd
}

/// One-shot check that the installed jj is >= `MIN_JJ_VERSION`. Cached so
/// it only fires once per process. Returns Ok on every subsequent call.
///
/// `env` and `cwd` reach the probe only on the first call, since the result is
/// cached process-wide. In production every gated command runs under one
/// environment, in the repository root or one of its workspaces, so the first
/// call's directory stands for the rest; they differ only where those
/// directories select different jj versions. It is also why the probe must not
/// be the place a test proves the boundary holds.
fn check_min_jj_version_once(env: &JjEnv, cwd: Option<&Path>) -> Result<()> {
    VERSION_CHECK_DONE
        .get_or_init(|| {
            let installed = jj_version(env, cwd).map_err(|e| format!("{e:#}"))?;
            let min = semver::Version::parse(MIN_JJ_VERSION)
                .expect("MIN_JJ_VERSION is a valid semver constant");
            if installed < min {
                Err(format!(
                    "installed jj {installed} is older than required {MIN_JJ_VERSION}. Upgrade jj — see {JJ_INSTALL_URL}"
                ))
            } else {
                Ok(())
            }
        })
        .clone()
        .map_err(anyhow::Error::msg)
}

// ---------------------------------------------------------------------------
// Graph / log
// ---------------------------------------------------------------------------

/// A single validated id under the per-render marker key. The dynamic field
/// name requires a map visitor; extra and duplicate fields are both rejected.
struct GraphMarker {
    change_id: String,
}

impl<'de> Deserialize<'de> for GraphMarker {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MarkerVisitor;
        impl<'de> serde::de::Visitor<'de> for MarkerVisitor {
            type Value = GraphMarker;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("one graph marker field containing a full change id")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                use serde::de::Error as _;
                #[derive(Deserialize)]
                struct Id(#[serde(deserialize_with = "jj_json::change_id")] String);
                let (_, id) = map
                    .next_entry::<String, Id>()?
                    .ok_or_else(|| M::Error::custom("missing graph marker field"))?;
                if map.next_key::<serde::de::IgnoredAny>()?.is_some() {
                    return Err(M::Error::custom("unexpected additional graph marker field"));
                }
                Ok(GraphMarker { change_id: id.0 })
            }
        }
        deserializer.deserialize_map(MarkerVisitor)
    }
}

fn graph_marker_template(marker_key: &str) -> String {
    format!(r#"json({{"{marker_key}" => change_id}})"#)
}

/// Strip each node's marker and assign its continuation and connector lines to it,
/// so connectors below a node select that node. Any corrupt marker clears
/// the entire mapping, while the graph text remains available for display.
/// Only this render's unpredictable key is a marker; look-alikes are user text.
fn parse_graph_markers(graph: &str, marker_key: &str) -> (String, Vec<Option<String>>) {
    let prefix = format!(r#"{{"{marker_key}""#);
    let mut display = String::with_capacity(graph.len());
    let mut heads = Vec::new();
    let mut current = None;
    let mut malformed = false;
    for line in graph.split_inclusive('\n') {
        if let Some(start) = line.find(&prefix) {
            let mut stream =
                serde_json::Deserializer::from_str(&line[start..]).into_iter::<GraphMarker>();
            match stream.next() {
                Some(Ok(marker)) => {
                    current = Some(marker.change_id);
                    display.push_str(&line[..start]);
                    display.push_str(&line[start + stream.byte_offset()..]);
                }
                _ => {
                    malformed = true;
                    display.push_str(line);
                }
            }
        } else {
            display.push_str(line);
        }
        heads.push(current.clone());
    }
    if malformed {
        heads.fill(None);
    }
    (display, heads)
}

/// One ANSI render supplies both display text and the per-line change id map.
/// Extra arguments include the operation selected by the operation-log pane.
fn log_graph_with_heads_inner(
    ctx: &RepoContext,
    log_template: Option<&str>,
    extra_args: &[&str],
) -> Result<(String, Vec<Option<String>>)> {
    let display_template = match log_template {
        Some(template) => template,
        None => ctx.cached_log_template()?,
    };
    // RandomState is OS-keyed. A fresh 64-bit nonce makes marker-shaped
    // descriptions ordinary text, even when they name another real revision.
    let marker_key = format!("ji_{:016x}", RandomState::new().hash_one("graph marker"));
    let marker = graph_marker_template(&marker_key);
    let template = if display_template.trim().is_empty() {
        // An empty top-level template is valid, but empty parentheses are not.
        marker
    } else {
        format!("{marker} ++ ({display_template})")
    };
    // ANSI is the payload. Disabling jj's wrapping keeps transport markers
    // intact and lets the pane alone control the visible width.
    let mut command = jj_cmd(ctx, OutputMode::Graph)?;
    command.args(extra_args);
    command.args(["log", "--template", &template]);
    let output = run_jj_output(ctx.env(), &mut command, "log (graph, --color always)")
        .context("failed to run jj log (graph)")?;
    if !output.status.success() {
        anyhow::bail!("jj log failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    let graph = String::from_utf8(output.stdout).context("invalid utf-8")?;
    let (display, mut heads) = parse_graph_markers(&graph, &marker_key);
    // The render runs under the user's config, so a user alias can make a
    // marker name another real revision. Keep only mappings the cross-check
    // confirms; if it fails, map nothing.
    match graph_change_ids(ctx, extra_args) {
        Ok(shown) => {
            for head in &mut heads {
                if head.as_ref().is_some_and(|id| !shown.contains(id)) {
                    *head = None;
                }
            }
        }
        Err(_) => heads.fill(None),
    }
    Ok((display, heads))
}

/// The change ids the graph's own `jj log` shows, for cross-checking its
/// marker mapping.
///
/// Under the user's config and with no `--revision`, so it is the same
/// command as the render (`revsets.log`, any `--when.commands` scope, the
/// user's revset aliases) and selects exactly the shown set. Its template
/// shares nothing aliasable with the marker: the marker is bare `change_id`
/// inside `json()`, this is `self.change_id()` as plain lines, each validated.
/// One alias can therefore corrupt only one side, and a disagreement drops the
/// mapping; corrupting this side can only drop correct rows, never select a
/// wrong one.
fn graph_change_ids(ctx: &RepoContext, extra_args: &[&str]) -> Result<HashSet<String>> {
    let mut command = jj_cmd(ctx, OutputMode::Machine)?;
    command.args(extra_args);
    let out = run_jj_inner(
        ctx.env(),
        command,
        &["log", "--no-graph", "--template", GRAPH_CHECK_TEMPLATE],
    )?;
    out.lines()
        .map(|line| {
            anyhow::ensure!(is_change_id(line), "graph check: not a change id: {line:?}");
            Ok(line.to_owned())
        })
        .collect()
}

/// [`graph_change_ids`]'s template; see there for why it is not JSON.
const GRAPH_CHECK_TEMPLATE: &str = r#"self.change_id() ++ "\n""#;

/// Fetch `jj log` with ANSI colors and a per-line `change_id` map.
pub fn log_graph_with_heads(
    ctx: &RepoContext,
    log_template: Option<&str>,
) -> Result<(String, Vec<Option<String>>)> {
    log_graph_with_heads_inner(ctx, log_template, &[])
}

/// Fetch `jj log` at a specific operation, with ANSI colors and a per-line `change_id` map.
pub fn log_graph_at_operation(
    ctx: &RepoContext,
    op_id: &OpHeadId,
    log_template: Option<&str>,
) -> Result<(String, Vec<Option<String>>)> {
    let at_op = format!("--at-operation={op_id}");
    log_graph_with_heads_inner(ctx, log_template, &[&at_op])
}

// ---------------------------------------------------------------------------
// Operation heads
// ---------------------------------------------------------------------------

/// The number of hex digits in a jj operation id.
///
/// jj hashes operations with BLAKE2b-512 (jj 0.48.0, `core/src/content_hash.rs:24-29`)
/// (jj 0.48.0, `simple-stores/src/simple_op_store.rs:208-210`).
/// `jj op log --template id` renders the digest as 128 hex characters
/// (jj 0.48.0, `cli/src/operation_templater.rs:293-296`), and the file name under
/// `.jj/repo/op_heads/heads` is byte-for-byte that same id
/// (jj 0.48.0, `simple-stores/src/simple_op_heads_store.rs:82-84`).
const OP_ID_HEX_LEN: usize = 128;

/// One syntactically valid operation id.
///
/// The field is private and the only constructor validates. Privacy alone is
/// not enough: `ActionRecord`'s ids and `PersistedHistory::last_op_head` are
/// deserialized from disk (`src/action_history.rs`), so serde would be a second
/// construction boundary. This type therefore derives no `Deserialize`, and the
/// history converts through [`Self::parse_any_case`] at its load boundary.
/// Filesystem entry names are the third boundary, validated by
/// [`read_op_heads`] through [`canonical_op_id_name`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OpHeadId(String);

impl OpHeadId {
    /// Exactly [`OP_ID_HEX_LEN`] lowercase hex digits: the *canonical* form,
    /// which jj itself writes and resolves: `id.hex()` encodes through
    /// `FORWARD_HEX_CHARS` (jj 0.48.0, `core/src/hex_util.rs:17`)
    /// (jj 0.48.0, `core/src/hex_util.rs:84-87`).
    ///
    /// Narrower than jj's decoder, which takes either case and any even length
    /// (jj 0.48.0, `core/src/hex_util.rs:20-27`)
    /// (jj 0.48.0, `core/src/hex_util.rs:59-65`). The narrowness belongs to the type, not to what ji
    /// accepts from outside. Each boundary that receives a spelling ji did not
    /// produce converts first ([`canonical_op_id_name`] for op-head file names,
    /// [`Self::parse_any_case`] for persisted ids), so ji does not refuse
    /// repositories and histories jj reads without complaint.
    pub fn parse(s: &str) -> Result<Self> {
        if s.len() != OP_ID_HEX_LEN {
            anyhow::bail!(
                "not an operation id: expected {OP_ID_HEX_LEN} hex digits, found {} in {s:?}",
                s.len()
            );
        }
        if let Some(bad) = s
            .chars()
            .find(|c| !c.is_ascii_digit() && !('a'..='f').contains(c))
        {
            anyhow::bail!("not an operation id: {bad:?} is not a lowercase hex digit in {s:?}");
        }
        Ok(Self(s.to_string()))
    }

    /// Parse a spelling that may have arrived in either case, as jj's own
    /// decoder accepts.
    ///
    /// For values crossing a boundary ji does not control, such as the action
    /// history: earlier ji versions persisted the op-head *file name* verbatim,
    /// so a repository with an uppercase head can leave uppercase ids in
    /// `action-history.json`, and parsing those strictly would silently empty
    /// the user's undo stack.
    pub fn parse_any_case(s: &str) -> Result<Self> {
        Self::parse(&s.to_ascii_lowercase())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OpHeadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The repository's operation heads: sorted, and possibly empty, singular or
/// divergent. Read failures are reported separately, as `Err`, so they cannot
/// be mistaken for any head set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpHeads(Vec<OpHeadId>);

impl OpHeads {
    /// Sort into the canonical order. **The only constructor.**
    ///
    /// `OpHeads` is compared with `PartialEq`, so a `Vec` in `read_dir` order
    /// would make two polls of an unchanged repository compare unequal whenever
    /// the directory enumeration reordered. The sort lives here, on a
    /// caller-supplied vector, so a test can falsify it without depending on
    /// the order a filesystem returns (APFS returns these entries sorted).
    ///
    /// Duplicates collapse, because jj collapses them. `get_op_heads` returns
    /// both entries when two file names decode to one id, which a
    /// case-sensitive volume makes possible, but `resolve_op_heads` passes the
    /// per-id `Operation`s through `dag_walk_async::heads`, whose `HashSet`
    /// de-duplicates on `Operation`'s id-only `Hash`/`Eq`
    /// (jj 0.48.0, `core/src/op_heads_store.rs:143-163`)
    /// (jj 0.48.0, `core/src/dag_walk_async.rs:481-492`)
    /// (jj 0.48.0, `core/src/operation.rs:54-78`). jj then returns the single head without
    /// creating a merge operation, so keeping the duplicate would make ji
    /// report divergence for a repository jj loads normally.
    ///
    /// This does not decide whether several ids are divergent. jj also
    /// eliminates an op head that is an *ancestor* of another, and only the
    /// operation graph distinguishes that from real divergence, so this type
    /// reports the marker set and [`require_single_op_head`] asks jj when there
    /// is more than one. This reader runs in the TUI's poll loop, which must not
    /// spawn a subprocess and only has to notice movement.
    fn sorted(mut ids: Vec<OpHeadId>) -> Self {
        ids.sort_unstable();
        ids.dedup();
        Self(ids)
    }

    /// Build a head set directly, for tests that need a *value* rather than a
    /// repository. The poll-decision test is the one that does, since the
    /// decision it pins is pure.
    #[cfg(test)]
    pub(crate) fn sorted_for_test(ids: Vec<OpHeadId>) -> Self {
        Self::sorted(ids)
    }

    pub fn as_slice(&self) -> &[OpHeadId] {
        &self.0
    }

    /// The single head, or `None` for zero or several.
    pub fn single(&self) -> Option<&OpHeadId> {
        match self.0.as_slice() {
            [only] => Some(only),
            _ => None,
        }
    }

    pub fn is_divergent(&self) -> bool {
        self.0.len() > 1
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The canonical spelling of an op-head file name jj would decode, or `None`
/// for one jj would ignore.
///
/// Two facts from jj's own source decide this, and getting either wrong makes
/// ji disagree with jj about what the repository's state is:
///
/// - What jj accepts: `decode_hex_inner`
///   (jj 0.48.0, `core/src/hex_util.rs:59-65`) takes any even-length string of
///   ASCII hex digits, and `forward_hex_value`
///   (jj 0.48.0, `core/src/hex_util.rs:20-27`) accepts either case.
///   A name outside that is ignored by the store, so ji ignores it too. The
///   realistic instance is a `.DS_Store` dropped there by Finder, which must
///   not block every sync/close/transfer.
/// - What jj does with it: the decoded bytes become an `OperationId`, and
///   the operation object is then located at `operations_dir().join(id.hex())`
///   (jj 0.48.0, `simple-stores/src/simple_op_store.rs:172-180`), where `hex()` encodes through
///   `FORWARD_HEX_CHARS = b"0123456789abcdef"` (jj 0.48.0, `core/src/hex_util.rs:17`)
///   (jj 0.48.0, `core/src/hex_util.rs:84-87`), which is
///   always lowercase. So an uppercase head file names the *same* operation as
///   its lowercase spelling and jj loads it without complaint.
///
/// Lowercasing therefore matches jj's own reading; refusing an uppercase name
/// would make ji decline a repository jj considers healthy.
///
/// What remains an error is a name jj would decode into a *different* id than
/// any ji can use: an even-length hex string that is not [`OP_ID_HEX_LEN`]
/// digits, such as `abcd`. Skipping one of those would leave ji seeing fewer
/// heads than jj, so [`read_op_heads`] refuses instead.
fn canonical_op_id_name(name: &str) -> Option<String> {
    let decodable = !name.is_empty()
        && name.len().is_multiple_of(2)
        && name.bytes().all(|b| b.is_ascii_hexdigit());
    decodable.then(|| name.to_ascii_lowercase())
}

/// Read the repository's operation heads.
///
/// **Every failure propagates**, so an I/O error is never read as repository
/// state. Collapsed to an empty value, two failed reads would compare equal and
/// report the repository as unchanged.
///
/// The heads live under the context's resolved repository directory, not
/// `ctx.root()/.jj/repo`: for a linked workspace that path is a regular pointer
/// *file*, so the naive join is wrong wherever the anchor is not the
/// repo-holding workspace. [`RepoContext::repo_dir`] proves the identity before
/// the directory is opened, and each advance of the iterator is proved again,
/// because opening a directory and reading the next batch of its entries are
/// separate filesystem operations.
///
/// **The rule is "see exactly what jj sees, or refuse".** Entry handling
/// therefore follows `SimpleOpHeadsStore::get_op_heads`
/// (jj 0.48.0, `simple-stores/src/simple_op_heads_store.rs:140-164`):
///
/// - strict UTF-8, like jj's `to_str().ok_or_else(..)`. An op id is hex, so a
///   lossy conversion could only mask corruption;
/// - a name jj would not decode is skipped, because jj skips it;
/// - a name jj would decode is taken, in jj's own canonical lowercase spelling
///   (see [`canonical_op_id_name`]), whatever kind of directory entry it is.
///   jj reads the name and never stats the entry, so a symlink or a directory
///   with a valid id for a name is a head as far as jj is concerned;
/// - a name jj would decode into an id ji cannot use (an even-length hex string
///   that is not [`OP_ID_HEX_LEN`] digits) is an error, because skipping it
///   would leave ji seeing fewer heads than jj.
///
/// An empty result is returned rather than raised. jj calls it corruption at
/// this layer, but ji has a caller, the TUI's outer poll, that legitimately
/// wants to observe it, and [`require_single_op_head`] is where it becomes an error.
pub fn read_op_heads(ctx: &RepoContext) -> Result<OpHeads> {
    let heads_dir = ctx.repo_dir()?.join("op_heads/heads");
    let mut entries = std::fs::read_dir(&heads_dir)
        .with_context(|| format!("failed to read operation heads at {}", heads_dir.display()))?;
    let mut ids = Vec::new();
    loop {
        // Advancing the iterator reads the directory, so it takes its own proof.
        ctx.ensure_current()?;
        let Some(entry) = entries.next() else {
            break;
        };
        let entry = entry
            .with_context(|| format!("failed to read an entry under {}", heads_dir.display()))?;
        let raw = entry.file_name();
        let Some(name) = raw.to_str() else {
            // Debug, not the lossy `OsStr::display` clippy prefers: the message
            // is about the non-UTF-8 bytes, so it must show them as they are.
            // jj reports it the same way (jj 0.48.0, `simple-stores/src/simple_op_heads_store.rs:148-152`).
            #[allow(clippy::unnecessary_debug_formatting)]
            let shown = format!("{raw:?}");
            anyhow::bail!(
                "non-UTF-8 operation head file name {shown} under {}",
                heads_dir.display()
            );
        };
        let Some(canonical) = canonical_op_id_name(name) else {
            continue;
        };
        ids.push(OpHeadId::parse(&canonical).with_context(|| {
            format!(
                "jj would read {name:?} under {} as an operation head but ji cannot, so the two \
                 would disagree about the repository's state",
                heads_dir.display()
            )
        })?);
    }
    Ok(OpHeads::sorted(ids))
}

/// The freshness primitive's precondition, made explicit at the type level.
///
/// The directory answers it in the common case: one marker, no subprocess.
///
/// With several markers, ji asks jj to resolve them rather than refusing. Two
/// states look identical in the directory: markers that are
/// genuinely divergent, which jj merges into a new operation, and a marker
/// that is merely an *ancestor* of another, which jj eliminates without merging
/// (jj 0.48.0, `core/src/op_heads_store.rs:143-175`). Only the operation graph
/// tells them apart.
///
/// Refusing would not be safe. jj leaves an ancestor marker behind whenever a
/// removal does not complete: `remove_op_head` swallows `NotFound` with the
/// comment "we'll probably end up with two current heads. We'll detect that
/// next time we load the view" (jj 0.48.0, `simple-stores/src/simple_op_heads_store.rs:87-101`).
/// jj heals it on the next command: `resolve_op_heads` removes ancestor markers
/// and returns the surviving operation (jj 0.48.0, `core/src/op_heads_store.rs:143-163`).
/// A ji that refused before running any jj command would
/// never reach that healing call, and an interrupted jj would lock ji out until
/// the user ran jj by hand.
///
/// Zero markers stays an error: jj calls that corruption at this layer, and
/// there is nothing for it to resolve.
pub fn require_single_op_head(ctx: &RepoContext) -> Result<OpHeadId> {
    let heads = read_op_heads(ctx)?;
    match heads.as_slice() {
        [only] => Ok(only.clone()),
        [] => {
            anyhow::bail!("this repository reports no operation head; jj considers that corruption")
        }
        several => {
            let n = several.len();
            resolved_op_head(ctx).with_context(|| {
                format!(
                    "this repository has {n} operation head markers and jj could not resolve them"
                )
            })
        }
    }
}

/// The operation jj itself is at: its resolution of the head markers.
///
/// Reads recorded state (ignore-WC, taxonomy variant 1), but has side effects
/// on the *repository*, because resolving is what jj does on every command: it
/// removes eliminated ancestor markers and, for genuine divergence, writes the
/// merge operation, rebasing descendant commit objects where the concurrent
/// operations rewrote commits. That is jj's ordinary operation reconciliation,
/// kept away from the working copy by `--ignore-working-copy`; the user's next
/// jj command would do the same, and triggering it is the healing this exists
/// for.
///
/// **No `--at-op=@`.** An explicit `@` resolves through `resolve_op_for_load`,
/// whose callback is `Err(MultipleOperations)`
/// (jj 0.48.0, `lib/src/op_walk.rs:87-104`), so it errors on divergence instead of
/// resolving it. Ancestors would still heal, because `resolve_op_heads`
/// eliminates those before reaching the callback
/// (jj 0.48.0, `core/src/op_heads_store.rs:143-169`). With sibling operations,
/// `--at-op=@` reports `The "@" expression resolved to more than one operation`
/// (jj 0.48.0, `lib/src/op_walk.rs:64-70`); without it, jj reports
/// `Concurrent modification detected, resolving automatically`
/// (jj 0.48.0, `cli/src/cli_util.rs:859-883`) and leaves one marker
/// (jj 0.48.0, `core/src/op_heads_store.rs:168-175`).
fn resolved_op_head(ctx: &RepoContext) -> Result<OpHeadId> {
    let output = run_jj_read(
        ctx,
        &[
            "op",
            "log",
            "--no-graph",
            "--limit",
            "1",
            "--template",
            OP_ID_TEMPLATE,
        ],
    )?;
    let record: OpIdRecord = jj_json::json_line(&output, "resolved operation head")?;
    OpHeadId::parse(&record.id).context("jj did not name a usable operation for this repository")
}

// ---------------------------------------------------------------------------
// Operation log
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpIdRecord {
    #[serde(deserialize_with = "jj_json::op_id")]
    id: String,
}

const OP_ID_TEMPLATE: &str = r#"json({"id" => id}) ++ "\n""#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpScanRecord {
    #[serde(deserialize_with = "jj_json::op_id")]
    id: String,
    snapshot: bool,
    description: String,
}

const OP_SCAN_TEMPLATE: &str = r#"json({"id" => id, "snapshot" => self.snapshot(), "description" => self.description()}) ++ "\n""#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpLogRecord {
    #[serde(deserialize_with = "jj_json::op_id")]
    id: String,
    description: String,
    snapshot: bool,
    current: bool,
    attributes: String,
    time: String,
}

const OP_LOG_TEMPLATE: &str = r#"json({"id" => id, "description" => description.first_line(), "snapshot" => self.snapshot(), "current" => self.current_operation(), "attributes" => attributes, "time" => self.time().start().local().format("%H:%M")}) ++ "\n""#;

/// A bounded graph is enough to identify the stale snapshot in ordinary use;
/// an update racing a longer history must report uncertainty instead.
const STALE_SNAPSHOT_OP_LIMIT: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StaleSnapshotRecord {
    #[serde(deserialize_with = "jj_json::op_id")]
    id: String,
    #[serde(deserialize_with = "jj_json::op_ids")]
    parents: Vec<String>,
    snapshot: bool,
    workspace: String,
    description: String,
}

// workspace_name() renders a symbol; an operation without metadata renders "".
const STALE_SNAPSHOT_TEMPLATE: &str = r#"json({"id" => id, "parents" => parents.map(|op| op.id()), "snapshot" => self.snapshot(), "workspace" => self.workspace_name(), "description" => description}) ++ "\n""#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitIdRecord {
    #[serde(deserialize_with = "jj_json::commit_id")]
    commit_id: String,
}

const TMPL_COMMIT_ID: &str = r#"json({"commit_id" => commit_id}) ++ "\n""#;

#[derive(Debug, PartialEq, Eq)]
struct StaleSnapshotOperation {
    id: OpHeadId,
    parents: Vec<OpHeadId>,
    snapshot: bool,
    workspace_symbol: String,
    description: String,
}

#[derive(Debug, PartialEq, Eq)]
enum StaleSnapshot {
    Operation(OpHeadId),
    Nothing,
    Unknown,
}

/// What jj preserved while successfully updating a stale working copy.
#[derive(Debug, PartialEq, Eq)]
pub enum StalePreservation {
    Preserved(String),
    Nothing,
    Unknown,
}

fn parse_stale_snapshot_log(output: &str) -> Result<Vec<StaleSnapshotOperation>> {
    let records: Vec<StaleSnapshotRecord> =
        jj_json::json_lines(output, "stale snapshot operation log")?;
    let mut ops = Vec::new();
    let mut seen = HashSet::new();
    for record in records {
        let id = OpHeadId::parse(&record.id)?;
        anyhow::ensure!(
            seen.insert(id.clone()),
            "duplicate stale snapshot operation {id}"
        );
        ops.push(StaleSnapshotOperation {
            id,
            parents: record
                .parents
                .iter()
                .map(|id| OpHeadId::parse(id))
                .collect::<Result<_>>()?,
            snapshot: record.snapshot,
            workspace_symbol: record.workspace,
            description: record.description,
        });
    }
    anyhow::ensure!(!ops.is_empty(), "stale snapshot operation log is empty");
    Ok(ops)
}

fn stale_snapshot_log(ctx: &RepoContext, head: &OpHeadId) -> Result<Vec<StaleSnapshotOperation>> {
    let output = run_jj_raw_untrimmed(
        jj_read_cmd(ctx, OutputMode::Machine)?,
        &[
            "op",
            "log",
            "--at-operation",
            head.as_str(),
            "--no-graph",
            "--limit",
            &STALE_SNAPSHOT_OP_LIMIT.to_string(),
            "--template",
            STALE_SNAPSHOT_TEMPLATE,
        ],
        LogPolicy::Logged,
    )
    .context("failed to read recent operations")?;
    parse_stale_snapshot_log(&output)
}

fn operation_ancestors<'a>(
    ops: &HashMap<&'a OpHeadId, &'a StaleSnapshotOperation>,
    head: &'a OpHeadId,
) -> HashSet<&'a OpHeadId> {
    let mut visited = HashSet::new();
    let mut pending = vec![head];
    while let Some(id) = pending.pop() {
        if let Some(op) = ops.get(id)
            && visited.insert(id)
        {
            pending.extend(&op.parents);
        }
    }
    visited
}

/// An operation that ran after some base operation.
pub struct LaterOperation {
    pub id: OpHeadId,
    pub parents: Vec<OpHeadId>,
    /// It does not descend from the base: it started from an earlier operation,
    /// so its view does not show the base's changes.
    pub forked: bool,
}

/// The operations since `base`, newest first. `base` itself is not included.
///
/// Fails if `base` is not among the last [`STALE_SNAPSHOT_OP_LIMIT`]
/// operations: an incomplete answer would read as "nothing else happened".
pub fn operations_since(ctx: &RepoContext, base: &OpHeadId) -> Result<Vec<LaterOperation>> {
    let head = require_single_op_head(ctx)?;
    let ops = stale_snapshot_log(ctx, &head)?;
    let by_id: HashMap<&OpHeadId, &StaleSnapshotOperation> =
        ops.iter().map(|op| (&op.id, op)).collect();
    anyhow::ensure!(
        by_id.contains_key(base),
        "more than {STALE_SNAPSHOT_OP_LIMIT} operations ran meanwhile, or the operation log no \
         longer contains {}",
        base.as_str()
    );
    let known = operation_ancestors(&by_id, base);
    let since = operation_ancestors(&by_id, &head);
    Ok(ops
        .iter()
        .filter(|op| since.contains(&op.id) && !known.contains(&op.id))
        .map(|op| LaterOperation {
            id: op.id.clone(),
            parents: op.parents.clone(),
            forked: !operation_ancestors(&by_id, &op.id).contains(base),
        })
        .collect())
}

/// Identify operations by ancestry, never by a change id shared with today's @.
fn identify_stale_snapshot(
    records: &[StaleSnapshotOperation],
    pre: &OpHeadId,
    head: &OpHeadId,
    workspace: &str,
) -> StaleSnapshot {
    let ops: HashMap<_, _> = records.iter().map(|op| (&op.id, op)).collect();
    let reachable = operation_ancestors(&ops, head);
    if !reachable.contains(pre) {
        return StaleSnapshot::Unknown;
    }
    let old = operation_ancestors(&ops, pre);
    let new: HashSet<_> = reachable.difference(&old).copied().collect();
    let recovery: Vec<_> = new
        .iter()
        .filter(|id| ops[*id].description == "recovery commit")
        .collect();
    if recovery.len() > 1 {
        return StaleSnapshot::Unknown;
    }
    let quoted_symbol = workspace_head_revset(workspace);
    let bare_symbol = format!("{workspace}@");
    let snapshots: Vec<_> = records
        .iter()
        .filter(|op| {
            let same_workspace = op.workspace_symbol == quoted_symbol
                || (!op.workspace_symbol.starts_with('"') && op.workspace_symbol == bare_symbol);
            new.contains(&op.id) && op.snapshot && same_workspace
        })
        .collect();
    let candidates: Vec<_> = snapshots
        .iter()
        .filter(|op| {
            // A stale working copy cannot be at pre. A snapshot on pre can only
            // describe activity after the update, even if the update was a no-op.
            if op.parents.contains(pre) {
                return false;
            }
            if let [recovery] = recovery[..] {
                // jj creates a "recovery commit" operation, attributed to the
                // recovered workspace but not a snapshot
                // (jj 0.48.0, `lib/src/workspace.rs:792-811`), and then snapshots the unchanged
                // disk on top of it (jj 0.48.0, `cli/src/cli_util.rs:2286-2292`);
                // that snapshot, not the empty recovery commit,
                // contains the unsnapshotted files. Later snapshots are excluded.
                // The recovery operation is found by its description, not its
                // workspace, so its attribution does not matter here.
                op.parents.as_slice() == std::slice::from_ref(*recovery)
            } else {
                !op.parents.iter().any(|parent| new.contains(parent))
            }
        })
        .collect();
    match candidates.as_slice() {
        [op] => StaleSnapshot::Operation(op.id.clone()),
        [] if recovery.is_empty() && snapshots.is_empty() => StaleSnapshot::Nothing,
        _ => StaleSnapshot::Unknown,
    }
}

pub(crate) fn parse_preserved_commit_id(output: &str) -> Result<String> {
    anyhow::ensure!(
        matches!(output.len(), 40 | 64)
            && output
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid preserved commit id: {output:?}"
    );
    Ok(output.to_owned())
}

/// Run only after update-stale succeeds. Any error here is uncertainty about
/// preservation, never a failed update. Pin reads so they cannot resolve a
/// concurrent operation fork while trying to explain the completed update.
pub fn preserved_stale_working_copy(
    ctx: &RepoContext,
    workspace: &str,
    pre: &OpHeadId,
) -> Result<StalePreservation> {
    let heads = read_op_heads(ctx)?;
    let head = heads
        .single()
        .context("operation heads diverged after update-stale")?;
    let ops = stale_snapshot_log(ctx, head)?;
    let snapshot = match identify_stale_snapshot(&ops, pre, head, workspace) {
        StaleSnapshot::Operation(op) => op,
        StaleSnapshot::Nothing => return Ok(StalePreservation::Nothing),
        StaleSnapshot::Unknown => return Ok(StalePreservation::Unknown),
    };
    let output = run_jj_raw_untrimmed(
        jj_read_cmd(ctx, OutputMode::Machine)?,
        &[
            "log",
            "--at-operation",
            snapshot.as_str(),
            "--revision",
            &workspace_head_revset(workspace),
            "--no-graph",
            "--template",
            TMPL_COMMIT_ID,
        ],
        LogPolicy::Logged,
    )
    .context("failed to read the preserved workspace commit")?;
    let commit =
        jj_json::json_line::<CommitIdRecord>(&output, "preserved workspace commit")?.commit_id;
    // Explicit ids extend all() to include hidden commits. The recorded visible
    // heads, and only their ancestors, prove the snapshot is still visible.
    let visible = run_jj_raw_untrimmed(
        jj_read_cmd(ctx, OutputMode::Machine)?,
        &[
            "log",
            "--at-operation",
            head.as_str(),
            "--revision",
            &format!("{commit} & ::visible_heads()"),
            "--no-graph",
            "--template",
            TMPL_COMMIT_ID,
        ],
        LogPolicy::Logged,
    )
    .context("failed to check preserved commit visibility")?;
    let visible: Option<CommitIdRecord> =
        jj_json::json_opt_line(&visible, "preserved commit visibility")?;
    if visible.is_none_or(|record| record.commit_id != commit) || read_op_heads(ctx)? != heads {
        return Ok(StalePreservation::Unknown);
    }
    Ok(StalePreservation::Preserved(commit))
}

/// Fetch the operation log, returning parsed `Operation` structs.
pub fn op_log(ctx: &RepoContext, limit: usize) -> Result<Vec<Operation>> {
    let limit_str = limit.to_string();
    let output = run_jj_read(
        ctx,
        &[
            "--at-op=@",
            "op",
            "log",
            "--no-graph",
            "--limit",
            &limit_str,
            "--template",
            OP_LOG_TEMPLATE,
        ],
    )?;
    parse_op_log_records(&output)
}

/// Decode every record before returning the pane's history. Metadata and
/// descriptions cannot inject records, and malformed fields fail closed.
fn parse_op_log_records(output: &str) -> Result<Vec<Operation>> {
    let records: Vec<OpLogRecord> = jj_json::json_lines(output, "operation log")?;
    anyhow::ensure!(
        !records.is_empty(),
        "operation log produced no records; every jj repository has at least one"
    );
    records
        .into_iter()
        .map(|record| {
            anyhow::ensure!(
                is_clock_time(&record.time),
                "operation log time {:?} is not HH:MM",
                record.time
            );
            Ok(Operation {
                id: OpHeadId::parse(&record.id)?,
                description: record.description,
                is_snapshot: record.snapshot,
                is_current: record.current,
                attributes: record.attributes,
                time: record.time,
            })
        })
        .collect()
}

/// `HH:MM`, two ASCII digits on each side of a colon.
fn is_clock_time(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 5 && b[2] == b':' && [0, 1, 3, 4].iter().all(|&i| b[i].is_ascii_digit())
}

/// Fetch the op-show output for a specific operation (changed commits, bookmarks, etc.).
pub fn op_show(ctx: &RepoContext, op_id: &OpHeadId) -> Result<String> {
    run_jj(ctx, &["--at-op=@", "op", "show", op_id.as_str()])
}

/// Restore the repository to a specific operation.
pub fn op_restore(ctx: &RepoContext, op_id: &OpHeadId) -> Result<String> {
    run_jj_inner(
        ctx.env(),
        jj_cmd_wc(ctx, OutputMode::Machine)?,
        &["op", "restore", op_id.as_str()],
    )
}

/// Return true if the head matches `expected_op_id` or only snapshots and
/// Git exports intervene. Any other operation or a missing baseline within
/// `limit` returns false. Allow room for every workspace's snapshot and export.
///
/// Only for the recheck after protection snapshots. History restores must
/// account for file edits and use [`only_git_exports_between`] instead.
pub fn only_routine_ops_since(
    ctx: &RepoContext,
    expected_op_id: &OpHeadId,
    limit: usize,
) -> Result<bool> {
    scan_routine_ops_at(ctx, expected_op_id, "--at-op=@", limit, OpScan::Protection)
}

/// Only Git exports can be crossed without asking before undo or redo.
/// Apply this both to the live head and to gaps between recorded actions.
pub(crate) fn only_git_exports_between(
    ctx: &RepoContext,
    start: &OpHeadId,
    end: &OpHeadId,
    limit: usize,
) -> Result<bool> {
    scan_routine_ops_at(
        ctx,
        start,
        &format!("--at-operation={end}"),
        limit,
        OpScan::History,
    )
}

enum OpScan {
    Protection,
    History,
}

fn scan_routine_ops_at(
    ctx: &RepoContext,
    expected_op_id: &OpHeadId,
    at: &str,
    limit: usize,
    purpose: OpScan,
) -> Result<bool> {
    let limit_str = limit.to_string();
    let output = run_jj_read(
        ctx,
        &[
            at,
            "op",
            "log",
            "--no-graph",
            "--limit",
            &limit_str,
            "--template",
            OP_SCAN_TEMPLATE,
        ],
    )?;
    scan_only_routine_ops(&output, expected_op_id, purpose)
}

/// Decode every record before deciding whether a restore crosses real work.
/// A malformed record after the expected id must fail closed as well.
fn scan_only_routine_ops(output: &str, expected_op_id: &OpHeadId, purpose: OpScan) -> Result<bool> {
    let records: Vec<OpScanRecord> = jj_json::json_lines(output, "operation scan")?;
    anyhow::ensure!(
        !records.is_empty(),
        "operation scan produced no records; every jj repository has at least one"
    );
    for record in records {
        if record.id == expected_op_id.as_str() {
            return Ok(true);
        }
        // A colocated snapshot can export bookmarks moved by a snapshot in
        // another workspace. jj records that separately, without a snapshot
        // flag (jj 0.48.0, `cli/src/cli_util.rs:1736-1766`). An export leaves
        // commits, local bookmarks, and workspace heads alone, and restore
        // keeps the current Git refs and HEADs
        // (jj 0.48.0, `cli/src/commands/operation/mod.rs:93-117`).
        // Match the whole description. Imports can carry outside work.
        if record.snapshot {
            if matches!(purpose, OpScan::History) {
                return Ok(false);
            }
        } else if record.description != "export git refs" {
            return Ok(false);
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Workspace queries
// ---------------------------------------------------------------------------

/// Returns the root of the **default** workspace.
/// This is the one bootstrap function that doesn't take a repo path.
pub fn workspace_root() -> Result<PathBuf> {
    workspace_root_by_name(Some("default"))
}

/// Returns the root of the current workspace (whichever workspace the user is in).
pub fn current_workspace_root() -> Result<PathBuf> {
    workspace_root_by_name(None)
}

/// The **default** workspace root of the repository reached through `ws_root`.
///
/// Unlike [`workspace_root`], which resolves its repository from the process
/// working directory, this pins the question to one workspace via
/// `--repository`. That matters where the answer is about to become an
/// operation's identity: "ask *this* repository for its default workspace" is a
/// different question from "ask whatever repository the working directory
/// happens to reach right now".
///
/// Lossless in the same way as `workspace_root_by_name`.
pub fn default_workspace_root_via(ws_root: &Path, env: &JjEnv) -> Result<PathBuf> {
    // Not isolated: `workspace root` takes no template or revset, so no alias
    // reaches it, and under the user's config jj may merge diverged heads here
    // rather than refuse at discovery.
    let stdout = run_jj_raw_untrimmed(
        jj_cmd_at(ws_root, OutputMode::Machine, env),
        &["workspace", "root", "--name", ANCHOR_WORKSPACE],
        // Discovery, so unlogged (see `LogPolicy`).
        LogPolicy::Unlogged,
    )?;
    Ok(PathBuf::from(parse_workspace_root_output(&stdout)?))
}

/// The root of a named workspace (or of the current one, when `name` is `None`).
///
/// **Lossless.** `jj workspace root` writes the path as raw bytes followed by
/// exactly one newline (jj 0.48.0, `cli/src/commands/workspace/root.rs:78-80`),
/// so this removes exactly the final byte, having first required that it *is*
/// a newline. A root ending in a newline survives (jj appends a second one),
/// and a root ending in a space or `\r` is not mangled; this root is the
/// identity everything else is compared against.
/// Empty output, or output whose last byte is not `\n`, is an error.
///
/// Non-UTF-8 fails closed one layer up, in `run_jj_raw_untrimmed`'s
/// `String::from_utf8`.
fn workspace_root_by_name(name: Option<&str>) -> Result<PathBuf> {
    // Bootstrap path: this runs at process startup (before we know whether
    // the caller's command needs a jj repo) and from main.rs's logger-init
    // probe. Use the raw runner to skip the version check: shell-integration
    // commands like `ji config shell install` must succeed without a working
    // jj binary.
    let mut args: Vec<&str> = vec!["workspace", "root"];
    if let Some(n) = name {
        args.push("--name");
        args.push(n);
    }
    let stdout = run_jj_raw_untrimmed(
        jj_cmd_bootstrap(OutputMode::Machine, &JjEnv::Inherited),
        &args,
        // Discovery, so unlogged (see `LogPolicy`).
        LogPolicy::Unlogged,
    )?;
    let root = parse_workspace_root_output(&stdout)?;
    Ok(PathBuf::from(root))
}

/// Split `jj workspace root`'s single trailing newline off its payload. Pure,
/// so the "exactly one final byte, and only if it is `\n`" rule is testable.
fn parse_workspace_root_output(stdout: &str) -> Result<&str> {
    let root = stdout.strip_suffix('\n').with_context(|| {
        format!(
            "`jj workspace root` output did not end in a newline, so its path \
             cannot be recovered losslessly: {stdout:?}"
        )
    })?;
    if root.is_empty() {
        anyhow::bail!("`jj workspace root` returned an empty path");
    }
    Ok(root)
}

// A root lookup can fail while the workspace itself remains valid. `try()`
// preserves its identity in a root-free JSON record rather than letting an
// error replace the whole object (jj 0.48.0, `cli/src/templater.rs:911-935`).
const LIST_TEMPLATE: &str = concat!(
    r#"try(json({"name" => name, "root" => self.root(), "change_id" => self.target().change_id(), "description" => self.target().description()}), "#,
    r#"json({"name" => name, "root_unrenderable" => true, "change_id" => self.target().change_id(), "description" => self.target().description()})) ++ "\n""#,
);

/// The revisions unique to a workspace, `default@..<its working-copy commit>`,
/// each as one embedded [`TMPL_REVISION_BOOKMARKS`]-shaped JSON string.
///
/// jj's template `revset()` evaluates it per workspace inside the single
/// `workspace list` call (jj 0.48.0, `cli/src/commit_templater.rs:535-554`),
/// replacing a `jj log` per workspace. `commit_id(…)`
/// rather than a bare hash, which a ref named after the hash would capture;
/// `self.target()` rather than the name, which would need escaping. `default`
/// is [`ANCHOR_WORKSPACE`] (pinned by test). Map literals cannot be returned
/// from a lambda, hence the nested `json()` per element. `revset()` collects
/// its whole result, which is bounded by the chain. For the default workspace
/// the range is empty; its ancestry is read separately.
macro_rules! workspace_chain_expr {
    () => {
        r#"revset("default@..commit_id(" ++ self.target().commit_id() ++ ")").map(|c| json({"change_id" => c.change_id(), "bookmarks" => c.local_bookmarks().map(|b| b.name()), "description" => c.description()}))"#
    };
}

/// [`LIST_TEMPLATE`] plus each workspace's chain, for [`list_workspaces`].
/// Both `try()` branches carry the chain, so a failing `revset()` cannot fall
/// back to a record that lacks it.
const RICH_LIST_TEMPLATE: &str = concat!(
    r#"try(json({"name" => name, "root" => self.root(), "change_id" => self.target().change_id(), "description" => self.target().description(), "chain" => "#,
    workspace_chain_expr!(),
    r#"}), "#,
    r#"json({"name" => name, "root_unrenderable" => true, "change_id" => self.target().change_id(), "description" => self.target().description(), "chain" => "#,
    workspace_chain_expr!(),
    r#"})) ++ "\n""#,
);

/// A record of one of the workspace-list templates: the identity every list
/// carries, plus whatever else the template adds.
trait WorkspaceListRecord: serde::de::DeserializeOwned {
    type Extra;
    fn into_parts(self) -> (WorkspaceRecord, Self::Extra);
}

impl WorkspaceListRecord for WorkspaceRecord {
    type Extra = ();
    fn into_parts(self) -> (WorkspaceRecord, ()) {
        (self, ())
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RichWorkspaceRecord {
    Full(RichWorkspaceFullRecord),
    Unrenderable(RichWorkspaceUnrenderableRecord),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RichWorkspaceFullRecord {
    name: String,
    #[serde(deserialize_with = "jj_json::required_nullable")]
    root: Option<String>,
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    description: String,
    chain: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RichWorkspaceUnrenderableRecord {
    name: String,
    root_unrenderable: RootUnrenderable,
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    description: String,
    chain: Vec<String>,
}

impl WorkspaceListRecord for RichWorkspaceRecord {
    type Extra = Vec<String>;
    fn into_parts(self) -> (WorkspaceRecord, Vec<String>) {
        match self {
            Self::Full(r) => (
                WorkspaceRecord::Full(WorkspaceFullRecord {
                    name: r.name,
                    root: r.root,
                    change_id: r.change_id,
                    description: r.description,
                }),
                r.chain,
            ),
            Self::Unrenderable(r) => (
                WorkspaceRecord::Unrenderable(WorkspaceUnrenderableRecord {
                    name: r.name,
                    root_unrenderable: r.root_unrenderable,
                    change_id: r.change_id,
                    description: r.description,
                }),
                r.chain,
            ),
        }
    }
}

/// Parse [`RICH_LIST_TEMPLATE`] output: every entry with its chain's revisions
/// and bookmarks. Each embedded record must decode, or the whole list fails.
fn parse_rich_workspace_list(stdout: &str) -> Result<Vec<(WorkspaceEntry, WorkspaceChain)>> {
    parse_workspace_list::<RichWorkspaceRecord>(stdout)?
        .into_iter()
        .map(|(entry, chain)| {
            let what = format!("revisions of workspace {}", entry.name);
            let records = chain
                .iter()
                .map(|record| jj_json::json_line::<RevisionBookmarksRecord>(record, &what))
                .collect::<Result<Vec<_>>>()
                .with_context(|| {
                    format!(
                        "reading revisions and bookmarks for workspace {}",
                        entry.name
                    )
                })?;
            Ok((entry, split_revision_bookmarks(records)))
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WorkspaceRecord {
    Full(WorkspaceFullRecord),
    Unrenderable(WorkspaceUnrenderableRecord),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceFullRecord {
    name: String,
    #[serde(deserialize_with = "jj_json::required_nullable")]
    root: Option<String>,
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    description: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceUnrenderableRecord {
    name: String,
    root_unrenderable: RootUnrenderable,
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    description: String,
}

/// Only `true` signals a rendering failure; `false` is not a third root state.
struct RootUnrenderable;

impl<'de> Deserialize<'de> for RootUnrenderable {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        if bool::deserialize(d)? {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom("root_unrenderable must be true"))
        }
    }
}

/// The name jj gives the workspace ji anchors on. `jujutsu::workspace_root()`
/// asks for it by name, so a list that does not contain exactly one is not a
/// list ji can act on.
pub(crate) const ANCHOR_WORKSPACE: &str = "default";

/// The default workspace as an assessed handle.
///
/// `ctx.root()` *is* the default workspace root (anchoring proved it, and
/// `ANCHOR_WORKSPACE` is the name it is registered under), but a root is not a
/// handle, and the workspace-path builders take handles. This is the one place
/// that conversion is made, so a caller that needs to act inside the default
/// workspace does not open-code the name.
///
/// Fallible, and it is not the same question `ensure_current` answers: that one
/// proves the repository is still the anchored one, while this one additionally
/// yields the identity that later calls revalidate against.
pub fn assess_default_workspace(ctx: &RepoContext) -> Result<AssessedWorkspace> {
    match ctx.assess_workspace(ANCHOR_WORKSPACE, WorkspaceRoot::Resolved(ctx.root()))? {
        Ok(workspace) => Ok(workspace),
        Err(issue) => anyhow::bail!(
            "the {ANCHOR_WORKSPACE} workspace at {} is not usable as a workspace of this \
             repository: {issue}",
            ctx.root().display()
        ),
    }
}

/// jj supplied no recorded path, rather than a path ji could not resolve.
///
/// The wording is ji's, since jj's `null` carries no explanation. Public so
/// integration binaries can assert the exact diagnostic without a second copy.
pub const NO_RECORDED_ROOT: &str =
    "jj has no recorded root for this workspace (for example one whose removal was undone)";

impl RootUnrenderable {
    fn diagnostic(&self, name: &str) -> String {
        let shown = crate::approvals::render_line(name);
        let Some(word) = shell_quote_name(name) else {
            return format!(
                "jj could not render workspace {shown}'s root; ask jj for this workspace's root to see the error"
            );
        };
        // Bind a leading dash to the option that consumes the name.
        let separator = if name.starts_with('-') { "=" } else { " " };
        format!(
            "jj could not render workspace {shown}'s root; `jj workspace root --name{separator}{word}` shows the root or its error"
        )
    }
}

/// The root as jj reported it, for callers that must tell "jj supplied no
/// recorded or renderable path" from "the recorded root is this path".
///
/// A bare `&Path` cannot express the first state, and the empty-`PathBuf`
/// sentinel on [`WorkspaceEntry::path`] cannot distinguish it from an invalid
/// field combination. Produced only by the `root_state()` accessors, which is
/// where the invariant is enforced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceRoot<'a> {
    Resolved(&'a Path),
    /// Why the root is unavailable: a rendering-failure diagnostic, or
    /// [`NO_RECORDED_ROOT`] where jj gave `null`. It is text for a human;
    /// callers must never infer provenance from it. Forget uses the separately
    /// typed evidence in [`WorkspaceEntry::forget_root_state`].
    Unavailable(&'a str),
}

// Provenance decides whether forget can unlink a gitlink. Carry it as data:
// diagnostic wording must never decide a destructive action.
#[derive(Clone, Copy, Debug)]
enum RootProvenance {
    Recorded,
    NotRecorded,
    Unrenderable,
}

/// The root evidence needed before forget, preserving what `Unavailable` hides.
#[derive(Clone, Copy, Debug)]
pub enum ForgetRoot<'a> {
    Resolved(&'a Path),
    /// The store holds no path, so jj has nothing to canonicalize or unlink.
    NotRecorded,
    /// Rendering failed; jj may still act on the path held in its store.
    Unrenderable(&'a str),
}

/// Shared by `WorkspaceEntry::root_state` and `Workspace::root_state`.
///
/// The pairing is an invariant: a non-empty path means jj supplied a recorded
/// path; an empty path means it did not, and a diagnostic (jj's reason or ji's)
/// stands in its place. Either impossible combination means the record was assembled
/// by something other than `parse_workspace_entries`, so this fails closed
/// rather than picking one half to believe.
fn root_state_of<'a>(
    name: &str,
    path: &'a Path,
    diagnostic: Option<&'a str>,
) -> Result<WorkspaceRoot<'a>> {
    match (path.as_os_str().is_empty(), diagnostic) {
        (false, None) => Ok(WorkspaceRoot::Resolved(path)),
        (true, Some(diagnostic)) => Ok(WorkspaceRoot::Unavailable(diagnostic)),
        (false, Some(diagnostic)) => anyhow::bail!(
            "workspace {name} has both a root ({}) and an unresolved-root diagnostic ({diagnostic})",
            path.display()
        ),
        (true, None) => {
            anyhow::bail!("workspace {name} has neither a root nor an unresolved-root diagnostic")
        }
    }
}

/// Lightweight workspace record from a single `jj workspace list` call.
///
/// Used where only identity-level data is needed (the execution-time
/// freshness phase, path/change-id revalidation); `list_workspaces` adds the
/// default workspace's history query and a timestamp query per workspace.
#[derive(Clone, Debug)]
pub struct WorkspaceEntry {
    pub name: String,
    /// The recorded root, canonical at creation but not necessarily now.
    /// Empty only when jj supplied no recorded or renderable path.
    pub path: PathBuf,
    /// A rendering-failure diagnostic, or `NO_RECORDED_ROOT` for `null`.
    /// Exactly one of this and a non-empty `path` is set.
    pub root_diagnostic: Option<String>,
    root_provenance: RootProvenance,
    /// Change id of the workspace's working-copy commit (`<name>@`).
    pub change_id: String,
    pub description: String,
}

impl WorkspaceEntry {
    /// The root as jj reported it, or an error if the record is impossible.
    ///
    /// Every decision about whether a workspace is usable goes through this;
    /// checking only whether `path` is empty is fine for rendering.
    pub fn root_state(&self) -> Result<WorkspaceRoot<'_>> {
        root_state_of(&self.name, &self.path, self.root_diagnostic.as_deref())
    }

    /// Preserve the unavailable-root distinction for the destructive forget check.
    pub fn forget_root_state(&self) -> Result<ForgetRoot<'_>> {
        match (self.root_state()?, self.root_provenance) {
            (WorkspaceRoot::Resolved(root), RootProvenance::Recorded) => {
                Ok(ForgetRoot::Resolved(root))
            }
            (WorkspaceRoot::Unavailable(_), RootProvenance::NotRecorded) => {
                Ok(ForgetRoot::NotRecorded)
            }
            (WorkspaceRoot::Unavailable(diagnostic), RootProvenance::Unrenderable) => {
                Ok(ForgetRoot::Unrenderable(diagnostic))
            }
            _ => anyhow::bail!("workspace {} has inconsistent root provenance", self.name),
        }
    }
}

/// List workspaces with one jj call (no per-workspace enrichment).
pub fn list_workspace_entries(ctx: &RepoContext) -> Result<Vec<WorkspaceEntry>> {
    let stdout = run_jj_read(ctx, &["workspace", "list", "--template", LIST_TEMPLATE])?;
    parse_workspace_entries(&stdout)
}

/// A registration counts even if its directory is missing.
pub(crate) fn workspace_is_registered(ctx: &RepoContext, name: &str) -> Result<bool> {
    Ok(list_workspace_entries(ctx)?
        .iter()
        .any(|entry| entry.name == name))
}

/// The name jj itself gives the workspace in `ws`'s directory.
///
/// `ws.name()` is the name ji looked the directory up by. The two differ when
/// workspace directories were exchanged: the path recorded for one then leads
/// to the other.
pub fn workspace_name_on_disk(ctx: &RepoContext, ws: &AssessedWorkspace) -> Result<String> {
    let args = ["workspace", "list", "--template", COMPLETION_WS_TEMPLATE];
    let stdout = run_jj_ws_read(ctx, ws, &args)?;
    jj_json::json_lines::<CompletionWorkspaceRecord>(&stdout, "workspace name")?
        .into_iter()
        .find_map(CompletionWorkspaceRecord::into_current_name)
        .with_context(|| {
            format!(
                "jj lists no workspace for the directory {}",
                crate::approvals::render_path(ws.root())
            )
        })
}

/// Parse `LIST_TEMPLATE` output. Pure, so the transport failures a real jj
/// binary cannot be made to emit (a truncated record, a wrong-typed field,
/// template drift) are reachable by test.
///
/// Each line must match exactly one of the two record schemas. `root: null`
/// means no path is recorded; the root-free fallback means rendering failed.
/// Those states retain distinct provenance for the forget guard. Change ids,
/// absolute roots, name uniqueness and the anchor workspace are checked before
/// any entry reaches a consumer. A corrupt line fails the entire query.
pub(crate) fn parse_workspace_entries(stdout: &str) -> Result<Vec<WorkspaceEntry>> {
    Ok(parse_workspace_list::<WorkspaceRecord>(stdout)?
        .into_iter()
        .map(|(entry, ())| entry)
        .collect())
}

/// [`parse_workspace_entries`] for any workspace-list template: the identity
/// checks are defined once, and whatever else a record carries is passed
/// through beside its entry, in list order.
fn parse_workspace_list<R: WorkspaceListRecord>(
    stdout: &str,
) -> Result<Vec<(WorkspaceEntry, R::Extra)>> {
    /// One decoded record, before the semantic checks have accepted it. Kept
    /// distinct from `WorkspaceEntry` so no consumer type is ever constructed
    /// from data the checks have not passed.
    struct Decoded<X> {
        name: String,
        path: PathBuf,
        root_diagnostic: Option<String>,
        root_provenance: RootProvenance,
        change_id: String,
        description: String,
        extra: X,
    }

    // Decode the entire response before checking roots or constructing entries.
    let mut decoded: Vec<Decoded<R::Extra>> = Vec::new();
    for record in jj_json::json_lines::<R>(stdout, "workspace list")? {
        let (record, extra) = record.into_parts();
        let record = match record {
            WorkspaceRecord::Full(record) => {
                let (path, root_diagnostic, root_provenance) = match record.root {
                    Some(root) => (PathBuf::from(root), None, RootProvenance::Recorded),
                    None => (
                        PathBuf::new(),
                        Some(NO_RECORDED_ROOT.to_string()),
                        RootProvenance::NotRecorded,
                    ),
                };
                Decoded {
                    name: record.name,
                    path,
                    root_diagnostic,
                    root_provenance,
                    change_id: record.change_id,
                    description: record.description,
                    extra,
                }
            }
            WorkspaceRecord::Unrenderable(record) => Decoded {
                root_diagnostic: Some(record.root_unrenderable.diagnostic(&record.name)),
                name: record.name,
                path: PathBuf::new(),
                root_provenance: RootProvenance::Unrenderable,
                change_id: record.change_id,
                description: record.description,
                extra,
            },
        };
        decoded.push(record);
    }

    // A jj repository always has at least the anchor workspace, so an empty
    // list means the query or the parse failed. `json_lines()` yields nothing
    // for empty output, so without this check "no workspaces" would silently
    // skip *every* workspace.
    if decoded.is_empty() {
        anyhow::bail!("workspace list produced no records; every jj repository has at least one");
    }

    // Ids were checked during deserialization, before any root is assessed.
    for record in &decoded {
        // jj records an absolute root at creation and returns that spelling.
        // A relative or empty string is not a recorded root jj produced.
        if record.root_diagnostic.is_none()
            && (record.path.as_os_str().is_empty() || !record.path.is_absolute())
        {
            anyhow::bail!(
                "workspace {} reports a root that is not an absolute path: {}",
                record.name,
                record.path.display()
            );
        }
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(decoded.len());
    for record in &decoded {
        if !seen.insert(record.name.as_str()) {
            anyhow::bail!("workspace list reports {} more than once", record.name);
        }
    }
    let anchors = decoded
        .iter()
        .filter(|record| record.name == ANCHOR_WORKSPACE)
        .count();
    if anchors != 1 {
        anyhow::bail!(
            "workspace list reports {anchors} workspaces named {ANCHOR_WORKSPACE}, expected \
             exactly 1 (of {} workspaces)",
            decoded.len()
        );
    }
    for record in &decoded {
        // The invariant has one definition, and it is checked here so an
        // impossible pair never reaches a consumer.
        root_state_of(
            &record.name,
            &record.path,
            record.root_diagnostic.as_deref(),
        )?;
    }

    Ok(decoded
        .into_iter()
        .map(|record| {
            (
                WorkspaceEntry {
                    name: record.name,
                    path: record.path,
                    root_diagnostic: record.root_diagnostic,
                    root_provenance: record.root_provenance,
                    change_id: record.change_id,
                    description: record.description,
                },
                record.extra,
            )
        })
        .collect())
}

/// Each workspace's name and the revisions unique to it relative to `default`
/// (`default@..<its working-copy commit>`, newest first), in one call.
///
/// The same query [`list_workspaces`] takes its chains from. For `default` the
/// range is empty, where [`list_workspaces`] reports its whole history.
pub fn workspace_chains(ctx: &RepoContext) -> Result<Vec<(String, Vec<RevisionInfo>)>> {
    let stdout = run_jj_read(
        ctx,
        &["workspace", "list", "--template", RICH_LIST_TEMPLATE],
    )?;
    Ok(parse_rich_workspace_list(&stdout)?
        .into_iter()
        .map(|(entry, (revisions, _))| (entry.name, revisions))
        .collect())
}

pub fn list_workspaces(ctx: &RepoContext) -> Result<Vec<Workspace>> {
    list_workspaces_with(ctx, RICH_LIST_TEMPLATE)
}

/// [`list_workspaces`] with its list template as a parameter, so a test can
/// make the embedded `revset()` fail at runtime through the real runner.
///
/// Calls: one rich `workspace list` (identity plus every non-default
/// workspace's chain), one history query for the default workspace, and one
/// timestamp query per workspace.
///
/// Every failure propagates, whether a failed subprocess or unreadable
/// output. Swallowed, either would leave a workspace with no bookmarks and no
/// revisions, which looks like a workspace that genuinely has neither.
/// `create_or_switch` (`src/tui/mod.rs`) decides between switching and
/// *creating* by searching these fields, so a failed bookmark query would
/// create a second workspace for a bookmark that already has one. A chain
/// whose `revset()` fails renders `<Error: …>` inline with jj exiting 0, so it
/// is the strict decode, not the exit status, that turns it into an error.
fn list_workspaces_with(ctx: &RepoContext, template: &str) -> Result<Vec<Workspace>> {
    let stdout = run_jj_read(ctx, &["workspace", "list", "--template", template])?;
    let listed = parse_rich_workspace_list(&stdout)?;

    let mut workspaces = Vec::with_capacity(listed.len());
    for (e, (revisions, bookmarks)) in listed {
        let mut ws = Workspace {
            name: e.name,
            path: e.path,
            root_diagnostic: e.root_diagnostic,
            change_id: e.change_id,
            description: e.description,
            bookmarks_at_head: Vec::new(),
            bookmarks_behind: Vec::new(),
            is_current: false,
            revisions,
            last_modified: None,
        };
        for (bm_name, bm_id) in bookmarks {
            ws.classify_bookmark(bm_name, bm_id);
        }
        workspaces.push(ws);
    }

    // The default workspace lists its whole ancestry, not a chain.
    // `parse_workspace_list` has proved exactly one record carries the name.
    let default_ws = workspaces
        .iter_mut()
        .find(|ws| ws.name == ANCHOR_WORKSPACE)
        .context("workspace list lost the default workspace")?;
    let (revisions, bookmarks) = revisions_with_bookmarks(
        ctx,
        &format!("::{}", workspace_head_revset(ANCHOR_WORKSPACE)),
    )
    .context("reading revisions and bookmarks for the default workspace")?;
    default_ws.revisions = revisions;
    for (bm_name, bm_id) in bookmarks {
        default_ws.classify_bookmark(bm_name, bm_id);
    }

    for ws in &mut workspaces {
        ws.last_modified = last_nonempty_timestamp(ctx, &ws.name)?;
    }

    Ok(workspaces)
}

// ---------------------------------------------------------------------------
// Shell-completion readers (per-keystroke; one non-mutating bootstrap call each)
// ---------------------------------------------------------------------------

/// Wall-clock ceiling for a single completion query: a safety net for a wedged
/// jj, not the expected latency (normally well under 100 ms).
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(9);

/// One workspace per JSON line, retaining a candidate if root rendering fails.
/// `current` is jj's own `WorkspaceRef.current_workspace()` answer
/// (jj 0.48.0, `cli/src/commit_templater.rs:1345-1354`):
/// completion runs from cwd without `-R`, so the workspace jj loaded is the one
/// the user is in, even when its recorded root no longer matches its directory.
/// [`workspace_name_on_disk`] reads the same answer from an assessed directory.
const COMPLETION_WS_TEMPLATE: &str = concat!(
    r#"try(json({"name" => name, "time" => self.target().committer().timestamp().format("%s"), "current" => self.current_workspace(), "root" => self.root()}), "#,
    r#"json({"name" => name, "time" => self.target().committer().timestamp().format("%s"), "current" => self.current_workspace(), "root_unrenderable" => true})) ++ "\n""#,
);

#[derive(Deserialize)]
#[serde(untagged)]
enum CompletionWorkspaceRecord {
    Full(CompletionWorkspaceFullRecord),
    Unrenderable(CompletionWorkspaceUnrenderableRecord),
}

impl CompletionWorkspaceRecord {
    /// The name, if this is the workspace jj loaded.
    fn into_current_name(self) -> Option<String> {
        let (name, current) = match self {
            Self::Full(record) => (record.name, record.current),
            Self::Unrenderable(record) => (record.name, record.current),
        };
        current.then_some(name)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompletionWorkspaceFullRecord {
    name: String,
    time: String,
    current: bool,
    #[serde(deserialize_with = "jj_json::required_nullable")]
    root: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompletionWorkspaceUnrenderableRecord {
    name: String,
    time: String,
    current: bool,
    root_unrenderable: RootUnrenderable,
}

/// A workspace as needed for shell completion.
pub struct CompletionWorkspace {
    pub name: String,
    /// `None` when jj has no recorded root or could not render it.
    pub root: Option<PathBuf>,
    /// `@`'s committer timestamp (epoch seconds), "last touched". Not
    /// `last_nonempty_timestamp`, which would cost a jj call per workspace; this
    /// rides along in the single `workspace list` call.
    pub last_touched: Option<i64>,
    /// The workspace jj loaded from cwd.
    pub is_current: bool,
}

/// List workspaces for shell completion in one non-mutating jj subprocess from
/// cwd (no version check, no `-R`; jj resolves the repo from cwd) under a
/// bounded timeout. Any error (not in a repo, timeout, …) is returned for the
/// caller to turn into an empty candidate list.
pub fn completion_workspaces() -> Result<Vec<CompletionWorkspace>> {
    let stdout = run_jj_bootstrap_timeout(
        {
            // Templated, so isolated (aliases); pinned, so it never merges.
            let mut cmd = jj_cmd_bootstrap(OutputMode::Machine, &JjEnv::Inherited);
            isolate(&mut cmd);
            cmd
        },
        &[
            "--no-pager",
            "workspace",
            "list",
            "--template",
            COMPLETION_WS_TEMPLATE,
        ],
        COMPLETION_TIMEOUT,
    )?;
    Ok(parse_completion_workspaces(&stdout))
}

/// Parse `COMPLETION_WS_TEMPLATE` JSON lines, fail-soft: a malformed record
/// is skipped rather than aborting. This drives per-keystroke completion and no
/// mutation, so a bad record should cost one candidate, not the prompt.
fn parse_completion_workspaces(stdout: &str) -> Vec<CompletionWorkspace> {
    let mut out = Vec::new();
    for line in stdout.split('\n') {
        let Ok(record) =
            jj_json::json_line::<CompletionWorkspaceRecord>(line, "completion workspace")
        else {
            continue;
        };
        let (name, time, current, root) = match record {
            CompletionWorkspaceRecord::Full(record) => (
                record.name,
                record.time,
                record.current,
                record.root.map(PathBuf::from),
            ),
            CompletionWorkspaceRecord::Unrenderable(record) => {
                let RootUnrenderable = record.root_unrenderable;
                (record.name, record.time, record.current, None)
            }
        };
        out.push(CompletionWorkspace {
            name,
            root,
            last_touched: time.trim().parse::<i64>().ok(),
            is_current: current,
        });
    }
    out
}

/// Local bookmark names with their commit's committer timestamp, for `ji new`
/// completion: one non-mutating bootstrap subprocess under a bounded timeout.
/// Local only: `local_bookmarks` is a `jj log` template keyword (not valid in
/// `jj bookmark list --template`), and a commit matched by `bookmarks()` that
/// carries only a remote bookmark yields an empty array, skipped below.
pub fn completion_local_bookmarks() -> Result<Vec<(String, Option<i64>)>> {
    let stdout = run_jj_bootstrap_timeout(
        {
            // Templated, so isolated (aliases); pinned, so it never merges.
            let mut cmd = jj_cmd_bootstrap(OutputMode::Machine, &JjEnv::Inherited);
            isolate(&mut cmd);
            cmd
        },
        &[
            "--no-pager",
            "log",
            "--no-graph",
            "--revision",
            "bookmarks()",
            "--template",
            COMPLETION_BOOKMARK_TEMPLATE,
        ],
        COMPLETION_TIMEOUT,
    )?;
    Ok(parse_completion_bookmarks(&stdout))
}

fn parse_completion_bookmarks(stdout: &str) -> Vec<(String, Option<i64>)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in stdout.split('\n') {
        let Ok(Some(record)) =
            jj_json::json_opt_line::<CompletionBookmarkRecord>(line, "completion bookmark")
        else {
            continue;
        };
        let ts = record.time.trim().parse::<i64>().ok();
        for name in record.bookmarks.into_iter().filter(|name| !name.is_empty()) {
            if seen.insert(name.clone()) {
                out.push((name, ts));
            }
        }
    }
    out
}

const COMPLETION_BOOKMARK_TEMPLATE: &str = r#"json({"time" => committer.timestamp().format("%s"), "bookmarks" => local_bookmarks.map(|b| b.name())}) ++ "\n""#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompletionBookmarkRecord {
    time: String,
    bookmarks: Vec<String>,
}

/// Topologically order workspaces, children before parents (descendant-first).
///
/// Returns indices into `entries`: one `jj log` over all workspace `@`s (jj
/// log's default order is reverse-topological), mapped back to entries by
/// change id.
///
/// The execution-time protection phase snapshots workspaces in this order,
/// because snapshotting a dirty workspace amends its `@` and rebases
/// descendants (which stales them), so each descendant must be captured before
/// any ancestor's snapshot can rebase it. As a mutation-ordering decision, it
/// fails closed on both sides:
///
/// - the *input* change ids must be unique, since two entries sharing one make
///   the rank of both ambiguous;
/// - the returned unique id set must **equal** the input set, since an
///   omission, a duplicate or an extra row each shift ranks and therefore
///   snapshot order.
///
/// A presence check alone is not enough, and neither is ordering an
/// unrecognized workspace last, which is exactly where an ancestor must not be.
pub fn descendant_first_workspaces(
    ctx: &RepoContext,
    entries: &[WorkspaceEntry],
) -> Result<Vec<usize>> {
    order_workspaces(ctx, entries, false)
}

/// History snapshots have no separate source/target tier. Two workspaces
/// on one commit get the same rank. Divergent commits with the same change
/// id still produce duplicate log rows and are refused.
pub(crate) fn history_snapshot_order(
    ctx: &RepoContext,
    entries: &[WorkspaceEntry],
) -> Result<Vec<usize>> {
    order_workspaces(ctx, entries, true)
}

fn order_workspaces(
    ctx: &RepoContext,
    entries: &[WorkspaceEntry],
    allow_shared: bool,
) -> Result<Vec<usize>> {
    if entries.len() <= 1 {
        return Ok((0..entries.len()).collect());
    }
    let mut expected: HashSet<&str> = HashSet::with_capacity(entries.len());
    for entry in entries {
        if !expected.insert(entry.change_id.as_str()) && !allow_shared {
            anyhow::bail!(
                "two workspaces report the same working-copy change id ({}), so the order in \
                 which they must be snapshotted is ambiguous",
                entry.change_id
            );
        }
    }
    let revset = entries
        .iter()
        .map(|e| format!(r#""{}"@"#, escape_revset_string(&e.name)))
        .collect::<Vec<_>>()
        .join(" | ");
    let stdout = run_jj_read(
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
    let mut rank: HashMap<String, usize> = HashMap::with_capacity(entries.len());
    for (i, record) in jj_json::json_lines::<ChangeIdRecord>(&stdout, "workspace ordering")?
        .into_iter()
        .enumerate()
    {
        let id = record.change_id;
        if !expected.contains(id.as_str()) {
            anyhow::bail!("workspace ordering returned an unrequested change id: {id}");
        }
        if rank.insert(id.clone(), i).is_some() {
            anyhow::bail!("workspace ordering returned change id {id} more than once");
        }
    }
    if rank.len() != expected.len() {
        anyhow::bail!(
            "workspace ordering returned {} of {} workspaces; refusing to snapshot in an order \
             that is not the repository's",
            rank.len(),
            expected.len()
        );
    }
    let mut order: Vec<usize> = (0..entries.len()).collect();
    // Total by construction: every entry's id is a key of `rank`.
    order.sort_by_key(|&i| rank[entries[i].change_id.as_str()]);
    Ok(order)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TimestampRecord {
    time: String,
}

const TMPL_TIMESTAMP: &str = r#"json({"time" => committer.timestamp().format("%s")}) ++ "\n""#;

/// Get the committer timestamp (epoch seconds) of the most recent non-empty
/// revision in the ancestry of workspace `name`'s working-copy commit. Returns
/// `None` on query failure or if every ancestor is empty.
///
/// Addressed by workspace symbol, so a divergent working-copy change id (see
/// [`workspace_head_revset`]) still answers. One call per workspace, kept
/// deliberately: `jj log --limit 1` streams and stops at the first match, while
/// a template `revset()` collects its whole result and `latest()` scans all
/// history, and no bounded revset reproduces the stream order.
///
/// The two failures are not the same question, so they do not share a channel:
/// "am I reading the right repository?" is established up front and propagates,
/// while "did this query answer?" stays soft, because this drives one display
/// column and a missing timestamp is a rendering concern.
fn last_nonempty_timestamp(ctx: &RepoContext, name: &str) -> Result<Option<i64>> {
    ctx.ensure_current()?;
    let revset = format!("::{} ~ empty()", workspace_head_revset(name));
    Ok(run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--limit",
            "1",
            "--revision",
            &revset,
            "--template",
            TMPL_TIMESTAMP,
        ],
    )
    .ok()
    .and_then(|s| {
        jj_json::json_opt_line::<TimestampRecord>(&s, "last nonempty timestamp")
            .ok()
            .flatten()
    })
    .and_then(|record| record.time.parse::<i64>().ok()))
}

// ---------------------------------------------------------------------------
// Workspace mutations
// ---------------------------------------------------------------------------

/// Fill the leaf created and retained by `commands::creation_target::PlannedTarget`.
/// jj accepts an existing empty directory
/// (jj 0.48.0, `cli/src/commands/workspace/add.rs:177-183`); the identity recheck runs after
/// the command builder's proof and immediately before dispatch.
pub fn create_workspace(
    ctx: &RepoContext,
    destination: &crate::workspace_link::RetainedDir,
    revision: &str,
    msg: &str,
) -> Result<()> {
    // Live policy: workspace add must materialize new WC files.
    let path = destination.operational_path();
    run_live_retrying(
        ctx,
        &[
            "workspace",
            "add",
            "--revision",
            revision,
            "--message",
            msg,
            "--",
            &path.to_string_lossy(),
        ],
        || {
            let cmd = jj_cmd_wc(ctx, OutputMode::Machine)?;
            crate::workspace_link::ensure_creation_destination(destination)?;
            Ok(cmd)
        },
        || {
            // Without --name, jj uses the last component of the destination
            // (jj 0.48.0, `cli/src/commands/workspace/add.rs:123-132`).
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                return Ok(false);
            };
            Ok(matches!(workspace_is_registered(ctx, name), Ok(false))
                && crate::workspace_link::creation_destination_still_empty(destination))
        },
    )?;
    // Live workspace add already exports pending refs in a colocated anchor.
    ctx.take_iwc_mutation_dispatched();
    Ok(())
}

/// Escape a string for use inside a jj revset double-quoted string.
///
/// Mirrors jj's own `symbol_util::escape_string`
/// (jj 0.48.0, `core/src/symbol_util.rs:19-51`), which is what jj uses when it
/// *emits* a symbol through `format_symbol`
/// (jj 0.48.0, `dsl/src/revset_parser.rs:727-732`): `"`, `\`, tab, CR,
/// LF and NUL get their short forms, every other ASCII control becomes `\xNN`.
/// Escaping only `\` and `"` would put a raw control byte inside a revset
/// string literal. There is no decoding counterpart: the workspace-list
/// templates `json()`-encode `name`.
pub(crate) fn escape_revset_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\0' => out.push_str("\\0"),
            c if c.is_ascii_control() => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// The ASCII subset of jj identifiers that also needs no glob escaping
/// (jj 0.48.0, `dsl/src/revset.pest:20-29`). Only dashes can repeat
/// between identifier parts.
pub(crate) fn plain_bookmark(name: &str) -> bool {
    let mut part = false;
    let mut dash = false;
    for byte in name.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'/' => part = true,
            b'-' if part || dash => part = false,
            b'.' | b'+' if part => part = false,
            _ => return false,
        }
        dash = byte == b'-';
    }
    part
}

/// Create and set parse a revset symbol, so bare `'qa'` would name `qa`
/// (jj 0.48.0, `cli/src/commands/bookmark/create.rs:48-50`,
/// `cli/src/commands/bookmark/set.rs:56-59`, `cli/src/revset_util.rs:303-310`).
pub(crate) fn bookmark_symbol(name: &str) -> Cow<'_, str> {
    if plain_bookmark(name) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!(r#""{}""#, escape_revset_string(name)))
    }
}

pub fn create_bookmark(ctx: &RepoContext, ws_name: &str, bookmark_name: &str) -> Result<()> {
    // Use the workspace name revset (e.g. "feature-alpha@") so that the
    // bookmark targets the new workspace's working copy, not default's.
    let revset = format!(r#""{}"@"#, escape_revset_string(ws_name));
    run_jj_mutation(
        ctx,
        jj_cmd(ctx, OutputMode::Machine)?,
        &[
            "bookmark",
            "create",
            "--revision",
            &revset,
            "--",
            &bookmark_symbol(bookmark_name),
        ],
    )?;
    Ok(())
}

/// Move a bookmark to an exact caller-selected revision.
///
/// jj moves a bookmark backwards or sideways as readily as forwards, with a
/// warning on stderr that [`run_jj_mutation`] discards on success. A caller that needs
/// forward-only movement must enforce it before calling.
pub fn bookmark_set_exact(ctx: &RepoContext, bookmark: &str, revision: &MutationRev) -> Result<()> {
    run_jj_mutation(
        ctx,
        jj_cmd(ctx, OutputMode::Machine)?,
        &[
            "bookmark",
            "set",
            "--revision",
            revision.as_arg(),
            "--",
            &bookmark_symbol(bookmark),
        ],
    )?;
    Ok(())
}

/// jj parses delete operands as string expressions and defaults to glob
/// matching (jj 0.48.0, `cli/src/commands/bookmark/delete.rs:40-57`,
/// `lib/src/revset.rs:1295-1315`). Shell quoting alone cannot disable it.
pub(crate) fn exact_bookmark_pattern(bookmark: &str) -> String {
    format!(r#"exact:"{}""#, escape_revset_string(bookmark))
}

/// Delete exactly the named bookmark.
pub fn bookmark_delete(ctx: &RepoContext, bookmark: &str) -> Result<()> {
    run_jj_mutation(
        ctx,
        jj_cmd(ctx, OutputMode::Machine)?,
        &[
            "bookmark",
            "delete",
            "--",
            &exact_bookmark_pattern(bookmark),
        ],
    )?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalBookmarksRecord {
    bookmarks: Vec<String>,
    divergent: bool,
}

const TMPL_LOCAL_BOOKMARKS: &str = r#"json({"bookmarks" => local_bookmarks.map(|b| b.name()), "divergent" => self.divergent()}) ++ "\n""#;

/// List local bookmark names on exactly one revision.
pub fn local_bookmarks_on(ctx: &RepoContext, revset: &str) -> Result<Vec<String>> {
    Ok(local_bookmarks_record(ctx, revset)?.bookmarks)
}

/// Any commit can answer whether its change is divergent. Only a unique
/// commit can authorize cleanup, and then only if it has no local bookmarks.
pub(crate) fn cleanup_is_pinned(ctx: &RepoContext, id: &str) -> Result<bool> {
    let record = local_bookmarks_record(ctx, &format!("latest(change_id({id}))"))?;
    Ok(record.divergent || !record.bookmarks.is_empty())
}

fn local_bookmarks_record(ctx: &RepoContext, revset: &str) -> Result<LocalBookmarksRecord> {
    let output = run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            revset,
            "--template",
            TMPL_LOCAL_BOOKMARKS,
        ],
    )?;
    jj_json::json_line(&output, "local bookmarks")
}

/// Create a new bookmark pointing at an arbitrary revision.
///
/// Uses `bookmark create` (not `set`) so that duplicate names produce an error
/// rather than silently moving an existing bookmark.
pub fn create_bookmark_at(
    ctx: &RepoContext,
    bookmark_name: &str,
    revision: &MutationRev,
) -> Result<()> {
    run_jj_mutation(
        ctx,
        jj_cmd(ctx, OutputMode::Machine)?,
        &[
            "bookmark",
            "create",
            "--revision",
            revision.as_arg(),
            "--",
            &bookmark_symbol(bookmark_name),
        ],
    )?;
    Ok(())
}

/// A singular bookmark resolved to exactly one name and target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBookmark {
    pub name: String,
    pub change_id: String,
}

/// One local bookmark as rendered by [`TMPL_BOOKMARK_HITS`].
struct BookmarkHit {
    name: String,
    conflicted: bool,
    change_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalBookmarkRef {
    name: String,
    #[serde(deserialize_with = "jj_json::optional_commit_ids")]
    target: Vec<Option<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BookmarkHitsRecord {
    bookmarks: Vec<LocalBookmarkRef>,
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
}

const TMPL_BOOKMARK_HITS: &str =
    r#"json({"bookmarks" => local_bookmarks, "change_id" => change_id}) ++ "\n""#;

/// Every local bookmark carried by the revisions `revset` selects.
///
/// `context` names the lookup for the error chain.
fn bookmark_hits(ctx: &RepoContext, revset: &str, context: &str) -> Result<Vec<BookmarkHit>> {
    let output = run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            revset,
            "--template",
            TMPL_BOOKMARK_HITS,
        ],
    )
    .with_context(|| context.to_string())?;

    parse_bookmark_hits(&output, context)
}

/// Parse [`TMPL_BOOKMARK_HITS`] output.
///
/// **A parse failure is an `Err` rather than a shorter list**, because the hits
/// feed `PlanGuard` and `BookmarkPlanFingerprint`: a bookmark that failed to
/// parse is a bookmark the plan does not know about and the guard cannot
/// notice moving.
///
/// The `Err` stops mutation only at planning: there
/// (`commands::resolve_bookmark_identity` via `resolve_singular_bookmark`) it
/// propagates and no plan is built, so the dialog shows the planning failure
/// and nothing moves. At execution time `commands::apply_bookmark_plan`
/// records a per-mutation failure and continues: the mutations are independent
/// bookmarks, and aborting part-way would leave the batch half-applied with no
/// report.
///
/// Local references serialize their target as alternating merge terms, each
/// an optional commit id: `RefTarget = Merge<Option<CommitId>>`
/// (jj 0.48.0, `core/src/op_store.rs:64`), with transparent list serialization
/// (jj 0.48.0, `core/src/merge.rs:184-189`). `CommitRef::conflict()` is
/// `!is_resolved()` (jj 0.48.0, `cli/src/commit_templater.rs:1416-1423`), and
/// resolution means exactly one term (jj 0.48.0, `core/src/merge.rs:321-323`).
/// Thus more than one term is exactly a conflict, including null deleted sides.
/// A revision with no local bookmarks carries an empty JSON array.
fn parse_bookmark_hits(output: &str, context: &str) -> Result<Vec<BookmarkHit>> {
    let mut hits: Vec<BookmarkHit> = Vec::new();
    let records =
        jj_json::json_lines::<BookmarkHitsRecord>(output, &format!("bookmark query ({context})"))?;
    for record in records {
        for bookmark in record.bookmarks {
            let hit = BookmarkHit {
                name: bookmark.name,
                conflicted: bookmark.target.len() > 1,
                change_id: record.change_id.clone(),
            };
            // One clean bookmark has one target. Two clean rows naming
            // *different* targets are refused; two identical clean rows carry
            // the same answer and are not. A *conflicted* bookmark appears once
            // per target revision, and callers refuse on that multiplicity. Two
            // disagreeing clean rows are not something jj produces, and callers
            // could not tell: `bookmark_target` keeps the last and
            // `resolve_singular_bookmark` pops one, so an arbitrary target would
            // be planned.
            if !hit.conflicted
                && let Some(prior) = hits
                    .iter()
                    .find(|h| h.name == hit.name && !h.conflicted && h.change_id != hit.change_id)
            {
                anyhow::bail!(
                    "bookmark ({context}) '{}' reports two unconflicted targets, {} and {}",
                    hit.name,
                    prior.change_id,
                    hit.change_id
                );
            }
            hits.push(hit);
        }
    }
    Ok(hits)
}

/// Read one bookmark's current target by **exact** name.
///
/// This is the execution-time read behind a planned placement: a plan stores
/// the resolved bookmark name, and execution queries that name only; it never
/// re-runs the sanitized fallback, which could bind the placement to a
/// different bookmark than the one planning chose.
///
/// `Ok(None)` means the bookmark does not exist. A conflicted bookmark is an
/// error: it has several targets, and choosing one silently is the behavior
/// this whole path exists to remove.
pub fn bookmark_target(ctx: &RepoContext, name: &str) -> Result<Option<String>> {
    let exact = escape_revset_string(name);
    let hits = bookmark_hits(
        ctx,
        &format!("bookmarks(exact:\"{exact}\")"),
        &format!("reading bookmark '{name}'"),
    )?;
    let mut target = None;
    for hit in hits.into_iter().filter(|h| h.name == name) {
        if hit.conflicted {
            return Err(ConflictedBookmark { name: hit.name }.into());
        }
        target = Some(hit.change_id);
    }
    Ok(target)
}

/// Resolve a bookmark name that may have been sanitized during workspace path
/// creation ('/' → '-').
///
/// The contract is exhaustive, because a bookmark plan frozen at preview time
/// is only as trustworthy as the identity behind it:
///
/// 1. a subprocess, template or parse failure is an error;
/// 2. a conflicted match, exact or a slash alias, is an error
///    ([`ConflictedBookmark`]): jj offers several targets and picking one
///    silently is how a preview comes to name a revision execution does not
///    use;
/// 3. exactly one clean match, exact or a slash alias, is the answer;
/// 4. several clean matches are an error ([`AmbiguousBookmark`]), an exact
///    name plus a slash alias included: each sanitizes to the derived name, so
///    any of them could be the workspace's;
/// 5. no match is the only `Ok(None)`.
///
/// Deliberately does *not* wrap the revset in `latest()`. That would collapse
/// the candidate set by committer timestamp before multiplicity could be
/// counted, making cases 2 and 4 invisible rather than absent.
pub fn resolve_singular_bookmark(
    ctx: &RepoContext,
    derived: &str,
) -> Result<Option<ResolvedBookmark>> {
    // A bookmark name can itself contain glob syntax. Compare the local
    // names literally after applying the same slash mapping as creation.
    let hits = bookmark_hits(
        ctx,
        "bookmarks()",
        &format!("resolving bookmark '{derived}'"),
    )?;
    let mut matches: Vec<ResolvedBookmark> = Vec::new();
    for hit in hits {
        if hit.name != derived && hit.name.replace('/', "-") != derived {
            continue;
        }
        if hit.conflicted {
            return Err(ConflictedBookmark { name: hit.name }.into());
        }
        if !matches.iter().any(|m| m.name == hit.name) {
            matches.push(ResolvedBookmark {
                name: hit.name,
                change_id: hit.change_id,
            });
        }
    }

    if matches.len() > 1 {
        return Err(AmbiguousBookmark {
            derived: derived.to_string(),
            names: matches.into_iter().map(|b| b.name).collect(),
        }
        .into());
    }
    Ok(matches.pop())
}

/// A bookmark with several targets, where the operation needs one.
#[derive(Debug)]
pub struct ConflictedBookmark {
    name: String,
}

impl ConflictedBookmark {
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for ConflictedBookmark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "bookmark '{}' is conflicted; resolve it with `jj bookmark set` before running this \
             operation",
            self.name
        )
    }
}

impl std::error::Error for ConflictedBookmark {}

/// Several clean bookmarks share one sanitized name.
#[derive(Debug)]
pub struct AmbiguousBookmark {
    derived: String,
    names: Vec<String>,
}

impl AmbiguousBookmark {
    pub fn names(&self) -> &[String] {
        &self.names
    }
}

impl fmt::Display for AmbiguousBookmark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "'{}' is ambiguous — these bookmarks all sanitize to it: {}",
            self.derived,
            self.names.join(", ")
        )
    }
}

impl std::error::Error for AmbiguousBookmark {}

/// The kind of change to a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
}

/// A single file change from `jj diff --summary`.
#[derive(Debug, Clone)]
pub struct FileChange {
    pub kind: FileChangeKind,
    pub path: String,
}

/// Parsed result of `jj diff --summary` + `jj diff --stat`.
#[derive(Debug, Clone)]
pub struct DiffSummary {
    pub files: Vec<FileChange>,
    /// The summary line from `--stat`, e.g. "4 files changed, 803 insertions(+), 222 deletions(-)".
    pub stat_line: Option<String>,
}

/// Parse a single `jj diff --summary` line into a `FileChange`.
fn parse_summary_line(line: &str) -> Option<FileChange> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let (kind, rest) = if let Some(rest) = line.strip_prefix("R ") {
        (FileChangeKind::Renamed, rest)
    } else if let Some(rest) = line.strip_prefix("C ") {
        // jj shows copies as C {old => new}; treat as added
        (FileChangeKind::Added, rest)
    } else if let Some(rest) = line.strip_prefix("A ") {
        (FileChangeKind::Added, rest)
    } else if let Some(rest) = line.strip_prefix("M ") {
        (FileChangeKind::Modified, rest)
    } else {
        let rest = line.strip_prefix("D ")?;
        (FileChangeKind::Deleted, rest)
    };
    Some(FileChange {
        kind,
        path: rest.to_string(),
    })
}

/// Get the diff summary and stat for a revision.
pub fn revision_diff_summary(ctx: &RepoContext, change_id: &str) -> Result<DiffSummary> {
    let summary_out = run_jj_read(ctx, &["diff", "--revision", change_id, "--summary"])?;
    let files: Vec<FileChange> = summary_out.lines().filter_map(parse_summary_line).collect();

    let stat_line = run_jj_read(ctx, &["diff", "--revision", change_id, "--stat"])
        .ok()
        .and_then(|out| {
            out.lines()
                .last()
                .filter(|l| l.contains("changed"))
                .map(|l| l.trim().to_string())
        });

    Ok(DiffSummary { files, stat_line })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionBookmarksRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    bookmarks: Vec<String>,
    description: String,
}

const TMPL_REVISION_BOOKMARKS: &str = r#"json({"change_id" => change_id, "bookmarks" => local_bookmarks.map(|b| b.name()), "description" => description}) ++ "\n""#;

/// Bookmarks as `(name, change_id)` pairs.
type BookmarkList = Vec<(String, String)>;

/// A workspace's revision list with the bookmarks found on it.
type WorkspaceChain = (Vec<RevisionInfo>, BookmarkList);

/// The revisions `revset` selects, newest first, with the local bookmarks on
/// them as `(bookmark_name, change_id)`, in one call.
fn revisions_with_bookmarks(
    ctx: &RepoContext,
    revset: &str,
) -> Result<(Vec<RevisionInfo>, BookmarkList)> {
    let stdout = run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            revset,
            "--template",
            TMPL_REVISION_BOOKMARKS,
        ],
    )?;

    parse_workspace_revisions_with_bookmarks(&stdout)
}

/// Parse [`TMPL_REVISION_BOOKMARKS`] output.
///
/// Pure, so its malformed cases are reachable by test. Its output carries both
/// the revision list and the bookmarks `create_or_switch` searches to decide
/// between switching and creating.
fn parse_workspace_revisions_with_bookmarks(
    stdout: &str,
) -> Result<(Vec<RevisionInfo>, BookmarkList)> {
    Ok(split_revision_bookmarks(jj_json::json_lines::<
        RevisionBookmarksRecord,
    >(
        stdout, "workspace revisions"
    )?))
}

/// The one conversion from [`RevisionBookmarksRecord`]s to the revision list
/// and the `(bookmark_name, change_id)` pairs, shared by the default
/// workspace's history query and the per-workspace chains embedded in
/// [`RICH_LIST_TEMPLATE`].
fn split_revision_bookmarks(
    records: impl IntoIterator<Item = RevisionBookmarksRecord>,
) -> (Vec<RevisionInfo>, BookmarkList) {
    let mut revisions = Vec::new();
    let mut bookmarks = Vec::new();

    for record in records {
        bookmarks.extend(
            record
                .bookmarks
                .into_iter()
                .map(|name| (name, record.change_id.clone())),
        );
        revisions.push(RevisionInfo {
            change_id: record.change_id,
            description: record.description.trim_end().to_string(),
        });
    }

    (revisions, bookmarks)
}

/// The revset naming a workspace's working-copy commit: `"<name>"@`.
///
/// **Workspace symbols, not bare change ids.** A *divergent* change id (two
/// visible commits sharing it, which is what concurrent rewrites in separate
/// workspaces produce) does not resolve as a revset
/// (`RevsetResolutionError::DivergentChangeId`)
/// (jj 0.48.0, `lib/src/revset.rs:122-129`), so interpolating the change id from the
/// workspace list would make every enrichment query fail in a repository jj
/// considers usable. A workspace symbol resolves to that workspace's
/// working-copy commit and cannot be ambiguous.
fn workspace_head_revset(name: &str) -> String {
    format!(r#""{}"@"#, escape_revset_string(name))
}

/// Resolve a revset the user wrote (`ji new --revision`) to exactly one full
/// change id, evaluated in `ws` so `@` is that workspace's commit, and under
/// the user's config so the user's own revset aliases apply.
/// Call the method directly so a template alias cannot redirect the result.
pub fn resolve_user_revision(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    revset: &str,
) -> Result<String> {
    let out = run_jj_inner(
        ctx.env(),
        jj_cmd_ws(ctx, ws, OutputMode::Machine)?,
        &[
            "log",
            "--no-graph",
            "--revision",
            revset,
            "--template",
            r#"json({"change_id" => self.change_id()}) ++ "\n""#,
        ],
    )
    .with_context(|| format!("resolving revision {revset}"))?;
    let records = jj_json::json_lines::<ChangeIdRecord>(&out, "user revision")?;
    match records.as_slice() {
        [one] => Ok(one.change_id.clone()),
        _ => Err(RevisionCountError {
            revset: revset.to_string(),
            found: records.len(),
        }
        .into()),
    }
}

/// A user revset that resolved, but to other than one revision.
#[derive(Debug)]
pub struct RevisionCountError {
    revset: String,
    found: usize,
}

impl fmt::Display for RevisionCountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "revision {} must name exactly one revision, found {}",
            self.revset, self.found
        )
    }
}

impl std::error::Error for RevisionCountError {}

#[cfg(test)]
impl RevisionCountError {
    pub(crate) fn for_test(revset: &str, found: usize) -> Self {
        Self {
            revset: revset.to_string(),
            found,
        }
    }
}

/// Return full `change_ids` for all ancestors of `change_id` (inclusive).
pub fn ancestor_ids(ctx: &RepoContext, change_id: &str) -> Result<Vec<String>> {
    let revset = format!("::{change_id}");
    let stdout = run_jj_read(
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
    Ok(
        jj_json::json_lines::<ChangeIdRecord>(&stdout, "ancestor ids")
            .unwrap_or_default()
            .into_iter()
            .map(|record| record.change_id)
            .collect(),
    )
}

/// Read the backend's own Git directory without snapshotting or trimming path bytes.
pub fn git_dir(ctx: &RepoContext) -> Result<PathBuf> {
    read_reconciling(ctx, || git_dir_once(ctx))
}

fn git_dir_once(ctx: &RepoContext) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut cmd = jj_read_cmd(ctx, OutputMode::Machine)?;
    cmd.args(["git", "root"]);
    let output = run_jj_output(ctx.env(), &mut cmd, "git root")?;
    if !output.status.success() {
        return Err(classify_jj_nonzero(&["git", "root"], &output.stderr));
    }
    // Raw path bytes plus exactly one newline
    // (jj 0.48.0, `cli/src/commands/git/root.rs:39-41`). Whitespace in the path is data.
    let bytes = output
        .stdout
        .strip_suffix(b"\n")
        .context("jj git root omitted its newline")?;
    anyhow::ensure!(
        !bytes.is_empty() && !bytes.contains(&0),
        "jj git root returned an invalid path"
    );
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

/// The namespaces a live jj command imports Git refs from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitRefKind {
    /// `refs/heads/<name>`.
    Branch,
    /// `refs/tags/<name>`.
    Tag,
    /// `refs/remotes/<remote>/<name>`.
    RemoteBranch,
}

/// A Git ref as jj names it: `<name>@<remote>`, where the remote of a local
/// branch or tag is `git`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitRef {
    pub kind: GitRefKind,
    pub remote: String,
    pub name: String,
}

/// jj's name for the local Git repository, reserved as a remote name.
const LOCAL_GIT_REMOTE: &str = "git";

impl GitRef {
    /// Parse a full ref name by jj's rules
    /// (jj 0.48.0, `lib/src/git.rs:366-394`). `None` is a ref jj never imports.
    fn parse(full_name: &str) -> Option<Self> {
        let (kind, remote, name) = if let Some(name) = full_name.strip_prefix("refs/heads/") {
            (GitRefKind::Branch, LOCAL_GIT_REMOTE, name)
        } else if let Some(name) = full_name.strip_prefix("refs/tags/") {
            (GitRefKind::Tag, LOCAL_GIT_REMOTE, name)
        } else {
            let (remote, name) = full_name.strip_prefix("refs/remotes/")?.split_once('/')?;
            if remote == LOCAL_GIT_REMOTE {
                return None;
            }
            (GitRefKind::RemoteBranch, remote, name)
        };
        if name == "HEAD" && kind != GitRefKind::Tag {
            return None;
        }
        Some(Self {
            kind,
            remote: remote.to_string(),
            name: name.to_string(),
        })
    }

    fn full_name(&self) -> String {
        let (remote, name) = (&self.remote, &self.name);
        match self.kind {
            GitRefKind::Branch => format!("refs/heads/{name}"),
            GitRefKind::Tag => format!("refs/tags/{name}"),
            GitRefKind::RemoteBranch => format!("refs/remotes/{remote}/{name}"),
        }
    }
}

/// jj's record of one remote or Git-tracking ref. `tracking_target` is present
/// exactly when the ref is tracked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordedRef {
    name: String,
    remote: String,
    #[serde(deserialize_with = "jj_json::optional_commit_ids")]
    target: Vec<Option<String>>,
    #[serde(default)]
    tracking_target: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordedRefsRecord {
    bookmarks: Vec<RecordedRef>,
    tags: Vec<RecordedRef>,
}

const TMPL_RECORDED_REFS: &str =
    r#"json({"bookmarks" => remote_bookmarks, "tags" => remote_tags}) ++ "\n""#;

/// The Git refs `wanted` selects that the next live jj command would import,
/// read without importing them. An import can rewrite commits and leave
/// workspaces stale.
///
/// jj imports a ref whose commit differs from the one it recorded
/// (jj 0.48.0, `lib/src/git.rs:940-1024`), so a branch left behind by a bookmark
/// deleted in jj is not pending, while one Git has moved since is. A remote
/// branch jj knows and does not track is never pending here: moving it leaves
/// it untracked, so no local bookmark comes of it.
///
/// jj also skips a ref that matches its separate `git_refs` record, which no
/// command prints. The two records differ only after an undo or restore of the
/// remote-tracking state, where this can report a ref jj would skip.
///
/// The Git directory belongs to the repository, so one read answers for every
/// workspace, colocated or not. jj is asked for its record only when `wanted`
/// selects something.
pub fn pending_git_refs(
    ctx: &RepoContext,
    wanted: impl Fn(&GitRef) -> bool,
) -> Result<Vec<GitRef>> {
    let git_dir = git_dir(ctx)?;
    // Names alone first: resolving every ref's object would make one ref with a
    // missing object fatal.
    let mut refs: Vec<GitRef> = git_for_each_ref(
        ctx,
        &git_dir,
        "%(refname)",
        &["refs/heads", "refs/tags", "refs/remotes"],
    )?
    .iter()
    .filter_map(|line| GitRef::parse(line))
    .collect();
    refs.retain(wanted);
    if refs.is_empty() {
        return Ok(refs);
    }

    let full_names: Vec<String> = refs.iter().map(GitRef::full_name).collect();
    let full_names: Vec<&str> = full_names.iter().map(String::as_str).collect();
    let candidates: Vec<(GitRef, String)> = git_for_each_ref(
        ctx,
        &git_dir,
        "%(refname) %(objecttype) %(objectname) %(*objecttype) %(*objectname)",
        &full_names,
    )?
    .iter()
    .filter_map(|line| git_ref_commit(line))
    .collect();

    let mut terms: Vec<String> = Vec::new();
    for (git_ref, commit) in &candidates {
        terms.push(format!("present(commit_id({commit}))"));
        if git_ref.kind == GitRefKind::RemoteBranch {
            terms.push(format!(
                "untracked_remote_bookmarks({}, {})",
                exact_bookmark_pattern(&git_ref.name),
                exact_bookmark_pattern(&git_ref.remote)
            ));
        }
    }
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let output = run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &terms.join(" | "),
            "--template",
            TMPL_RECORDED_REFS,
        ],
    )
    .context("reading jj's record of Git refs")?;
    let records = jj_json::json_lines::<RecordedRefsRecord>(&output, "recorded Git refs")?;
    Ok(candidates
        .into_iter()
        .filter(|(git_ref, commit)| {
            !records.iter().any(|record| {
                let recorded = match git_ref.kind {
                    GitRefKind::Tag => &record.tags,
                    GitRefKind::Branch | GitRefKind::RemoteBranch => &record.bookmarks,
                };
                recorded.iter().any(|r| {
                    let untracked =
                        git_ref.kind == GitRefKind::RemoteBranch && r.tracking_target.is_none();
                    r.name == git_ref.name
                        && r.remote == git_ref.remote
                        && (untracked || r.target == [Some(commit.clone())])
                })
            })
        })
        .map(|(git_ref, _)| git_ref)
        .collect())
}

/// One line of the second read in [`pending_git_refs`]: the ref and the commit
/// jj would import it at. jj ignores a ref that leads to no commit.
///
/// Before Git 2.45, `*` peels a nested tag once and leaves a tag id here. jj
/// records only commits, so such a tag counts as pending.
fn git_ref_commit(line: &str) -> Option<(GitRef, String)> {
    let fields: Vec<&str> = line.split(' ').collect();
    let [name, kind, object, peeled_kind, peeled] = fields[..] else {
        return None;
    };
    let commit = match (kind, peeled_kind) {
        ("commit", _) => object,
        ("tag", "commit" | "tag") => peeled,
        _ => return None,
    };
    Some((GitRef::parse(name)?, commit.to_string()))
}

/// The lines `git for-each-ref` prints for `patterns`. Lines that are not UTF-8
/// are skipped: jj cannot import such a name.
fn git_for_each_ref(
    ctx: &RepoContext,
    git_dir: &Path,
    format: &str,
    patterns: &[&str],
) -> Result<Vec<String>> {
    let mut cmd = Command::new("git");
    ctx.env().apply_vars(&mut cmd);
    // `-C` because Git refuses to start in a deleted directory, and ji's own
    // may be gone: a TUI session outlives the workspace it was started in.
    cmd.arg("--no-optional-locks")
        .arg("-C")
        .arg(git_dir)
        .arg("--git-dir")
        .arg(git_dir)
        .arg("for-each-ref")
        .arg(format!("--format={format}"))
        .args(patterns);
    let start = Instant::now();
    let output = cmd.output().context("running git for-each-ref")?;
    crate::subprocess_log::log_git("for-each-ref", start.elapsed());
    anyhow::ensure!(
        output.status.success(),
        "git for-each-ref failed in {}: {}",
        crate::approvals::render_path(git_dir),
        String::from_utf8_lossy(&output.stderr).trim_end()
    );
    Ok(output
        .stdout
        .split(|b| *b == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// Forget a workspace, snapshotting pending edits first. Returns jj's warning lines.
/// Caller must resolve staleness before calling (snapshot fails on stale WC).
pub fn workspace_forget(ctx: &RepoContext, ws: &AssessedWorkspace) -> Result<Vec<String>> {
    snapshot_ws(ctx, ws)?;
    workspace_forget_snapshotted(ctx, ws)
}

/// jj's colocation predicate for the anchor workspace used by `jj_cmd`.
pub fn anchor_colocated(ctx: &RepoContext) -> Result<bool> {
    let output = run_jj_read(ctx, &["git", "colocation", "status"])?;
    let first = output.lines().next().unwrap_or_default();
    if first.starts_with("Workspace '") {
        if first.ends_with("' is currently colocated with Git.") {
            return Ok(true);
        }
        if first.ends_with("' is currently not colocated with Git.") {
            return Ok(false);
        }
    }
    anyhow::bail!("unexpected jj git colocation status output: {output:?}")
}

/// Explicit export uses the user's config but never re-arms the dispatch flag.
pub fn export_git_refs(ctx: &RepoContext) -> Result<Vec<String>> {
    run_jj_warning_lines(
        ctx.env(),
        jj_cmd(ctx, OutputMode::Machine)?,
        &["--quiet", "git", "export"],
    )
}

/// Forget after the caller's explicit snapshot, allowing recovery to be armed
/// between that snapshot and dispatch. Retains the ownership proof and warnings.
pub(crate) fn workspace_forget_snapshotted(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
) -> Result<Vec<String>> {
    let cmd = jj_cmd(ctx, OutputMode::Machine)?;
    crate::workspace_link::ensure_forget_safe(ctx, ws.name(), ForgetRoot::Resolved(ws.root()))?;
    run_jj_mutation_warning_lines(
        ctx,
        cmd,
        &["--quiet", "workspace", "forget", "--", ws.name()],
    )
}

/// Quiet suppresses status and hints, never warnings
/// (jj 0.48.0, `cli/src/ui.rs:490-540`). Preserve every successful stderr line for the caller.
fn run_jj_warning_lines(env: &JjEnv, mut cmd: Command, args: &[&str]) -> Result<Vec<String>> {
    cmd.args(args);
    let output = run_jj_output(env, &mut cmd, &args.join(" "))?;
    if !output.status.success() {
        return Err(classify_jj_nonzero(args, &output.stderr));
    }
    Ok(String::from_utf8_lossy(&output.stderr)
        .split_terminator('\n')
        .map(str::to_string)
        .collect())
}

/// Forget a workspace without snapshotting it first.
///
/// jj does not require the snapshot. Forget keeps the directory but unlinks a
/// colocated `.git` file and prunes Git metadata
/// (jj 0.48.0, `cli/src/commands/workspace/forget.rs:79-122`)
/// (jj 0.48.0, `lib/src/git.rs:2060-2080`).
/// This form is for callers that must
/// *not* fold on-disk state into a revision: an orphaned workspace whose
/// directory is gone, and the creation unwind, which is undoing the very
/// materialization it would otherwise capture.
///
/// The guarantee is narrower than "no residue". Forget auto-abandons the
/// recorded working-copy commit only when it is discardable (empty *and*
/// undescribed), unreferenced, and a head; `jj workspace add --message …`
/// makes that commit described and therefore non-discardable. So this leaves
/// no *fabricated* revision behind; it does not promise the workspace-add
/// commit disappears.
pub fn workspace_forget_without_snapshot(ctx: &RepoContext, name: &str) -> Result<Vec<String>> {
    let cmd = jj_cmd(ctx, OutputMode::Machine)?;
    let entries = list_workspace_entries(ctx).map_err(|e| {
        crate::workspace_link::forget_refusal(
            name,
            format!("could not read the recorded root: {e:#}"),
        )
    })?;
    if let Some(entry) = entries.iter().find(|entry| entry.name == name) {
        let root = entry
            .forget_root_state()
            .map_err(|e| crate::workspace_link::forget_refusal(name, e))?;
        crate::workspace_link::ensure_forget_safe(ctx, name, root)?;
    }
    run_jj_mutation_warning_lines(ctx, cmd, &["--quiet", "workspace", "forget", "--", name])
}

/// Silently override the author of `@` in a workspace directory.
pub(crate) fn metaedit_author_in_workspace(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    author: &str,
) -> Result<()> {
    run_jj_mutation(
        ctx,
        jj_cmd_ws(ctx, ws, OutputMode::Machine)?,
        &["metaedit", "--author", author],
    )?;
    Ok(())
}

/// Read one identity of a workspace's recorded `@`, without snapshotting.
///
/// Reads what jj has already recorded, so a caller that has just moved `@`
/// itself learns the result of its own mutation and nothing else: no pending
/// working-copy edit is folded in by the read.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceHeadRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    pub change_id: String,
    #[serde(deserialize_with = "jj_json::commit_id")]
    pub commit_id: String,
}

const TMPL_WORKSPACE_HEAD: &str =
    r#"json({"change_id" => change_id, "commit_id" => commit_id}) ++ "\n""#;

fn workspace_head_id(ctx: &RepoContext, ws: &AssessedWorkspace) -> Result<WorkspaceHeadRecord> {
    read_reconciling(ctx, || workspace_head_id_once(ctx, ws))
}

fn workspace_head_id_once(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
) -> Result<WorkspaceHeadRecord> {
    let output = run_jj_inner(
        ctx.env(),
        jj_read_cmd_ws(ctx, ws, OutputMode::Machine)?,
        &[
            "log",
            "--no-graph",
            "--revision",
            "@",
            "--template",
            TMPL_WORKSPACE_HEAD,
        ],
    )?;
    jj_json::json_line(&output, "workspace head")
}

/// The stable change id of a workspace's recorded `@`.
///
/// A bare `change_id` template renders the full 32-character identity, and it
/// survives the rewrites (`metaedit`, rebase, squash) that change the commit
/// id, which is what makes it the right handle for a revision ji intends to
/// find again later.
pub fn workspace_head_change_id(ctx: &RepoContext, ws: &AssessedWorkspace) -> Result<String> {
    Ok(workspace_head_id(ctx, ws)?.change_id)
}

#[derive(Debug)]
pub(crate) struct ChangedHead(String);

impl fmt::Display for ChangedHead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "workspace '{}' changed since this operation was planned; please retry",
            self.0
        )
    }
}

impl std::error::Error for ChangedHead {}

const TMPL_WORKSPACE_COMMITS: &str =
    r#"json({"name" => name, "commit_id" => self.target().commit_id()}) ++ "\n""#;

/// Diagnose a failed guarded operand in one read, even for a two-workspace
/// merge. Preserve the original error if we cannot establish a change.
pub(crate) fn guard_failure(
    ctx: &RepoContext,
    heads: &[(&str, &str)],
    error: anyhow::Error,
) -> anyhow::Error {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Head {
        name: String,
        #[serde(deserialize_with = "jj_json::commit_id")]
        commit_id: String,
    }
    if !error
        .downcast_ref::<JjCommandError>()
        .is_some_and(JjCommandError::empty_operand)
    {
        return error;
    }
    let current = run_jj_read(
        ctx,
        &["workspace", "list", "--template", TMPL_WORKSPACE_COMMITS],
    )
    .and_then(|out| jj_json::json_lines::<Head>(&out, "workspace heads"));
    if let Ok(current) = current {
        for &(name, id) in heads {
            if !current.iter().any(|h| h.name == name && h.commit_id == id) {
                return ChangedHead(crate::approvals::render_line(name)).into();
            }
        }
    }
    error
}

/// The exact commit id of a workspace's recorded `@`.
///
/// The counterpart to [`workspace_head_change_id`]: use this when the point is
/// to name *this* revision as it stands, not the evolving change. Restoring a
/// workspace to where it was is exactly that case.
pub fn workspace_head_commit_id(ctx: &RepoContext, ws: &AssessedWorkspace) -> Result<String> {
    Ok(workspace_head_id(ctx, ws)?.commit_id)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionFactsRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    empty: bool,
    parents: usize,
    is_head: bool,
    bookmarks: Vec<String>,
    tags: Vec<String>,
    working_copies: Vec<String>,
    description: String,
}

// Preserve each reference's complete rendering, including remote and conflict
// suffixes (jj 0.48.0, `cli/src/commit_templater.rs:1273-1288`).
const TMPL_REVISION_FACTS: &str = r#"json({"change_id" => change_id, "empty" => empty, "parents" => parents.len(), "is_head" => self.contained_in("heads(all())"), "bookmarks" => bookmarks.map(|b| stringify(b)), "tags" => tags.map(|t| stringify(t)), "working_copies" => working_copies.map(|w| w.name()), "description" => description}) ++ "\n""#;

/// Everything needed to judge one revision's disposability, read in one call.
///
/// Kept as plain data so the *decision* can be made (and tested) without a
/// subprocess: the query lives here, the policy lives with its caller.
#[derive(Debug, Clone)]
pub struct RevisionFacts {
    pub change_id: String,
    /// Modifies no files.
    pub is_empty: bool,
    pub parent_count: usize,
    /// No visible revision descends from it.
    pub is_head: bool,
    /// Bookmarks and tags pointing at it: anything that names it.
    pub refs: Vec<String>,
    /// Workspaces whose working-copy commit this is (`name@`, `@` stripped).
    pub working_copies: Vec<String>,
    pub description: String,
}

/// Read [`RevisionFacts`] for a change id, or `None` if it is not visible.
///
/// The revset is wrapped in `present()`, which maps a missing revision to the
/// empty set (it also suppresses a workspace without a working copy, which a
/// change id never names): an abandoned or never-created change reads as
/// `None`, while a **divergent** change id still errors, because `present()`
/// re-raises that (jj 0.48.0, `lib/src/revset.rs:3154-3176`). Uniqueness therefore needs
/// no separate check here: jj refuses to resolve a divergent symbol at all,
/// and a caller that must not act on an ambiguous revision gets an error
/// rather than one arbitrary match.
pub fn revision_facts(ctx: &RepoContext, change_id: &str) -> Result<Option<RevisionFacts>> {
    let revset = format!("present({change_id})");
    let stdout = run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &revset,
            "--template",
            TMPL_REVISION_FACTS,
        ],
    )?;
    Ok(
        jj_json::json_opt_line::<RevisionFactsRecord>(&stdout, "revision facts")?.map(|record| {
            RevisionFacts {
                change_id: record.change_id,
                is_empty: record.empty,
                parent_count: record.parents,
                is_head: record.is_head,
                refs: record.bookmarks.into_iter().chain(record.tags).collect(),
                working_copies: record.working_copies,
                // Normalize exactly one trailing newline, preserving authored blank lines
                // for the creation unwind's exact description comparison.
                description: record
                    .description
                    .strip_suffix('\n')
                    .unwrap_or(&record.description)
                    .to_string(),
            }
        }),
    )
}

/// Create a merge commit (multiple parents) in a specific workspace.
/// Uses `current_dir(ws.root())` so the workspace's `@` is updated.
/// Returns the change-id of the newly created merge revision.
///
/// Each parent requires the planned commits in jj's own view, after
/// its working-copy snapshot. A retry uses the same operands.
///
/// The workspace check is the builder's identity proof, not `Path::exists()`,
/// which would collapse every metadata error into "directory missing"; the
/// proof answers a stronger question and names the workspace when it fails.
pub fn new_merge(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    expected: &crate::jj_utils::WorkspaceHeadInfo,
    other: Option<(&AssessedWorkspace, &crate::jj_utils::WorkspaceHeadInfo)>,
    parents: &[MutationRev],
    msg: &str,
    author: Option<&str>,
) -> Result<String> {
    let mut heads = vec![(ws.name(), expected.actual_commit.as_str())];
    if let Some((target, head)) = other {
        heads.push((target.name(), head.actual_commit.as_str()));
    }
    crate::mutation_rev::refuse_id_shaped_refs(ctx)?;
    guarded_new(ctx, ws, &heads, parents, msg, author)?;
    workspace_head_change_id(ctx, ws).context(crate::jj_utils::AfterChange)
}

/// Create a commit only if jj still sees every planned workspace head.
pub(crate) fn guarded_new(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    heads: &[(&str, &str)],
    parents: &[MutationRev],
    msg: &str,
    author: Option<&str>,
) -> Result<()> {
    let operands = parents
        .iter()
        .map(|p| p.guarded(heads))
        .collect::<Result<Vec<_>>>()?;
    let mut args = vec!["new", "--message", msg, "--"];
    args.extend(operands.iter().map(String::as_str));
    run_jj_ws_live(ctx, ws, &args, || {
        crate::mutation_rev::refuse_id_shaped_refs(ctx)
    })
    .map_err(|e| guard_failure(ctx, heads, e))?;
    if let Some(a) = author {
        metaedit_author_in_workspace(ctx, ws, a).context(crate::jj_utils::AfterChange)?;
    }
    Ok(())
}

pub fn new_on_in_workspace(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    revision: &MutationRev,
    msg: &str,
    author: Option<&str>,
) -> Result<()> {
    run_jj_mutation(
        ctx,
        jj_cmd_ws(ctx, ws, OutputMode::Machine)?,
        &["new", "--message", msg, "--", revision.as_arg()],
    )?;
    if let Some(a) = author {
        metaedit_author_in_workspace(ctx, ws, a)?;
    }
    Ok(())
}

/// Rebase `source_revset` and its descendants onto `onto`.
///
/// Runs `jj rebase --source <revset> --onto <onto>`.
pub fn rebase_source(
    ctx: &RepoContext,
    source: &[MutationRev],
    onto: &MutationRev,
) -> Result<String> {
    anyhow::ensure!(!source.is_empty(), "rebase: no source revisions");
    let source = crate::mutation_rev::union(source);
    let cmd = jj_cmd(ctx, OutputMode::Machine)?;
    run_jj_mutation(
        ctx,
        cmd,
        &["rebase", "--source", &source, "--onto", onto.as_arg()],
    )
}

/// Squash revisions from `from_revset` into `into_rev`.
///
/// Runs `jj squash --from <revset> --into <rev> --message <msg>`.
pub fn squash_into(
    ctx: &RepoContext,
    from: &[MutationRev],
    into: &MutationRev,
    message: &str,
    transfer_source: Option<(&str, &str)>,
) -> Result<String> {
    anyhow::ensure!(!from.is_empty(), "squash: no source revisions");
    let range = crate::mutation_rev::union(from);
    let mut into = into.as_arg().to_owned();
    let mut from = format!("({range}) ~ {into}");
    let source_name = transfer_source.map(|(name, _)| name);
    if let Some(held) = crate::jj_utils::workspace_ancestors(ctx, source_name)? {
        // If anyone uses even one member, the intersection's ancestors
        // include root. Subtracting their descendants empties both operands.
        let exclude = format!(" ~ ((::(({range}) & {held}))::)");
        from.push_str(&exclude);
        into.push_str(&exclude);
    }
    // The source of a transfer stays registered, and has to be where it was
    // when the range was read.
    let source: Vec<_> = transfer_source.into_iter().collect();
    let guard = crate::mutation_rev::only_while_on(&source)?;
    from.push_str(&guard);
    into.push_str(&guard);
    run_jj_mutation(
        ctx,
        jj_cmd(ctx, OutputMode::Machine)?,
        &[
            "squash",
            "--from",
            &from,
            "--into",
            &into,
            "--message",
            message,
        ],
    )
    .map_err(|e| guard_failure(ctx, &source, e))
}

/// Fetch `(change_id, full_description)` pairs for a revset.
///
/// Returns newest-first (jj log default order), with descriptions decoded from JSON.
pub fn revision_descriptions(ctx: &RepoContext, revset: &str) -> Result<Vec<(String, String)>> {
    let template = TMPL_ID_DESC;
    let stdout = run_jj_read(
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
    Ok(id_desc_records(&stdout)?
        .into_iter()
        .map(|record| (record.change_id, record.description.trim_end().to_string()))
        .collect())
}

/// Find which candidate workspace's head is the closest ancestor of the source.
/// Returns the `change_id` of the closest ancestor, or None.
///
/// Repository identity propagates, and so does a failed or unparsable query.
///
/// Everything fails closed *here*: a query that did not run is not an answer,
/// and a value that is not a change id is corruption. The *call sites* (three
/// dialog-open paths in `src/tui/mod.rs`) take the result with
/// `.ok().flatten()`, so a refusal degrades to "no suggested default" and the
/// dialog falls back to `default` or the first target. That is acceptable
/// because the result is only a suggestion the user confirms; what must not
/// happen is an unvalidated string being matched against the target list.
pub fn closest_ancestor_workspace(
    ctx: &RepoContext,
    source_change_id: &str,
    candidate_ids: &[&str],
) -> Result<Option<String>> {
    ctx.ensure_current()?;
    if candidate_ids.is_empty() {
        return Ok(None);
    }
    let candidates = candidate_ids.join(" | ");
    let revset = format!("({candidates}) & ::{source_change_id}");
    let out = run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--limit",
            "1",
            "--revision",
            &revset,
            "--template",
            TMPL_CHANGE_ID,
        ],
    )
    .context("looking for the closest ancestor workspace")?;
    Ok(
        jj_json::json_opt_line::<ChangeIdRecord>(&out, "closest ancestor workspace")?
            .map(|record| record.change_id),
    )
}

/// Run `jj split --revision <change_id>` interactively.
/// Takes over the terminal (diff editor). Must be called after TUI exit.
pub fn split_revision(ctx: &RepoContext, change_id: &str) -> Result<()> {
    // Live policy: interactive diff editor needs the working copy.
    // `OutputMode::Interactive`: this output is the user's terminal session, so
    // jj's own color policy applies rather than ji's machine-parsing one.
    let status = jj_cmd_wc(ctx, OutputMode::Interactive)?
        .args(["split", "--revision", change_id])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()
        .context("failed to run jj split")?;
    if !status.success() {
        anyhow::bail!("jj split failed with {status}");
    }
    Ok(())
}

/// Check a revision count against the destructive-operation safety cap.
///
/// Callers that destroy a workspace before abandoning its revisions must call
/// this *first*: `abandon_revisions` also enforces the cap, but by then the
/// workspace is already forgotten and the failure is unrecoverable.
pub fn ensure_abandon_cap(count: usize) -> Result<()> {
    if count > MAX_DESTRUCTIVE_REVISIONS {
        anyhow::bail!(
            "refusing to abandon {count} revisions (safety cap is \
             {MAX_DESTRUCTIVE_REVISIONS}). \
             This likely indicates a bug in revision selection."
        );
    }
    Ok(())
}

/// Abandon revisions. Enforces the safety cap as a backstop; callers that
/// forget a workspace first check it earlier via [`ensure_abandon_cap`].
pub fn abandon_revisions(
    ctx: &RepoContext,
    revs: &[MutationRev],
    empty_commit: Option<&str>,
) -> Result<()> {
    if revs.is_empty() {
        return Ok(());
    }
    ensure_abandon_cap(revs.len())?;
    let mut guarded = format!("({})", crate::mutation_rev::union(revs));
    if let Some(id) = empty_commit {
        // A rewrite no longer selects the exact commit we found empty.
        guarded.push_str(" & ");
        guarded.push_str(MutationRev::commit(id)?.as_arg());
    }
    if let Some(held) = crate::jj_utils::workspace_ancestors(ctx, None)? {
        guarded.push_str(" ~ ");
        guarded.push_str(&held);
    }
    run_jj_mutation(
        ctx,
        jj_cmd(ctx, OutputMode::Machine)?,
        &["abandon", "--", &guarded],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Stale working copy detection
// ---------------------------------------------------------------------------

/// Check if an error indicates a stale working copy.
pub fn is_stale_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    msg.contains("The working copy is stale")
        || msg.contains("Could not read working copy's operation")
}

/// [`is_stale_error`] over every message in `err`'s chain, for an error whose
/// jj diagnosis sits below added context.
pub fn error_chain_is_stale(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| is_stale_error(&anyhow::anyhow!(cause.to_string())))
}

/// Check whether the working copy is stale by running a lightweight command
/// without `--ignore-working-copy` (Live policy: must probe live WC state).
///
/// (`--no-graph` is not a `jj status` flag; passing it made this exit 2 at
/// argument parsing, so the check silently always returned `false`. Same bug
/// as the sibling `is_workspace_stale`.)
/// Fallible because the builder is: a `bool` has no channel for "this is not
/// the repository this operation anchored to", which must not read as "not
/// stale". A spawn failure still reads as `false`, since that is a display
/// concern.
pub fn is_working_copy_stale(ctx: &RepoContext) -> Result<StaleProbe> {
    let output = run_jj_output(
        ctx.env(),
        jj_cmd_wc(ctx, OutputMode::Machine)?.args(["status", "--no-pager", "--quiet"]),
        "status (stale check)",
    );
    Ok(classify_stale_status(output))
}

/// What a staleness probe established about one working copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaleProbe {
    Stale,
    /// `jj status` exited cleanly.
    Fresh,
    /// jj ran and failed for another reason, or could not run: no evidence
    /// either way.
    Unknown,
}

/// Classify a `jj status` probe: stale by jj's own diagnosis, fresh only on a
/// clean exit, unknown otherwise.
fn classify_stale_status(output: io::Result<std::process::Output>) -> StaleProbe {
    match output {
        Ok(out) if out.status.success() => StaleProbe::Fresh,
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("The working copy is stale")
                || stderr.contains("Could not read working copy's operation")
            {
                StaleProbe::Stale
            } else {
                StaleProbe::Unknown
            }
        }
        Err(_) => StaleProbe::Unknown,
    }
}

/// Attempt to resolve a stale working copy (default workspace via --repository).
/// Live policy: purpose is to fix the WC.
pub fn update_stale(ctx: &RepoContext) -> Result<String> {
    run_jj_inner(
        ctx.env(),
        jj_cmd_wc(ctx, OutputMode::Machine)?,
        &["workspace", "update-stale"],
    )
}

/// Check if a specific workspace's working copy is stale.
/// Live policy: must probe live WC state.
///
/// Load-bearing side effect: the live `jj status` snapshots the workspace's
/// pending working-copy edits. The TUI's `refresh()` runs this probe before
/// rebuilding its workspace list precisely so that list-derived dialog data
/// (revisions, bookmarks, change ids) reflects post-snapshot reality. Do not
/// add `--ignore-working-copy` here: a stale-check structurally cannot use
/// it, and the snapshot side effect is relied upon.
/// (`--no-graph` is not a `jj status` flag; passing it made the whole probe
/// exit 2 at argument parsing: no staleness detection, no snapshot.)
///
/// Fallible for the same reason as [`is_working_copy_stale`]: "this is not
/// this repository's workspace" must not read as "not stale".
///
/// A missing directory arrives from `ensure_workspace` as `MissingRoot` and
/// refuses rather than reporting "not stale": a *registered* workspace whose
/// directory vanished is not a clean one. Callers that tolerate a missing root
/// decide that before they build a handle.
pub fn is_workspace_stale(ctx: &RepoContext, ws: &AssessedWorkspace) -> Result<StaleProbe> {
    let output = run_jj_output(
        ctx.env(),
        jj_cmd_ws_wc(ctx, ws, OutputMode::Machine)?.args(["status", "--no-pager", "--quiet"]),
        "status (workspace stale check)",
    );
    Ok(classify_stale_status(output))
}

/// Fix a specific workspace's stale working copy.
/// Live policy: purpose is to fix the WC.
/// Relies on the builder's identity proof rather than `Path::exists()`, as
/// [`new_merge`] does; this one *materializes files*, so a permissive check
/// would be especially costly here.
pub fn update_workspace_stale(ctx: &RepoContext, ws: &AssessedWorkspace) -> Result<String> {
    run_jj_inner(
        ctx.env(),
        jj_cmd_ws_wc(ctx, ws, OutputMode::Machine)?,
        &["workspace", "update-stale"],
    )
}

/// Batch check: which workspaces have stale working copies?
///
/// Fails on the first workspace it cannot classify rather than reporting a
/// short list: this feeds a post-operation report about which workspaces need
/// `jj workspace update-stale`, and a name silently missing from that list is
/// indistinguishable from a name that does not belong on it.
///
/// An [`AssessedWorkspace`] has a resolved root by construction, so "jj could
/// not resolve this root" is decided upstream, where the handle is built.
pub fn stale_workspace_names(
    ctx: &RepoContext,
    workspaces: &[AssessedWorkspace],
) -> Result<Vec<String>> {
    let mut stale = Vec::new();
    for workspace in workspaces {
        if is_workspace_stale(ctx, workspace)? == StaleProbe::Stale {
            stale.push(workspace.name().to_string());
        }
    }
    Ok(stale)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkingCopiesRecord {
    working_copies: Vec<String>,
}

const TMPL_WORKING_COPIES: &str =
    r#"json({"working_copies" => working_copies.map(|w| w.name())}) ++ "\n""#;

/// Find workspace names whose head is a descendant of the given revset.
pub fn workspaces_in_descendants(ctx: &RepoContext, revset: &str) -> Result<Vec<String>> {
    let full_revset = format!("({revset})::");
    let output = run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &full_revset,
            "--template",
            TMPL_WORKING_COPIES,
        ],
    )?;
    Ok(
        jj_json::json_lines::<WorkingCopiesRecord>(&output, "workspaces in descendants")?
            .into_iter()
            .flat_map(|record| record.working_copies)
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// Stale workspace diff
// ---------------------------------------------------------------------------

/// Summary of differences between the actual files on disk and what jj expects
/// `@` to contain at the current operation.
#[derive(Debug, Default)]
pub struct StaleDiff {
    /// Immutable tree used by the preview and every deferred save.
    pub commit_id: String,
    /// Directories whose contents could not be enumerated; the scan is incomplete.
    pub skipped_directories: Vec<SkippedDirectory>,
    /// Entries whose types cannot be exported as file-content diffs.
    pub unsupported: Vec<(String, &'static str)>,
    /// Files present on disk with different content than jj expects.
    pub modified: Vec<String>,
    /// Files present on disk but not tracked by jj at `@`.
    pub disk_only: Vec<String>,
    /// Files jj expects at `@` but missing from disk.
    pub jj_only: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedDirectory {
    pub path: String,
    pub error: String,
}

pub(crate) fn skipped_directories_notice(skipped: &[SkippedDirectory]) -> String {
    if skipped.is_empty() {
        return String::new();
    }
    format!(
        "Incomplete scan; skipped directories:\n{}",
        skipped
            .iter()
            .map(|dir| format!("{}: {}", dir.path, dir.error))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

impl StaleDiff {
    pub fn is_complete(&self) -> bool {
        self.skipped_directories.is_empty()
    }

    /// One-line summary, e.g. "2 modified, 1 added on disk, 0 missing".
    pub fn summary(&self) -> String {
        let mut summary = format!(
            "{} modified, {} added on disk, {} missing from disk, {} unsupported",
            self.modified.len(),
            self.disk_only.len(),
            self.jj_only.len(),
            self.unsupported.len(),
        );
        if !self.is_complete() {
            summary.push_str("; incomplete scan");
        }
        summary
    }
}

/// Compare the actual files on disk in a stale workspace against what jj thinks
/// `@` should contain (at the current operation, ignoring the working copy).
pub fn stale_workspace_diff(ctx: &RepoContext, ws: &AssessedWorkspace) -> Result<StaleDiff> {
    stale_workspace_diff_inner(ctx, ws, None)
}

/// Where a background diff reports, and the flag that asks it to stop.
struct DiffProgress<'a> {
    tx: &'a std::sync::mpsc::Sender<StaleDiffMsg>,
    cancel: &'a std::sync::atomic::AtomicBool,
}

impl DiffProgress<'_> {
    /// Report `msg`, or stop when the receiver is gone: nobody is waiting
    /// for the result.
    fn send(&self, msg: StaleDiffMsg) -> Result<()> {
        self.tx
            .send(msg)
            .map_err(|_| anyhow::anyhow!("the diff was cancelled: nothing is waiting for it"))
    }

    /// Stop if the user left the dialog.
    fn check(&self) -> Result<()> {
        if self.cancel.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("the diff was cancelled");
        }
        Ok(())
    }
}

/// Progress message from a background stale-diff computation.
pub enum StaleDiffMsg {
    /// Total number of jj-tracked files to check.
    Total(usize),
    /// Number of files checked so far.
    Checked(usize),
    /// Computation finished (success or failure).
    Done(Result<StaleDiff>),
}

/// Run [`stale_workspace_diff`] on a background thread, sending progress via `tx`.
///
/// Takes both by value because the thread outlives the caller's borrows; the
/// identity check still happens on the worker thread, immediately before each
/// jj call, so moving the handle across the boundary does not move the guard.
///
/// `cancel` is checked for every tracked file and every entry of the
/// directory traversal that follows, which sends no progress and can walk a
/// large untracked tree; a set flag ends the diff with a cancellation error.
/// A progress send that fails ends it too.
pub fn stale_workspace_diff_threaded(
    ctx: RepoContext,
    ws: AssessedWorkspace,
    tx: std::sync::mpsc::Sender<StaleDiffMsg>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let progress = DiffProgress {
        tx: &tx,
        cancel: &cancel,
    };
    let result = stale_workspace_diff_inner(&ctx, &ws, Some(&progress));
    // Nobody may be listening any more; the result is then nobody's.
    let _ = tx.send(StaleDiffMsg::Done(result));
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TrackedEntry {
    pub path: String,
    #[serde(rename = "type")]
    pub file_type: String,
}

const TRACKED_FILES_TEMPLATE: &str = r#"json({"path" => path, "type" => file_type}) ++ "\n""#;

fn parse_tracked_files(output: &str) -> Result<Vec<TrackedEntry>> {
    let entries: Vec<TrackedEntry> = jj_json::json_lines(output, "tracked files")?;
    for entry in &entries {
        anyhow::ensure!(
            matches!(
                entry.file_type.as_str(),
                "file" | "symlink" | "tree" | "git-submodule" | "conflict"
            ),
            "unknown tracked file type: {:?}",
            entry.file_type
        );
    }
    Ok(entries)
}

/// List the files jj tracks at `@` in a workspace (workspace-relative paths).
/// Read policy: reflects the last snapshot, never triggers one.
pub fn tracked_files(ctx: &RepoContext, ws: &AssessedWorkspace) -> Result<Vec<TrackedEntry>> {
    tracked_files_at(ctx, ws, "@")
}

/// List entries in one recorded tree without snapshotting the disk.
pub(crate) fn tracked_files_at(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    revision: &str,
) -> Result<Vec<TrackedEntry>> {
    read_reconciling(ctx, || tracked_files_at_once(ctx, ws, revision))
}

fn tracked_files_at_once(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    revision: &str,
) -> Result<Vec<TrackedEntry>> {
    let output = run_jj_output(
        ctx.env(),
        jj_read_cmd_ws(ctx, ws, OutputMode::Machine)?
            .stdin(std::process::Stdio::null())
            .args([
                "file",
                "list",
                "--revision",
                revision,
                "--template",
                TRACKED_FILES_TEMPLATE,
            ]),
        &format!("file list --revision {revision} --template <tracked entries>"),
    )
    .context("failed to run jj file list")?;
    if !output.status.success() {
        return Err(JjCommandError::new(&["file", "list"], &output.stderr).into());
    }
    let stdout = String::from_utf8(output.stdout).context("invalid utf-8 in file list")?;
    parse_tracked_files(&stdout)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaleDiffKind {
    Modified,
    DiskOnly,
    JjOnly,
    Unsupported { reason: &'static str },
}

enum DiskFile {
    Absent,
    Regular(std::fs::File),
    Unsupported(&'static str),
}

#[cfg(test)]
thread_local! {
    static STALE_DISK_READ_OBSERVER: std::cell::Cell<Option<fn(&str)>> = const { std::cell::Cell::new(None) };
}

/// Open and classify without reading content, rejecting links and blocking FIFOs.
fn open_stale_disk_file(ctx: &RepoContext, ws: &AssessedWorkspace, rel: &str) -> Result<DiskFile> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
    use rustix::io::Errno;

    anyhow::ensure!(
        !rel.is_empty()
            && Path::new(rel)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
        "invalid workspace-relative file path: {rel:?}"
    );
    let root = ctx.open_workspace_root(ws)?;
    let fd = match openat(
        &root,
        rel,
        OFlags::RDONLY | OFlags::NOFOLLOW_ANY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(DiskFile::Absent),
        Err(Errno::LOOP) => return Ok(DiskFile::Unsupported("symbolic link")),
        Err(Errno::NOTDIR | Errno::NXIO | Errno::NODEV) => {
            return Ok(DiskFile::Unsupported("file type changed"));
        }
        Err(e) => return Err(anyhow::Error::new(e).context(format!("failed to open {rel}"))),
    };
    if FileType::from_raw_mode(fstat(&fd)?.st_mode) != FileType::RegularFile {
        return Ok(DiskFile::Unsupported("file type changed"));
    }
    Ok(DiskFile::Regular(std::fs::File::from(fd)))
}

pub(crate) struct StaleFileContent {
    pub kind: Option<StaleDiffKind>,
    pub jj: Vec<u8>,
    pub disk: Vec<u8>,
}

/// The same type and content rules apply at preview time and at save time.
/// The entry comes from the immutable commit named by `commit_id`.
pub(crate) fn stale_file_content(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    commit_id: &str,
    entry: Option<&TrackedEntry>,
    rel: &str,
) -> Result<StaleFileContent> {
    let disk = open_stale_disk_file(ctx, ws, rel)?;
    let unsupported = match (entry.map(|e| e.file_type.as_str()), &disk) {
        (Some("symlink"), _) | (_, DiskFile::Unsupported("symbolic link")) => Some("symbolic link"),
        (Some("tree" | "git-submodule"), _) => Some("file type changed"),
        (_, DiskFile::Unsupported(reason)) => Some(*reason),
        _ => None,
    };
    if let Some(reason) = unsupported {
        return Ok(StaleFileContent {
            kind: Some(StaleDiffKind::Unsupported { reason }),
            jj: Vec::new(),
            disk: Vec::new(),
        });
    }
    let jj = if entry.is_some() {
        file_show_raw(ctx, ws, commit_id, rel)?
    } else {
        Vec::new()
    };
    let (kind, disk) = match disk {
        DiskFile::Regular(mut file) => {
            use std::io::Read;
            #[cfg(test)]
            STALE_DISK_READ_OBSERVER.with(|observer| {
                if let Some(before_read) = observer.get() {
                    before_read(rel);
                }
            });
            let mut disk = Vec::new();
            file.read_to_end(&mut disk)
                .with_context(|| format!("failed to read {rel}"))?;
            let kind = if entry.is_none() {
                Some(StaleDiffKind::DiskOnly)
            } else if jj != disk {
                Some(StaleDiffKind::Modified)
            } else {
                None
            };
            (kind, disk)
        }
        DiskFile::Absent => (entry.map(|_| StaleDiffKind::JjOnly), Vec::new()),
        DiskFile::Unsupported(_) => unreachable!("unsupported types returned above"),
    };
    Ok(StaleFileContent { kind, jj, disk })
}

impl StaleDiff {
    fn record(&mut self, path: String, kind: Option<StaleDiffKind>) {
        match kind {
            Some(StaleDiffKind::Modified) => self.modified.push(path),
            Some(StaleDiffKind::DiskOnly) => self.disk_only.push(path),
            Some(StaleDiffKind::JjOnly) => self.jj_only.push(path),
            Some(StaleDiffKind::Unsupported { reason }) => self.unsupported.push((path, reason)),
            None => {}
        }
    }
}

fn stale_workspace_diff_inner(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    progress: Option<&DiffProgress<'_>>,
) -> Result<StaleDiff> {
    use rustix::fs::{Dir, FileType, Mode, OFlags, openat};
    use std::collections::HashSet;

    let commit_id = workspace_head_id(ctx, ws)?.commit_id;
    let entries = tracked_files_at(ctx, ws, &commit_id)?;
    let jj_set: HashSet<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    let excluded_dirs: HashSet<&str> = entries
        .iter()
        .filter(|e| matches!(e.file_type.as_str(), "tree" | "git-submodule"))
        .map(|e| e.path.as_str())
        .collect();
    let files: Vec<_> = entries
        .iter()
        .filter(|e| !matches!(e.file_type.as_str(), "tree" | "git-submodule"))
        .collect();
    if let Some(progress) = progress {
        progress.send(StaleDiffMsg::Total(files.len()))?;
    }
    let mut diff = StaleDiff {
        commit_id,
        ..StaleDiff::default()
    };
    for (i, entry) in files.iter().enumerate() {
        if let Some(progress) = progress {
            progress.check()?;
        }
        let content = stale_file_content(ctx, ws, &diff.commit_id, Some(entry), &entry.path)?;
        diff.record(entry.path.clone(), content.kind);
        if let Some(progress) = progress {
            progress.send(StaleDiffMsg::Checked(i + 1))?;
        }
    }

    // Enumerate through directory descriptors too: a replaced intermediate
    // directory must neither redirect traversal nor supply another tree's files.
    let mut dirs = vec![std::path::PathBuf::from(".")];
    while let Some(dir) = dirs.pop() {
        let root = ctx.open_workspace_root(ws)?;
        let fd = match openat(
            &root,
            &dir,
            OFlags::RDONLY
                | OFlags::DIRECTORY
                | OFlags::NOFOLLOW_ANY
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(error) => {
                diff.skipped_directories.push(SkippedDirectory {
                    path: dir.display().to_string(),
                    error: error.to_string(),
                });
                continue;
            }
        };
        let directory = match Dir::read_from(&fd) {
            Ok(directory) => directory,
            Err(error) => {
                diff.skipped_directories.push(SkippedDirectory {
                    path: dir.display().to_string(),
                    error: error.to_string(),
                });
                continue;
            }
        };
        for entry in directory {
            if let Some(progress) = progress {
                progress.check()?;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    diff.skipped_directories.push(SkippedDirectory {
                        path: dir.display().to_string(),
                        error: error.to_string(),
                    });
                    break;
                }
            };
            let name = entry.file_name().to_string_lossy();
            if matches!(name.as_ref(), "." | ".." | ".jj" | ".git" | ".ji") {
                continue;
            }
            let path = if dir == Path::new(".") {
                std::path::PathBuf::from(name.as_ref())
            } else {
                dir.join(name.as_ref())
            };
            let rel = path.to_string_lossy().into_owned();
            if entry.file_type() == FileType::Directory {
                if !excluded_dirs.contains(rel.as_str()) {
                    dirs.push(path);
                }
            } else if !jj_set.contains(rel.as_str()) {
                // A disk-only preview needs the opened type, not the contents.
                let kind = match open_stale_disk_file(ctx, ws, &rel)? {
                    DiskFile::Regular(_) => Some(StaleDiffKind::DiskOnly),
                    DiskFile::Absent => None,
                    DiskFile::Unsupported(reason) => Some(StaleDiffKind::Unsupported { reason }),
                };
                diff.record(rel, kind);
            }
        }
    }
    diff.modified.sort();
    diff.disk_only.sort();
    diff.jj_only.sort();
    diff.unsupported.sort();
    diff.skipped_directories.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(diff)
}

// File arguments are filesets (jj 0.48.0, `cli/src/commands/file/show.rs:94`).
// A root-file literal selects one entry even when its name resembles a pattern.
fn literal_file_fileset(rel_path: &str) -> String {
    format!(r#"root-file:"{}""#, escape_revset_string(rel_path))
}

/// Get raw regular-file content from the previewed commit without snapshotting.
/// Callers must check its typed file-list entry before calling.
fn file_show_raw(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    commit_id: &str,
    rel_path: &str,
) -> Result<Vec<u8>> {
    read_reconciling(ctx, || file_show_raw_once(ctx, ws, commit_id, rel_path))
}

fn file_show_raw_once(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    commit_id: &str,
    rel_path: &str,
) -> Result<Vec<u8>> {
    let output = run_jj_output(
        ctx.env(),
        jj_read_cmd_ws(ctx, ws, OutputMode::Machine)?.args([
            "file",
            "show",
            "--revision",
            commit_id,
            "--template",
            "",
            "--",
            &literal_file_fileset(rel_path),
        ]),
        &format!(
            "file show --revision {commit_id} --template '' -- {}",
            literal_file_fileset(rel_path)
        ),
    )
    .with_context(|| format!("failed to run jj file show for {rel_path}"))?;
    if !output.status.success() {
        return Err(JjCommandError::new(&["file", "show"], &output.stderr))
            .with_context(|| format!("jj file show failed for {rel_path}"));
    }
    Ok(output.stdout)
}

// ---------------------------------------------------------------------------
// Hook variable construction
// ---------------------------------------------------------------------------

/// Variables available for workspace-path template expansion (pre-creation).
///
/// Takes the context and stays infallible: it spawns nothing and only formats
/// paths. The guard belongs at the hook runner that consumes these, not here.
pub fn path_vars(ctx: &RepoContext, bookmark: &str, repo_name: &str) -> HookVars {
    let sanitized = bookmark.replace('/', "-");

    let mut vars = HookVars::new();
    vars.insert("home".into(), std::env::var("HOME").unwrap_or_default());
    vars.insert("repo".into(), repo_name.to_string());
    vars.insert("bookmark".into(), sanitized);
    vars.insert(
        "default_workspace_path".into(),
        ctx.root().to_string_lossy().to_string(),
    );
    vars
}

pub fn hook_vars(
    ctx: &RepoContext,
    ws_path: &Path,
    ws_name: &str,
    bookmark: &str,
    repo_name: &str,
) -> Result<HookVars> {
    let mut vars = path_vars(ctx, bookmark, repo_name);

    // Use the workspace name revset (e.g. "feature-ws@") to get its change_id
    let change_id = run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &format!(r#""{}"@"#, escape_revset_string(ws_name)),
            "--template",
            TMPL_CHANGE_ID,
        ],
    )?;

    vars.insert(
        "workspace_path".into(),
        ws_path.to_string_lossy().to_string(),
    );
    vars.insert("workspace_name".into(), ws_name.to_string());
    vars.insert(
        "change_id".into(),
        jj_json::json_line::<ChangeIdRecord>(&change_id, "hook variables")?.change_id,
    );
    Ok(vars)
}

// ---------------------------------------------------------------------------
// Progress parent workspace
// ---------------------------------------------------------------------------

/// Find the last common ancestor of two revisions.
pub fn last_common_ancestor(ctx: &RepoContext, id_a: &str, id_b: &str) -> Result<String> {
    let revset = format!("latest(fork_point({id_a} | {id_b}))");
    let output = run_jj_read(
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
    Ok(
        jj_json::json_opt_line::<ChangeIdRecord>(&output, "last common ancestor")?
            .map(|record| record.change_id)
            .unwrap_or_default(),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShortestChangeIdRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    shortest: String,
}

const TMPL_SHORTEST_CHANGE_ID: &str =
    r#"json({"change_id" => change_id, "shortest" => stringify(change_id.shortest())}) ++ "\n""#;

/// Resolve full change IDs to their shortest unambiguous prefixes.
///
/// Returns a map from full change ID → shortest prefix.  IDs that fail to
/// resolve (e.g. empty or invalid) are silently omitted from the result.
///
/// A display read under the user's config, not an isolated one: jj resolves a
/// typed prefix within the user's `revsets.short-prefixes` (default
/// `revsets.log`) (jj 0.48.0, `frontend/src/workspace_env.rs:318-322`), so only
/// a prefix computed there names the same commit when the user types it. The
/// answer is restricted to the ids asked about, so a user alias that renders
/// another revision drops entries rather than adding them.
///
/// Repository identity propagates; a failed query still yields an empty map.
/// The prefixes shorten ids the user reads, and every consumer already falls
/// back to the full id, so an empty map degrades the display and nothing else.
pub fn shortest_change_ids(ctx: &RepoContext, ids: &[&str]) -> Result<HashMap<String, String>> {
    ctx.ensure_current()?;
    let unique: Vec<&str> = {
        let mut seen = HashSet::new();
        ids.iter()
            .filter(|id| !id.is_empty() && seen.insert(**id))
            .copied()
            .collect()
    };
    if unique.is_empty() {
        return Ok(HashMap::new());
    }
    let revset = unique
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" | ");
    let Ok(output) = run_jj(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &revset,
            "--template",
            TMPL_SHORTEST_CHANGE_ID,
        ],
    ) else {
        return Ok(HashMap::new());
    };
    let asked: HashSet<&str> = unique.iter().copied().collect();
    Ok(
        jj_json::json_lines::<ShortestChangeIdRecord>(&output, "shortest change ids")
            .unwrap_or_default()
            .into_iter()
            .filter(|record| asked.contains(record.change_id.as_str()))
            .map(|record| (record.change_id, record.shortest))
            .collect(),
    )
}

/// What [`progress_workspace`] left behind.
///
/// The `Result` boundary is exactly "did the source move": an `Err` means
/// `jj new` itself failed and the workspace is where it was. Anything that
/// fails *after* that is reported inside this outcome instead, because a
/// caller recording what it has to undo must learn that the source progressed
/// even when the follow-up work failed.
#[derive(Debug)]
pub struct StepProgress {
    /// The exact step, including any author edit by ji. Without its commit
    /// id a hook's edits and a rebase would look like the original step.
    pub step: Option<WorkspaceHeadRecord>,
    /// The first failure after `jj new` succeeded: the read-back or the
    /// author `metaedit`.
    pub after_new: Option<anyhow::Error>,
}

/// Create a new revision on a workspace, progressing its @ past the branch point.
pub fn progress_workspace(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    msg: &str,
    author: Option<&str>,
) -> Result<StepProgress> {
    run_jj_mutation(
        ctx,
        jj_cmd_ws(ctx, ws, OutputMode::Machine)?,
        &["new", "--message", msg],
    )?;

    // Record the final commit after any author rewrite. Even when that
    // rewrite fails, the caller still needs to account for a successful new.
    let mut after_new = author.and_then(|a| metaedit_author_in_workspace(ctx, ws, a).err());
    let step = match workspace_head_id(ctx, ws) {
        Ok(head) => Some(head),
        Err(e) => {
            after_new.get_or_insert_with(|| e.context("read back the new revision's identity"));
            None
        }
    };
    Ok(StepProgress { step, after_new })
}

#[cfg(test)]
mod tests {
    #[test]
    fn output_modes_control_color_and_word_wrap() {
        let env = ji_test_support::TestEnv::new();
        let jj_env = JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf());
        for (mode, color) in [
            (OutputMode::Machine, Some("never")),
            (OutputMode::Graph, Some("always")),
            (OutputMode::Interactive, None),
        ] {
            let command = jj_cmd_bootstrap(mode, &jj_env);
            let args: Vec<_> = command.get_args().collect();
            if let Some(color) = color {
                assert_eq!(
                    args,
                    [
                        "--ignore-working-copy",
                        "--color",
                        color,
                        "--config",
                        "ui.log-word-wrap=false",
                    ],
                    "{mode:?}"
                );
            } else {
                assert_eq!(args, ["--ignore-working-copy"], "{mode:?}");
            }
        }
    }

    #[test]
    fn a_stale_probe_is_fresh_only_on_a_clean_exit() {
        use std::os::unix::process::ExitStatusExt;
        let output = |code: i32, stderr: &str| {
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: Vec::new(),
                stderr: stderr.as_bytes().to_vec(),
            })
        };
        assert_eq!(classify_stale_status(output(0, "")), StaleProbe::Fresh);
        assert_eq!(
            classify_stale_status(output(1, "Error: The working copy is stale (not updated)")),
            StaleProbe::Stale
        );
        assert_eq!(
            classify_stale_status(output(1, "Error: Could not read working copy's operation.")),
            StaleProbe::Stale
        );
        assert_eq!(
            classify_stale_status(output(1, "Error: something else")),
            StaleProbe::Unknown,
            "a failure that is not staleness proves nothing either way"
        );
        assert_eq!(
            classify_stale_status(Err(io::Error::other("could not spawn"))),
            StaleProbe::Unknown
        );
    }

    #[test]
    fn operation_builders_keep_the_indeterminate_refusal_chain() {
        use crate::workspace_link::test_support::{RefusalMode, repo_tree};

        type Call = fn(&RepoContext, &AssessedWorkspace) -> Result<()>;
        let calls: [Call; 4] = [
            |ctx, ws| workspace_forget_snapshotted(ctx, ws).map(|_| ()),
            |ctx, ws| workspace_forget_without_snapshot(ctx, ws.name()).map(|_| ()),
            |ctx, _| {
                let rev = MutationRev::change(&"k".repeat(32))?;
                rebase_source(ctx, std::slice::from_ref(&rev), &rev).map(|_| ())
            },
            |ctx, _| {
                let rev = MutationRev::change(&"k".repeat(32))?;
                squash_into(ctx, std::slice::from_ref(&rev), &rev, "message", None).map(|_| ())
            },
        ];
        for (index, call) in calls.into_iter().enumerate() {
            let tmp = tempfile::TempDir::new().unwrap();
            let (root, linked) = repo_tree(tmp.path(), 1);
            let mut ctx = RepoContext::anchor_between(&linked[0], &root).unwrap();
            let ws = ctx
                .assess_workspace("ws0", WorkspaceRoot::Resolved(&linked[0]))
                .unwrap()
                .unwrap();
            // Rendered as every other refusal is: the I/O cause stays its own
            // chain element, so the CLI prints it under `Caused by:`.
            let reading = format!(
                "reading {}",
                crate::approvals::render_path(&root.join(".jj"))
            );
            let cause = "Too many levels of symbolic links (os error 62)";
            ctx.set_phase_hook(move |n| {
                assert_eq!(n, 0);
                RefusalMode::Indeterminate.apply(&root);
            });
            let error = call(&ctx, &ws).unwrap_err();
            assert_eq!(ctx.proofs_taken(), 1, "call {index}");
            assert_eq!(format!("{error}"), reading, "call {index}");
            assert_eq!(
                format!("{error:#}"),
                format!("{reading}: {cause}"),
                "call {index}"
            );
            assert_eq!(
                error.chain().map(ToString::to_string).collect::<Vec<_>>(),
                [reading, cause.to_string()],
                "call {index}"
            );
            assert!(
                crate::workspace_link::is_identity_refusal(&error),
                "call {index}"
            );
        }
    }

    #[test]
    fn duplicate_json_fields_workspace_reader_rejects_root() {
        let raw = r#"{"name":"default","root":"/recorded","root":null,"change_id":"kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk","description":""}"#;
        let error = parse_workspace_entries(raw).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("workspace list has an invalid JSON record at line 1"),
            "{message}"
        );
        assert!(
            message.contains("did not match any variant of untagged enum WorkspaceRecord"),
            "{message}"
        );
    }

    #[test]
    fn duplicate_json_fields_workspace_reader_rejects_change_id() {
        let raw = r#"{"name":"default","root":"/recorded","change_id":"invalid","change_id":"kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk","description":""}"#;
        let error = parse_workspace_entries(raw).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("workspace list has an invalid JSON record at line 1"),
            "{message}"
        );
        assert!(
            message.contains("did not match any variant of untagged enum WorkspaceRecord"),
            "{message}"
        );
    }

    #[test]
    fn duplicate_json_fields_workspace_reader_rejects_root_unrenderable() {
        let raw = r#"{"name":"default","root_unrenderable":true,"root_unrenderable":true,"change_id":"kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk","description":""}"#;
        let error = parse_workspace_entries(raw).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("workspace list has an invalid JSON record at line 1"),
            "{message}"
        );
        assert!(
            message.contains("did not match any variant of untagged enum WorkspaceRecord"),
            "{message}"
        );
    }

    #[test]
    fn duplicate_json_fields_workspace_completion_skips_bad_records() {
        let stdout = r#"{"name":"a","time":"17","current":false,"root":"/a"}
{"name":"duplicate-root","time":"18","current":false,"root":"/recorded","root":null}
{"name":"duplicate-fallback","time":"19","current":false,"root_unrenderable":true,"root_unrenderable":true}
{"name":"b","time":"20","current":false,"root_unrenderable":true}"#;
        let candidates = parse_completion_workspaces(stdout);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(candidates[0].root.as_deref(), Some(Path::new("/a")));
        assert!(candidates[1].root.is_none());
    }

    #[test]
    fn duplicate_json_fields_bookmark_completion_skips_bad_records() {
        let stdout = r#"{"time":"17","bookmarks":["a"]}
{"time":"18","bookmarks":["discarded"],"bookmarks":["duplicate"]}
{"time":"19","bookmarks":["b"]}"#;
        assert_eq!(
            parse_completion_bookmarks(stdout),
            vec![("a".into(), Some(17)), ("b".into(), Some(19))]
        );
    }

    #[test]
    fn json_object_workspace_reader_rejects_full_record_arrays() {
        let array = serde_json::json!(["default", null, change_id('k'), ""]);
        let error = parse_workspace_entries(&array.to_string()).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("expected a JSON object"), "{message}");
        assert!(message.contains("line 1"), "{message}");
    }

    #[test]
    fn json_object_workspace_reader_rejects_fallback_record_arrays() {
        let array = serde_json::json!(["default", true, change_id('k'), ""]);
        let error = parse_workspace_entries(&array.to_string()).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("expected a JSON object"), "{message}");
        assert!(message.contains("line 1"), "{message}");
    }

    #[test]
    fn json_object_workspace_completion_skips_array_records() {
        let stdout = concat!(
            "{\"name\":\"a\",\"time\":\"17\",\"current\":false,\"root\":\"/a\"}\n",
            "[\"array-full\",\"18\",\"/array\"]\n",
            "[\"array-fallback\",\"19\",true]\n",
            "{\"name\":\"b\",\"time\":\"20\",\"current\":false,\"root_unrenderable\":true}\n",
        );
        let candidates = parse_completion_workspaces(stdout);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(candidates[0].root.as_deref(), Some(Path::new("/a")));
        assert!(candidates[1].root.is_none());
    }

    #[test]
    fn json_object_bookmark_completion_skips_array_records() {
        let stdout = concat!(
            "{\"time\":\"17\",\"bookmarks\":[\"a\"]}\n",
            "[\"18\",[\"array-bookmark\"]]\n",
            "{\"time\":\"19\",\"bookmarks\":[\"b\"]}\n",
        );
        assert_eq!(
            parse_completion_bookmarks(stdout),
            vec![("a".into(), Some(17)), ("b".into(), Some(19))]
        );
    }

    #[test]
    fn completion_bookmark_json_skips_only_bad_lines() {
        let stdout = concat!(
            "{\"time\":\"17\",\"bookmarks\":[\"a\",\"with space\"]}\n",
            "not JSON\n",
            "{\"time\":\"18\",\"bookmarks\":[\"b\",\"a\"]}\n",
            "{\"time\":\"19\",\"bookmarks\":[\"bad\"],\"unknown\":true}\n",
            "{\"time\":\"20\",\"bookmarks\":\"wrong type\"}\n",
            "{\"time\":\"21\",\"bookmarks\":[]}\n",
            "{\"time\":\"invalid\",\"bookmarks\":[\"no time\",\"\"]}\n",
        );
        assert_eq!(
            parse_completion_bookmarks(stdout),
            vec![
                ("a".into(), Some(17)),
                ("with space".into(), Some(17)),
                ("b".into(), Some(18)),
                ("no time".into(), None)
            ]
        );
    }

    #[test]
    fn completion_bookmark_json_round_trips_through_bootstrap() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["bookmark", "create", "first", "second"]);
        let jj_env = JjEnv::exact(env.env_map().clone(), root);
        let stdout = run_jj_bootstrap_timeout(
            jj_cmd_bootstrap(OutputMode::Machine, &jj_env),
            &[
                "--no-pager",
                "log",
                "--no-graph",
                "--revision",
                "bookmarks()",
                "--template",
                COMPLETION_BOOKMARK_TEMPLATE,
            ],
            COMPLETION_TIMEOUT,
        )
        .unwrap();
        let record: serde_json::Value =
            serde_json::from_str(&stdout).expect("a JSON bookmark record");
        assert_eq!(record["bookmarks"], serde_json::json!(["first", "second"]));
        let candidates = parse_completion_bookmarks(&stdout);
        assert_eq!(
            candidates
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert!(candidates.iter().all(|(_, time)| time.is_some()));
    }

    #[test]
    fn machine_json_templates_match_record_fields() {
        for (template, expected) in [
            (
                LIST_TEMPLATE,
                r#"try(json({"name" => name, "root" => self.root(), "change_id" => self.target().change_id(), "description" => self.target().description()}), json({"name" => name, "root_unrenderable" => true, "change_id" => self.target().change_id(), "description" => self.target().description()})) ++ "\n""#,
            ),
            (
                RICH_LIST_TEMPLATE,
                r#"try(json({"name" => name, "root" => self.root(), "change_id" => self.target().change_id(), "description" => self.target().description(), "chain" => revset("default@..commit_id(" ++ self.target().commit_id() ++ ")").map(|c| json({"change_id" => c.change_id(), "bookmarks" => c.local_bookmarks().map(|b| b.name()), "description" => c.description()}))}), json({"name" => name, "root_unrenderable" => true, "change_id" => self.target().change_id(), "description" => self.target().description(), "chain" => revset("default@..commit_id(" ++ self.target().commit_id() ++ ")").map(|c| json({"change_id" => c.change_id(), "bookmarks" => c.local_bookmarks().map(|b| b.name()), "description" => c.description()}))})) ++ "\n""#,
            ),
            (
                COMPLETION_WS_TEMPLATE,
                r#"try(json({"name" => name, "time" => self.target().committer().timestamp().format("%s"), "current" => self.current_workspace(), "root" => self.root()}), json({"name" => name, "time" => self.target().committer().timestamp().format("%s"), "current" => self.current_workspace(), "root_unrenderable" => true})) ++ "\n""#,
            ),
            (
                COMPLETION_BOOKMARK_TEMPLATE,
                r#"json({"time" => committer.timestamp().format("%s"), "bookmarks" => local_bookmarks.map(|b| b.name())}) ++ "\n""#,
            ),
            (
                TMPL_CHANGE_ID,
                r#"json({"change_id" => change_id}) ++ "\n""#,
            ),
            (
                TMPL_TIMESTAMP,
                r#"json({"time" => committer.timestamp().format("%s")}) ++ "\n""#,
            ),
            (
                TMPL_LOCAL_BOOKMARKS,
                r#"json({"bookmarks" => local_bookmarks.map(|b| b.name()), "divergent" => self.divergent()}) ++ "\n""#,
            ),
            (
                TMPL_BOOKMARK_HITS,
                r#"json({"bookmarks" => local_bookmarks, "change_id" => change_id}) ++ "\n""#,
            ),
            (
                TMPL_RECORDED_REFS,
                r#"json({"bookmarks" => remote_bookmarks, "tags" => remote_tags}) ++ "\n""#,
            ),
            (
                TMPL_WORKSPACE_COMMITS,
                r#"json({"name" => name, "commit_id" => self.target().commit_id()}) ++ "\n""#,
            ),
            (
                TMPL_WORKSPACE_HEAD,
                r#"json({"change_id" => change_id, "commit_id" => commit_id}) ++ "\n""#,
            ),
            (
                TMPL_WORKING_COPIES,
                r#"json({"working_copies" => working_copies.map(|w| w.name())}) ++ "\n""#,
            ),
            (
                TMPL_SHORTEST_CHANGE_ID,
                r#"json({"change_id" => change_id, "shortest" => stringify(change_id.shortest())}) ++ "\n""#,
            ),
            (
                TMPL_ID_DESC,
                r#"json({"change_id" => change_id, "description" => description}) ++ "\n""#,
            ),
            (
                TMPL_REVISION_BOOKMARKS,
                r#"json({"change_id" => change_id, "bookmarks" => local_bookmarks.map(|b| b.name()), "description" => description}) ++ "\n""#,
            ),
            (
                TMPL_REVISION_FACTS,
                r#"json({"change_id" => change_id, "empty" => empty, "parents" => parents.len(), "is_head" => self.contained_in("heads(all())"), "bookmarks" => bookmarks.map(|b| stringify(b)), "tags" => tags.map(|t| stringify(t)), "working_copies" => working_copies.map(|w| w.name()), "description" => description}) ++ "\n""#,
            ),
            (OP_ID_TEMPLATE, r#"json({"id" => id}) ++ "\n""#),
            (
                OP_SCAN_TEMPLATE,
                r#"json({"id" => id, "snapshot" => self.snapshot(), "description" => self.description()}) ++ "\n""#,
            ),
            (
                OP_LOG_TEMPLATE,
                r#"json({"id" => id, "description" => description.first_line(), "snapshot" => self.snapshot(), "current" => self.current_operation(), "attributes" => attributes, "time" => self.time().start().local().format("%H:%M")}) ++ "\n""#,
            ),
            (
                STALE_SNAPSHOT_TEMPLATE,
                r#"json({"id" => id, "parents" => parents.map(|op| op.id()), "snapshot" => self.snapshot(), "workspace" => self.workspace_name(), "description" => description}) ++ "\n""#,
            ),
            (
                TMPL_COMMIT_ID,
                r#"json({"commit_id" => commit_id}) ++ "\n""#,
            ),
            (
                TRACKED_FILES_TEMPLATE,
                r#"json({"path" => path, "type" => file_type}) ++ "\n""#,
            ),
        ] {
            assert_eq!(
                template, expected,
                "one JSON object per line with the schema's exact fields"
            );
        }
        assert_eq!(
            graph_marker_template("ji_0123456789abcdef"),
            r#"json({"ji_0123456789abcdef" => change_id})"#
        );

        // Count production argv sites across src, excluding trailing test modules
        // and the test-module files under `tests/` directories.
        // A new site must be classified here and covered by a shape assertion:
        // this table's templates, jj_utils::utility_json_templates_match_record_fields,
        // or graph::linearity_json_records_fail_closed_and_match_the_template.
        // The graph render, plain-text graph cross-check, raw file show, and
        // empty reconciliation render are the four non-JSON-lines cases.
        let template_flag = format!("{:?}", "--template");
        for (path, source) in production_sources() {
            if path.components().any(|c| c.as_os_str() == "tests") {
                continue;
            }
            let production = source
                .split_once("\n#[cfg(test)]\nmod ")
                .map_or(source.as_str(), |(production, _)| production);
            let expected = match path.file_name().and_then(|name| name.to_str()) {
                Some("jujutsu.rs") => 34,
                Some("jj_utils.rs") => 15,
                Some("graph.rs") => 1,
                Some("mutation_rev.rs") => 2,
                _ => 0,
            };
            assert_eq!(
                count_in_code(production, &template_flag),
                expected,
                "{}: update the template census and shape coverage for every new argv site",
                path.display()
            );
            for byte in [0x1e, 0x1f, 0x01] {
                for spelling in [format!("\\x{byte:02x}"), char::from(byte).to_string()] {
                    assert_eq!(
                        count_in_code(production, &spelling),
                        0,
                        "{}: control-byte framing in production code",
                        path.display()
                    );
                }
            }
        }
    }

    #[test]
    fn graph_markers_preserve_ansi_and_unmapped_prelude() {
        let id = "k".repeat(32);
        let raw = format!(
            "prelude\n\x1b[31m{{ {{\"ji_0123456789abcdef\":\"{id}\"}}\x1b[32mnode\x1b[0m\nconnector\n"
        );
        let (display, heads) = parse_graph_markers(&raw, "ji_0123456789abcdef");
        assert_eq!(
            display,
            "prelude\n\x1b[31m{ \x1b[32mnode\x1b[0m\nconnector\n"
        );
        assert_eq!(heads, [None, Some(id.clone()), Some(id)]);
    }

    #[test]
    fn malformed_graph_marker_invalidates_earlier_and_later_nodes() {
        let id = "k".repeat(32);
        let valid = format!(r#"{{"ji_0123456789abcdef":"{id}"}}node"#);
        for bad in [
            r#"{"ji_0123456789abcdef":"short"}"#.to_string(),
            r#"{"ji_0123456789abcdef":null}"#.to_string(),
            format!(r#"{{"ji_0123456789abcdef":"{id}","extra":true}}"#),
            format!(r#"{{"ji_0123456789abcdef":"{id}","ji_0123456789abcdef":"{id}"}}"#),
            r#"{"ji_0123456789abcdef":"unterminated"#.to_string(),
        ] {
            let (display, heads) =
                parse_graph_markers(&format!("{valid}\n{bad}\n{valid}\n"), "ji_0123456789abcdef");
            assert_eq!(heads, [None, None, None], "invalid marker: {bad}");
            assert!(display.contains("node"));
            assert!(display.contains(&bad));
        }
    }

    #[test]
    fn multi_record_readers_keep_forged_descriptions_as_data() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::write(root.join("base.txt"), "base").unwrap();
        env.jj(&root, &["describe", "--message", "base"]);
        let base = env.jj(
            &root,
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                "change_id",
            ],
        );
        let ws = env.path().join("feature");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--name",
                "feature",
                "--revision",
                "@",
                ws.to_str().unwrap(),
            ],
        );
        let head = env.jj(
            &ws,
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                "change_id",
            ],
        );
        let description = format!(
            "real\x1e{base}\x1fforged\n{{\"change_id\":\"{base}\",\"description\":\"forged\"}}"
        );
        env.jj(&ws, &["describe", "--message", &description]);
        env.jj(&ws, &["bookmark", "create", "feature"]);
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let entries = list_workspace_entries(&ctx).unwrap();
        assert_eq!(descendant_first_workspaces(&ctx, &entries).unwrap(), [1, 0]);
        let hits = bookmark_hits(&ctx, "feature@ | default@", "forgery fixture").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].change_id, head);
        // The chain embedded in the rich list, and the default ancestry, both
        // carry the forged description as data, not as records.
        let listed = list_workspaces(&ctx).unwrap();
        let feature = listed.iter().find(|ws| ws.name == "feature").unwrap();
        assert_eq!(feature.revisions.len(), 1);
        assert_eq!(feature.revisions[0].description, description);
        assert_eq!(
            feature.bookmarks_at_head,
            [("feature".into(), head.clone())]
        );
        assert_eq!(feature.bookmarks_behind, Vec::<(String, String)>::new());
        let default = listed.iter().find(|ws| ws.name == "default").unwrap();
        assert!(default.bookmarks_at_head.is_empty() && default.bookmarks_behind.is_empty());
        assert_eq!(
            ancestor_ids(&ctx, &head).unwrap(),
            [head.clone(), base.clone(), "z".repeat(32)]
        );
        assert_eq!(workspaces_in_descendants(&ctx, &base).unwrap().len(), 2);
        let shortened = shortest_change_ids(&ctx, &[&head, &base]).unwrap();
        assert_eq!(shortened.len(), 2);
        assert!(head.starts_with(&shortened[&head]));
        assert!(last_nonempty_timestamp(&ctx, "feature").unwrap().is_some());
        assert_eq!(local_bookmarks_on(&ctx, &head).unwrap(), ["feature"]);
        assert_eq!(
            closest_ancestor_workspace(&ctx, &head, &[&base]).unwrap(),
            Some(base.clone())
        );
        assert_eq!(last_common_ancestor(&ctx, &head, &base).unwrap(), base);
    }

    #[test]
    fn workspace_json_root_shapes() {
        for (fields, guard) in [
            ("", "did not match"),
            (r#", "root": """#, "not an absolute path"),
            (r#", "root": "relative""#, "not an absolute path"),
            (r#", "root_unrenderable": false"#, "did not match"),
            (
                r#", "root": null, "root_unrenderable": true"#,
                "did not match",
            ),
        ] {
            let raw = format!(
                r#"{{"name":"default","change_id":"{}","description":""{fields}}}"#,
                change_id('k')
            );
            let error = parse_workspace_entries(&raw).unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
        for (fields, expected) in [
            (r#", "root": null"#, "absent"),
            (r#", "root": "/a b/c""#, "resolved"),
            (r#", "root_unrenderable": true"#, "unrenderable"),
        ] {
            let raw = format!(
                r#"{{"name":"default","change_id":"{}","description":""{fields}}}"#,
                change_id('k')
            );
            let entries = parse_workspace_entries(&raw).unwrap();
            match (expected, entries[0].forget_root_state().unwrap()) {
                ("absent", ForgetRoot::NotRecorded) => assert_eq!(
                    entries[0].root_diagnostic.as_deref(),
                    Some(NO_RECORDED_ROOT)
                ),
                ("resolved", ForgetRoot::Resolved(root)) => assert_eq!(root, Path::new("/a b/c")),
                ("unrenderable", ForgetRoot::Unrenderable(diagnostic)) => {
                    assert!(diagnostic.contains("could not render"), "{diagnostic}");
                    assert!(
                        diagnostic.contains("jj workspace root --name default"),
                        "{diagnostic}"
                    );
                }
                (_, state) => panic!("expected {expected}, got {state:?}"),
            }
        }
    }

    #[test]
    fn completion_keeps_a_candidate_whose_root_cannot_be_rendered() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        let other = env.path().join("other");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "other",
                other.to_str().unwrap(),
            ],
        );
        let index = root.join(".jj/repo/workspace_store/index");
        assert!(index.is_file());
        std::fs::write(index, [0x80]).unwrap();
        let jj_env = JjEnv::exact(env.env_map().clone(), root);
        let stdout = run_jj_bootstrap_timeout(
            jj_cmd_bootstrap(OutputMode::Machine, &jj_env),
            &[
                "--no-pager",
                "workspace",
                "list",
                "--template",
                COMPLETION_WS_TEMPLATE,
            ],
            COMPLETION_TIMEOUT,
        )
        .unwrap();
        let candidates = parse_completion_workspaces(&stdout);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.name.as_str())
                .collect::<Vec<_>>(),
            ["default", "other"]
        );
        assert!(candidates.iter().all(|candidate| candidate.root.is_none()));
        for line in stdout.split('\n') {
            let record: serde_json::Value =
                serde_json::from_str(line).expect("fallback must be a JSON record");
            assert_eq!(
                record["root_unrenderable"], true,
                "a decode failure cannot yield a null root"
            );
        }
    }

    #[test]
    fn workspace_json_completion_skips_only_bad_lines() {
        let stdout = concat!(
            "{\"name\":\"a\",\"time\":\"17\",\"current\":false,\"root\":\"/a\"}\n",
            "not JSON\n",
            "{\"name\":\"b\",\"time\":\"18\",\"current\":false,\"root_unrenderable\":true}\n",
        );
        let candidates = parse_completion_workspaces(stdout);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(candidates[0].last_touched, Some(17));
        assert!(candidates[1].root.is_none());
    }

    #[test]
    fn root_repair_commands_take_exactly_one_workspace_name() {
        for (name, arg) in [
            ("alpha beta", "--name 'alpha beta'"),
            ("-dash", "--name=-dash"),
        ] {
            let text = RootUnrenderable.diagnostic(name);
            assert!(text.contains(&format!("jj workspace root {arg}")), "{text}");
        }
        let text = RootUnrenderable.diagnostic("a\nb");
        assert!(
            !text.contains("jj workspace root") && !text.contains('\n'),
            "{text}"
        );
    }

    #[test]
    fn unavailable_root_provenance_distinguishes_absence_from_render_failure() {
        let absent = parse_workspace_entries(&ws_record(
            &json("default"),
            "null",
            &json(&change_id('k')),
            &json(""),
        ))
        .unwrap();
        let unrenderable = parse_workspace_entries(&ws_unrenderable_record("default")).unwrap();
        assert!(matches!(
            absent[0].forget_root_state().unwrap(),
            ForgetRoot::NotRecorded
        ));
        assert!(matches!(
            unrenderable[0].forget_root_state().unwrap(),
            ForgetRoot::Unrenderable(_)
        ));
    }

    #[test]
    fn unavailable_root_forget_requires_proof_without_dispatch() {
        let env = ji_test_support::TestEnv::new();
        let (_, mut ctx) = repo_with_op_heads(env.path(), &[]);
        ctx.set_phase_hook(|_| panic!("unavailable roots must not dispatch jj"));
        // The decision uses parsed records to hold the diagnostic constant.
        // Matching diagnostic text must never make a rendering failure look
        // like an absent stored path.
        for (record, allowed, replace_diagnostic) in [
            (
                ws_record(&json("broken"), "null", &json(&change_id('k')), &json("")),
                true,
                false,
            ),
            (ws_unrenderable_record("broken"), false, false),
            (ws_unrenderable_record("broken"), false, true),
        ] {
            let records = format!("{}{record}", anchor_record());
            let mut entries = parse_workspace_entries(&records).unwrap();
            let entry = &mut entries[1];
            if replace_diagnostic {
                entry.root_diagnostic = Some(NO_RECORDED_ROOT.to_string());
            }
            let result = crate::workspace_link::ensure_forget_safe(
                &ctx,
                &entry.name,
                entry.forget_root_state().unwrap(),
            );
            if allowed {
                result.expect("jj has no recorded path to unlink");
            } else {
                let err = result.expect_err("an unrenderable root has no ownership proof");
                assert!(crate::workspace_link::is_identity_refusal(&err));
                let message = format!("{err:#}");
                assert!(
                    message.contains("could not render the recorded root"),
                    "{message}"
                );
                assert!(message.contains("jj workspace forget broken"), "{message}");
                assert!(message.contains("move it away first"), "{message}");
            }
        }
        assert_eq!(ctx.proofs_taken(), 0);
    }

    #[test]
    fn workspace_records_preserve_recorded_paths_and_distinguish_unavailable_roots() {
        let raw = format!(
            "{}{}{}",
            ws_record(
                &json("default"),
                &json("/a b/c"),
                &json(&change_id('k')),
                &json("")
            ),
            ws_record(&json("absent"), "null", &json(&change_id('k')), &json("")),
            ws_unrenderable_record("broken")
        );
        let entries = parse_workspace_entries(&raw).unwrap();
        assert!(
            matches!(entries[0].forget_root_state().unwrap(), ForgetRoot::Resolved(path) if path == Path::new("/a b/c"))
        );
        assert!(matches!(
            entries[1].forget_root_state().unwrap(),
            ForgetRoot::NotRecorded
        ));
        assert!(matches!(
            entries[2].forget_root_state().unwrap(),
            ForgetRoot::Unrenderable(_)
        ));
    }
    use super::*;

    /// A repository whose `op_heads/heads` holds exactly `names`.
    ///
    /// Filesystem-only, like the classifier fixtures it borrows: `read_op_heads`
    /// spawns no jj, so a fixture that did would be testing the wrong thing.
    fn repo_with_op_heads(
        dir: &Path,
        names: &[&str],
    ) -> (PathBuf, crate::workspace_link::RepoContext) {
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(dir, 1);
        let heads = repo_root.join(".jj/repo/op_heads/heads");
        std::fs::create_dir_all(&heads).unwrap();
        for name in names {
            std::fs::write(heads.join(name), b"").unwrap();
        }
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();
        (repo_root, ctx)
    }

    fn op_id(fill: char) -> String {
        std::iter::repeat_n(fill, OP_ID_HEX_LEN).collect()
    }

    #[test]
    fn an_operation_id_is_exactly_128_lowercase_hex_digits() {
        // The full hex shape rendered by `jj op log --template id`
        // (jj 0.48.0, `cli/src/operation_templater.rs:293-296`).
        let real = "965a25840c69fae1c806b199afdd9592949c0ab2d3b372d99b80dec957d76f08\
                    57d54054dcca2d81ffa26d84a6f74ba791f6912765b98d8af8af91671c4f6038";
        assert_eq!(real.len(), OP_ID_HEX_LEN);
        assert_eq!(OpHeadId::parse(real).unwrap().as_str(), real);

        for (bad, why) in [
            ("", "empty"),
            (&op_id('a')[..OP_ID_HEX_LEN - 1], "one digit short"),
            (&format!("{}a", op_id('a')), "one digit long"),
            (&op_id('A'), "uppercase"),
            (&format!("{}g", &op_id('a')[..OP_ID_HEX_LEN - 1]), "non-hex"),
            (&format!("{} ", &op_id('a')[..OP_ID_HEX_LEN - 1]), "padded"),
        ] {
            assert!(
                OpHeadId::parse(bad).is_err(),
                "an id ji accepts is one it may hand to `jj op restore`; {why} is not that"
            );
        }
    }

    #[test]
    fn reading_op_heads_distinguishes_none_from_one_from_divergent() {
        let tmp = tempfile::TempDir::new().unwrap();

        let (_, empty) = repo_with_op_heads(&tmp.path().join("none"), &[]);
        let heads = read_op_heads(&empty).unwrap();
        assert!(heads.is_empty() && heads.single().is_none() && !heads.is_divergent());
        assert!(
            require_single_op_head(&empty)
                .unwrap_err()
                .to_string()
                .contains("no operation head"),
            "zero heads needs its own message"
        );

        let one = op_id('b');
        let (_, single) = repo_with_op_heads(&tmp.path().join("one"), &[&one]);
        assert_eq!(
            read_op_heads(&single).unwrap().single().unwrap().as_str(),
            one
        );
        assert_eq!(require_single_op_head(&single).unwrap().as_str(), one);

        let (a, b) = (op_id('a'), op_id('c'));
        let (_, many) = repo_with_op_heads(&tmp.path().join("two"), &[&b, &a]);
        let heads = read_op_heads(&many).unwrap();
        assert!(heads.is_divergent() && heads.single().is_none());
        assert_eq!(
            heads
                .as_slice()
                .iter()
                .map(super::OpHeadId::as_str)
                .collect::<Vec<_>>(),
            vec![a.as_str(), b.as_str()]
        );
        // Not `require_single_op_head`: with several markers it asks jj to
        // resolve them, and this filesystem-only fixture runs under
        // `JjEnv::Inherited`, so it would spawn jj against the ambient
        // environment. That path is tested in `tests/jj_integration.rs`.

        // Two different divergent sets stay distinguishable.
        let (_, other) = repo_with_op_heads(&tmp.path().join("two-other"), &[&b, &op_id('d')]);
        assert_ne!(
            read_op_heads(&many).unwrap(),
            read_op_heads(&other).unwrap()
        );
    }

    #[test]
    fn a_head_set_is_canonically_ordered_whatever_order_it_arrived_in() {
        // Asserted on the constructor, not through a fixture: a fixture proves
        // this only if the filesystem returns the entries unsorted, and APFS
        // returns them sorted.
        let (a, b, c) = (op_id('a'), op_id('b'), op_id('c'));
        let ids = |s: &OpHeads| {
            s.as_slice()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        let parse = |v: &[&String]| v.iter().map(|s| OpHeadId::parse(s).unwrap()).collect();

        let forward = OpHeads::sorted(parse(&[&a, &b, &c]));
        for arrival in [vec![&c, &b, &a], vec![&b, &a, &c], vec![&a, &c, &b]] {
            let got = OpHeads::sorted(parse(&arrival));
            assert_eq!(ids(&got), ids(&forward));
            assert_eq!(
                got, forward,
                "`OpHeads` is compared with `PartialEq`, so an unsorted set would make two \
                 polls of an unchanged repository report a mutation that never happened"
            );
        }
    }

    #[test]
    fn an_unreadable_op_heads_directory_is_an_error_not_an_empty_set() {
        // An empty value for a failed read would compare equal to the next
        // failed read and report the repository as unchanged.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();
        // No `op_heads/heads` at all.
        assert!(read_op_heads(&ctx).is_err());
        assert!(require_single_op_head(&ctx).is_err());
    }

    #[test]
    fn a_stray_entry_jj_ignores_does_not_block_ji() {
        // Finder drops `.DS_Store` into any directory it is shown. jj's store
        // cannot decode that name and skips it; if ji refused instead, one
        // Finder artifact would block every sync, close and transfer.
        let tmp = tempfile::TempDir::new().unwrap();
        let only = op_id('e');
        let (_, ctx) = repo_with_op_heads(tmp.path(), &[&only, ".DS_Store", "README"]);
        assert_eq!(
            read_op_heads(&ctx).unwrap().single().unwrap().as_str(),
            only
        );
    }

    #[test]
    fn two_names_for_one_operation_are_one_head() {
        // jj de-duplicates two file names that decode to one id and returns a
        // single head without a merge operation (see `OpHeads::sorted`).
        // Reachable only on a case-sensitive volume, so the constructor rather
        // than a fixture is asserted.
        let one = OpHeadId::parse(&op_id('a')).unwrap();
        let heads = OpHeads::sorted(vec![one.clone(), one.clone(), one]);
        assert!(
            !heads.is_divergent() && heads.single().is_some(),
            "two spellings of one operation id are one head, as they are for jj"
        );
    }

    #[test]
    fn an_abbreviated_head_jj_would_read_is_refused_rather_than_skipped() {
        // `decode_hex` takes any even-length hex string, so jj reads `abcd` as
        // a (2-byte) operation id and counts it as a head. ji cannot use an id
        // that short, and skipping it would leave ji seeing one head where jj
        // sees two.
        let tmp = tempfile::TempDir::new().unwrap();
        let (_, ctx) = repo_with_op_heads(tmp.path(), &[&op_id('f'), "abcd"]);
        let err = format!("{:#}", read_op_heads(&ctx).unwrap_err());
        assert!(err.contains("disagree"), "{err}");
    }

    #[test]
    fn an_uppercase_head_names_the_same_operation_and_is_read_as_one() {
        // jj decodes hex case-insensitively (jj 0.48.0, `core/src/hex_util.rs:20-27`) and then locates
        // the operation object at `id.hex()`, which always encodes lowercase
        // (jj 0.48.0, `core/src/hex_util.rs:17`) (jj 0.48.0, `core/src/hex_util.rs:84-87`)
        // (jj 0.48.0, `simple-stores/src/simple_op_store.rs:172-180`), so an uppercase head
        // file names *the same operation* and jj loads it without complaint.
        let tmp = tempfile::TempDir::new().unwrap();
        let (_, ctx) = repo_with_op_heads(tmp.path(), &[&op_id('A')]);
        assert_eq!(
            read_op_heads(&ctx)
                .unwrap()
                .single()
                .map(super::OpHeadId::as_str),
            Some(op_id('a').as_str()),
            "the canonical lowercase spelling is the one jj resolves"
        );
    }

    #[test]
    fn a_valid_head_name_is_a_head_whatever_kind_of_entry_carries_it() {
        // jj reads the name and never stats the entry, so a directory with a
        // valid id for a name is a head as far as jj is concerned.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, ctx) = repo_with_op_heads(tmp.path(), &[]);
        std::fs::create_dir_all(repo_root.join(".jj/repo/op_heads/heads").join(op_id('a')))
            .unwrap();
        assert_eq!(
            read_op_heads(&ctx)
                .unwrap()
                .single()
                .map(super::OpHeadId::as_str),
            Some(op_id('a').as_str())
        );
    }

    #[test]
    fn the_walk_re_proves_between_its_own_steps() {
        // The two proofs in `read_op_heads` are separately removable. Breaking
        // the repository *before* the call only reaches the first, as in
        // `reading_op_heads_refuses_a_repository_that_stopped_being_ours`;
        // the phase hook lands the replacement *inside* the call to reach the
        // second.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, ctx) = repo_with_op_heads(tmp.path(), &[&op_id('a')]);
        let mut ctx = ctx;
        let root = repo_root;
        ctx.set_phase_hook(move |n| {
            // Proof 0 is `repo_dir()`'s and must succeed, so the directory is
            // open and the walk under way before the repository changes.
            if n == 1 {
                std::fs::remove_dir_all(root.join(".jj")).unwrap();
                let heads = root.join(".jj/repo/op_heads/heads");
                std::fs::create_dir_all(&heads).unwrap();
                std::fs::write(heads.join("b".repeat(OP_ID_HEX_LEN)), b"").unwrap();
            }
        });

        assert!(
            read_op_heads(&ctx).is_err(),
            "a repository replaced mid-walk must refuse, not return the replacement's heads"
        );
        assert_eq!(
            ctx.proofs_taken(),
            2,
            "it must be the walk's own proof that refuses — one proof would mean \
             the entry check caught it, which asserts nothing about the second"
        );
    }

    #[test]
    fn reading_op_heads_refuses_a_repository_that_stopped_being_ours() {
        // Reaches only the *first* of `read_op_heads`'s two proofs: whatever
        // shape the replacement takes, `repo_dir()` refuses before the walk
        // begins. The walk's own proof is covered by
        // `the_walk_re_proves_between_its_own_steps`.
        //
        // The replacement is a *readable* repository at the same pathname, not
        // a deleted one. Deleting `.jj` makes `read_dir` fail on its own, so
        // the test would pass with no identity proof at all.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, ctx) = repo_with_op_heads(tmp.path(), &[&op_id('a')]);
        assert!(read_op_heads(&ctx).is_ok(), "fixture unusable");

        std::fs::remove_dir_all(repo_root.join(".jj")).unwrap();
        let heads = repo_root.join(".jj/repo/op_heads/heads");
        std::fs::create_dir_all(&heads).unwrap();
        std::fs::write(heads.join(op_id('b')), b"").unwrap();
        assert!(
            std::fs::read_dir(&heads).is_ok(),
            "the replacement must be readable, or this proves nothing about identity"
        );

        assert!(
            read_op_heads(&ctx).is_err(),
            "the op head is the freshness baseline every mutation gate is measured \
             against; reading it from a repository that replaced the anchored one \
             must fail closed rather than report the replacement's head"
        );
    }

    /// The probe runs where the command it gates runs, so both resolve the same
    /// jj (relative `PATH` entries and version-manager shims depend on the
    /// working directory) and a fixture's probe starts in the fixture.
    #[test]
    fn the_version_probe_runs_in_the_gated_commands_directory() {
        let gated = Path::new("/fixture/repo");
        let neutral = PathBuf::from("/fixture/tmp");
        let exact = JjEnv::exact(BTreeMap::new(), neutral.clone());
        assert_eq!(
            version_command(&JjEnv::Inherited, Some(gated)).get_current_dir(),
            Some(gated)
        );
        assert_eq!(
            version_command(&exact, Some(gated)).get_current_dir(),
            Some(gated)
        );
        // A gated command with no directory of its own keeps the environment's.
        assert_eq!(
            version_command(&JjEnv::Inherited, None).get_current_dir(),
            None
        );
        assert_eq!(
            version_command(&exact, None).get_current_dir(),
            Some(neutral.as_path())
        );
    }

    /// `task release` refuses to install over a too-old jj, reading the minimum
    /// from this exact line (`Taskfile.yml`, the `release` task's `JJ_MIN`), so
    /// its spelling is part of that check. A respelled line would make the check
    /// refuse every install rather than pass one.
    #[test]
    fn the_minimum_jj_version_line_is_what_the_install_check_reads() {
        let line = format!("const MIN_JJ_VERSION: &str = \"{MIN_JJ_VERSION}\";");
        assert!(include_str!("jujutsu.rs").lines().any(|l| l == line));
        assert!(
            include_str!("../Taskfile.yml")
                .contains(r#"s/^const MIN_JJ_VERSION: &str = "\([0-9][0-9.]*\)";$/\1/p"#),
            "the release task's JJ_MIN must still read that line"
        );
    }

    /// A missing working directory must not be reported as a missing jj.
    ///
    /// Both raise `ErrorKind::NotFound` from the spawn, and the errno the child
    /// relays does not say which syscall produced it. The absent directory is
    /// the half that can be proved, and this asserts it is the half that gets
    /// named.
    #[test]
    fn a_missing_working_directory_is_not_reported_as_a_missing_jj() {
        let tmp = tempfile::TempDir::new().unwrap();
        let gone = tmp.path().join("deleted-workspace");
        let not_found = || io::Error::from(io::ErrorKind::NotFound);

        let absent = classify_jj_spawn_failure(not_found(), &["status"], Some(&gone)).to_string();
        assert!(
            absent.contains("deleted-workspace") && absent.contains("does not exist"),
            "the proved-absent directory must be named: {absent}"
        );
        assert!(
            !absent.contains("not found on PATH"),
            "and must not be blamed on the installation: {absent}"
        );

        // A directory that is there means the `chdir` would have succeeded, so
        // the install message is the right answer and stays.
        let present =
            classify_jj_spawn_failure(not_found(), &["status"], Some(tmp.path())).to_string();
        assert!(present.contains("not found on PATH"), "{present}");
        // And with no directory to check at all, nothing is established.
        let unknown = classify_jj_spawn_failure(not_found(), &["status"], None).to_string();
        assert!(unknown.contains("not found on PATH"), "{unknown}");

        // A non-`NotFound` failure is untouched by any of this.
        let other = classify_jj_spawn_failure(
            io::Error::from(io::ErrorKind::PermissionDenied),
            &["status"],
            Some(&gone),
        )
        .to_string();
        assert!(other.contains("failed to run jj status"), "{other}");
    }

    #[test]
    fn jj_command_error_keeps_actual_command_and_stderr_separate() {
        let error = classify_jj_nonzero(
            &["bookmark", "set", "--revision", "abc", "--", "recovery"],
            b"Error: refused\nHint: retry\n",
        );
        let command_error = error.downcast_ref::<JjCommandError>().unwrap();
        assert_eq!(
            command_error.command(),
            "jj bookmark set --revision abc -- recovery"
        );
        assert_eq!(command_error.stderr(), "Error: refused\nHint: retry");
    }

    /// One [`OP_SCAN_TEMPLATE`] record, as jj would emit it.
    fn scan_record(id: &str, is_snapshot: bool) -> String {
        format!(
            "{}\n",
            serde_json::json!({"id": id, "snapshot": is_snapshot, "description": ""})
        )
    }

    #[test]
    fn operation_readers_accept_json_objects_and_validate_parent_arrays() {
        let id = op_id('a');
        let parent = op_id('b');
        let scan = scan_record(&id, true);
        assert!(
            scan_only_routine_ops(&scan, &OpHeadId::parse(&id).unwrap(), OpScan::History).unwrap()
        );
        let log = serde_json::json!({"id": id, "description": "desc\n\u{1e}\u{1f}", "snapshot": true, "current": true, "attributes": "args\nforged", "time": "15:15"});
        assert_eq!(
            parse_op_log_records(&log.to_string()).unwrap()[0].description,
            log["description"]
        );
        let mut stale = serde_json::json!({"id": id, "parents": [parent], "snapshot": true, "workspace": "default@", "description": ""});
        assert_eq!(
            parse_stale_snapshot_log(&stale.to_string()).unwrap()[0].parents[0].as_str(),
            parent
        );
        stale["parents"][0] = "invalid".into();
        let error = parse_stale_snapshot_log(&stale.to_string()).unwrap_err();
        assert!(format!("{error:#}").contains("operation id"), "{error:#}");
    }

    #[test]
    fn stale_scan_does_not_read_a_large_disk_only_file() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::write(root.join(".gitignore"), "large-untracked\n").unwrap();
        env.jj(&root, &["status"]);
        let size = 8 * 1024 * 1024 * 1024;
        let sparse = std::fs::File::create(root.join("large-untracked")).unwrap();
        sparse.set_len(size).unwrap();
        assert_eq!(sparse.metadata().unwrap().len(), size);
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let ws = assess_default_workspace(&ctx).unwrap();

        // Fail before allocation on the old path, rather than reading 8 GiB.
        STALE_DISK_READ_OBSERVER.with(|observer| {
            observer.set(Some(|rel| {
                assert_ne!(
                    rel, "large-untracked",
                    "disk-only preview attempted a content read"
                );
            }));
        });
        let scan = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            stale_workspace_diff(&ctx, &ws)
        }));
        STALE_DISK_READ_OBSERVER.with(|observer| observer.set(None));
        let diff = scan.unwrap().unwrap();
        assert_eq!(diff.disk_only, ["large-untracked"]);
    }

    #[test]
    fn tracked_entries_ignore_the_user_file_list_template() {
        let env = ji_test_support::TestEnv::new();
        env.add_config("[templates]\nfile_list = '\"\"'\n");
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::write(root.join("file"), "content").unwrap();
        std::os::unix::fs::symlink("file", root.join("link")).unwrap();
        env.jj(&root, &["status"]);
        let root = std::fs::canonicalize(root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let ws = assess_default_workspace(&ctx).unwrap();
        let entries = tracked_files(&ctx, &ws).unwrap();
        assert_eq!(
            entries.len(),
            2,
            "explicit machine template must override the empty user template"
        );
        assert_eq!(
            entries,
            [
                TrackedEntry {
                    path: "file".into(),
                    file_type: "file".into()
                },
                TrackedEntry {
                    path: "link".into(),
                    file_type: "symlink".into()
                },
            ]
        );
    }

    #[test]
    fn tracked_entry_json_preserves_paths_and_rejects_unknown_fields_and_types() {
        // Parser-only path data; no control characters are created on disk.
        let path = "a\n{\"path\":\"forged\",\"type\":\"file\"}\x1e\x1f";
        for file_type in ["file", "symlink", "tree", "git-submodule", "conflict"] {
            let raw = serde_json::json!({"path": path, "type": file_type});
            let parsed = parse_tracked_files(&raw.to_string()).unwrap();
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].path, path);
            assert_eq!(parsed[0].file_type, file_type);
        }
        for (raw, guard) in [
            (
                serde_json::json!({"path": "a", "type": "file", "extra": true}),
                "unknown field",
            ),
            (serde_json::json!({"path": "a"}), "missing field"),
            (
                serde_json::json!({"path": "a", "type": "other"}),
                "unknown tracked file type",
            ),
        ] {
            let error = parse_tracked_files(&raw.to_string()).unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
    }

    #[test]
    fn operation_json_readers_use_the_real_runner_with_forged_attributes() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        let forged = format!(
            "work\x1e\x1f\n{}",
            serde_json::json!({"id": op_id('a'), "snapshot": true, "description": ""})
        );
        env.jj(&root, &["describe", "--message", &forged]);
        let root = std::fs::canonicalize(root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let head = resolved_op_head(&ctx).unwrap();
        let ops = op_log(&ctx, 100).unwrap();
        assert_eq!(ops[0].id, head);
        let expected_time = env.jj(
            &root,
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "--limit",
                "1",
                "--template",
                r#"self.time().start().local().format("%H:%M")"#,
            ],
        );
        assert_eq!(ops[0].time, expected_time.trim_end());
        assert!(is_clock_time(&ops[0].time), "{:?}", ops[0].time);
        assert!(ops[0].attributes.contains("work"), "{}", ops[0].attributes);
        let stale = stale_snapshot_log(&ctx, &head).unwrap();
        assert_eq!(stale.len(), ops.len());
        assert_eq!(stale[0].id, head);
        assert_eq!(stale[0].parents, [ops[1].id.clone()]);
        assert!(only_routine_ops_since(&ctx, &head, 100).unwrap());
        assert!(!only_routine_ops_since(&ctx, &ops[1].id, 100).unwrap());
    }

    #[test]
    fn operation_and_preserved_commit_json_readers_enforce_cardinality() {
        let op = serde_json::json!({"id": op_id('a')});
        let error = jj_json::json_line::<OpIdRecord>(&format!("{op}\n{op}"), "head")
            .err()
            .unwrap();
        assert!(error.to_string().contains("exactly one"), "{error:#}");
        let commit = serde_json::json!({"commit_id": "a".repeat(40)});
        let error =
            jj_json::json_line::<CommitIdRecord>(&format!("{commit}\n{commit}"), "preserved")
                .err()
                .unwrap();
        assert!(error.to_string().contains("exactly one"), "{error:#}");
        let error =
            jj_json::json_opt_line::<CommitIdRecord>(&format!("{commit}\n{commit}"), "visible")
                .err()
                .unwrap();
        assert!(error.to_string().contains("at most one"), "{error:#}");
        assert!(
            jj_json::json_opt_line::<CommitIdRecord>("", "visible")
                .unwrap()
                .is_none()
        );
        for raw in [
            serde_json::json!({"commit_id": "@"}),
            serde_json::json!({"commit_id": "A".repeat(40)}),
        ] {
            let error = jj_json::json_line::<CommitIdRecord>(&raw.to_string(), "preserved")
                .err()
                .unwrap();
            assert!(format!("{error:#}").contains("commit id"), "{error:#}");
        }
    }

    fn stale_op(
        id: char,
        parents: &[char],
        snapshot: bool,
        workspace: &str,
    ) -> StaleSnapshotOperation {
        StaleSnapshotOperation {
            id: OpHeadId::parse(&op_id(id)).unwrap(),
            parents: parents
                .iter()
                .map(|&c| OpHeadId::parse(&op_id(c)).unwrap())
                .collect(),
            snapshot,
            workspace_symbol: workspace.to_owned(),
            description: String::new(),
        }
    }

    fn stale_op_record(op: &StaleSnapshotOperation) -> String {
        format!(
            "{}\n",
            serde_json::json!({
                "id": op.id.as_str(), "parents": op.parents.iter().map(OpHeadId::as_str).collect::<Vec<_>>(),
                "snapshot": op.snapshot, "workspace": op.workspace_symbol, "description": op.description
            })
        )
    }

    #[test]
    fn stale_snapshot_parser_preserves_fields_and_missing_workspace() {
        let mut merge = stale_op('3', &['1', '2'], true, "\"a\\\"b\"@");
        merge.description = format!(
            "description\x1e\x1f\n{}",
            stale_op_record(&stale_op('f', &['0'], true, "forged@"))
        );
        let root = stale_op('0', &[], false, "");
        let output = stale_op_record(&merge) + &stale_op_record(&root);
        assert_eq!(
            parse_stale_snapshot_log(&output).unwrap(),
            vec![merge, root]
        );
    }

    #[test]
    fn stale_snapshot_parser_requires_exact_framing() {
        let valid = stale_op_record(&stale_op('1', &['0'], true, "obs@"));
        for (field, guard) in [("description", "missing field"), ("extra", "unknown field")] {
            let mut bad: serde_json::Value = serde_json::from_str(&valid).unwrap();
            if field == "extra" {
                bad[field] = true.into();
            } else {
                bad.as_object_mut().unwrap().remove(field);
            }
            let error = parse_stale_snapshot_log(&bad.to_string()).unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
        let error = parse_stale_snapshot_log(&(valid.clone() + &valid)).unwrap_err();
        assert!(error.to_string().contains("duplicate"), "{error:#}");
        let error = parse_stale_snapshot_log("").unwrap_err();
        assert!(error.to_string().contains("empty"), "{error:#}");
        assert!(parse_stale_snapshot_log(valid.trim_end_matches('\n')).is_ok());
    }

    #[test]
    fn stale_snapshot_parser_requires_exact_scalars_and_ids() {
        let valid = stale_op_record(&stale_op('1', &['0'], true, "obs@"));
        for (field, bad, guard) in [
            ("snapshot", serde_json::json!("true"), "expected a boolean"),
            ("snapshot", serde_json::json!(null), "expected a boolean"),
            ("workspace", serde_json::json!(null), "expected a string"),
            ("description", serde_json::json!(false), "expected a string"),
            ("id", serde_json::json!("@"), "operation id"),
            ("id", serde_json::json!("A".repeat(128)), "operation id"),
            (
                "parents",
                serde_json::json!([op_id('b'), "short"]),
                "operation id",
            ),
            (
                "parents",
                serde_json::json!([op_id('b'), "g".repeat(128)]),
                "operation id",
            ),
            (
                "parents",
                serde_json::json!(op_id('b')),
                "expected a sequence",
            ),
        ] {
            let mut record: serde_json::Value = serde_json::from_str(&valid).unwrap();
            record[field] = bad;
            let error = parse_stale_snapshot_log(&record.to_string()).unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
    }

    fn stale_snapshot_graph() -> Vec<StaleSnapshotOperation> {
        vec![
            stale_op('3', &['1', '2'], false, "obs@"),
            stale_op('2', &['0'], true, "obs@"),
            stale_op('1', &['0'], false, "default@"),
            stale_op('0', &[], false, ""),
        ]
    }

    fn identify_test_snapshot(ops: &[StaleSnapshotOperation], head: char) -> StaleSnapshot {
        identify_stale_snapshot(
            ops,
            &OpHeadId::parse(&op_id('1')).unwrap(),
            &OpHeadId::parse(&op_id(head)).unwrap(),
            "obs",
        )
    }

    #[test]
    fn stale_snapshot_identifies_the_one_new_snapshot() {
        let mut ops = stale_snapshot_graph();
        // Unreachable records cannot supply a candidate even if their metadata matches.
        ops.push(stale_op('4', &['0'], true, "obs@"));
        assert_eq!(
            identify_test_snapshot(&ops, '3'),
            StaleSnapshot::Operation(ops[1].id.clone())
        );
    }

    #[test]
    fn stale_snapshot_none_excludes_pre_and_its_ancestors() {
        let mut ops = stale_snapshot_graph();
        ops[1].snapshot = false;
        ops[2].snapshot = true;
        ops[2].workspace_symbol = "obs@".to_owned();
        ops[3].snapshot = true;
        ops[3].workspace_symbol = "obs@".to_owned();
        assert_eq!(identify_test_snapshot(&ops, '3'), StaleSnapshot::Nothing);
    }

    #[test]
    fn stale_snapshot_two_candidates_are_unknown() {
        let mut ops = stale_snapshot_graph();
        ops[0].parents.push(OpHeadId::parse(&op_id('4')).unwrap());
        ops.push(stale_op('4', &['0'], true, "obs@"));
        assert_eq!(identify_test_snapshot(&ops, '3'), StaleSnapshot::Unknown);
    }

    #[test]
    fn stale_snapshot_pre_outside_window_is_unknown() {
        let mut ops = stale_snapshot_graph();
        ops.remove(2);
        assert_eq!(identify_test_snapshot(&ops, '3'), StaleSnapshot::Unknown);
    }

    #[test]
    fn stale_snapshot_after_a_clean_update_is_unknown() {
        for parents in [&['1'][..], &['0', '1'][..]] {
            let ops = vec![
                stale_op('2', parents, true, "obs@"),
                stale_op('1', &['0'], false, "default@"),
                stale_op('0', &[], false, ""),
            ];
            assert_eq!(identify_test_snapshot(&ops, '2'), StaleSnapshot::Unknown);
        }
    }

    #[test]
    fn stale_snapshot_with_an_unrecognized_recovery_parent_is_unknown() {
        let mut recovery = stale_op('2', &['1'], false, "");
        recovery.description = "recover lost workspace".to_owned();
        let ops = vec![
            stale_op('3', &['2'], true, "obs@"),
            recovery,
            stale_op('1', &['0'], false, "default@"),
        ];
        assert_eq!(identify_test_snapshot(&ops, '3'), StaleSnapshot::Unknown);
    }

    #[test]
    fn stale_snapshot_excludes_the_post_update_snapshot() {
        let mut ops = stale_snapshot_graph();
        ops.insert(0, stale_op('4', &['3'], true, "obs@"));
        assert_eq!(
            identify_test_snapshot(&ops, '4'),
            StaleSnapshot::Operation(ops[2].id.clone())
        );
    }

    #[test]
    fn stale_snapshot_excludes_other_or_missing_workspace() {
        for workspace in ["other@", ""] {
            let mut ops = stale_snapshot_graph();
            ops[1].workspace_symbol = workspace.to_owned();
            assert_eq!(identify_test_snapshot(&ops, '3'), StaleSnapshot::Nothing);
        }
    }

    #[test]
    fn stale_snapshot_matches_quoted_workspace_symbols() {
        let mut ops = stale_snapshot_graph();
        let workspace = "a\"b\n\x1e@";
        ops[1].workspace_symbol = workspace_head_revset(workspace);
        assert_eq!(
            identify_stale_snapshot(&ops, &ops[2].id, &ops[0].id, workspace),
            StaleSnapshot::Operation(ops[1].id.clone())
        );
        // A literal quote in the name is not the quoting of an ordinary name.
        ops[1].workspace_symbol = "\"obs\"@".to_owned();
        assert_eq!(
            identify_stale_snapshot(&ops, &ops[2].id, &ops[0].id, "\"obs\""),
            StaleSnapshot::Nothing
        );
    }

    #[test]
    fn stale_snapshot_recovery_uses_the_child_snapshot_or_reports_unknown() {
        // jj attributes the recovery operation to the recovered workspace
        // (jj 0.48.0, `lib/src/workspace.rs:792-793`).
        let mut recovery = stale_op('2', &['1'], false, "obs@");
        recovery.description = "recovery commit".to_owned();
        let mut ops = vec![
            stale_op('3', &['2'], true, "obs@"),
            recovery,
            stale_op('1', &['0'], false, "default@"),
        ];
        assert_eq!(
            identify_test_snapshot(&ops, '3'),
            StaleSnapshot::Operation(ops[0].id.clone())
        );
        ops[0].snapshot = false;
        assert_eq!(identify_test_snapshot(&ops, '3'), StaleSnapshot::Unknown);
        ops[0].description = "recovery commit".to_owned();
        assert_eq!(identify_test_snapshot(&ops, '3'), StaleSnapshot::Unknown);
    }

    #[test]
    fn preserved_commit_ids_are_full_lowercase_hashes() {
        for length in [40, 64] {
            let id = "a".repeat(length);
            assert_eq!(parse_preserved_commit_id(&id).unwrap(), id);
        }
        for bad in [
            "a".repeat(12),
            "a".repeat(39),
            "a".repeat(65),
            "A".repeat(40),
            "g".repeat(64),
            "a".repeat(40) + "\n",
            String::new(),
        ] {
            assert!(parse_preserved_commit_id(&bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn a_malformed_intervening_operation_record_is_an_error_not_a_silent_skip() {
        let expected = OpHeadId::parse(&op_id('a')).unwrap();
        let output = format!(
            "{}garbage\n{}",
            scan_record(&op_id('b'), true),
            scan_record(expected.as_str(), true)
        );
        let error = scan_only_routine_ops(&output, &expected, OpScan::Protection).unwrap_err();
        assert!(
            format!("{error:#}").contains("invalid JSON record at line 2"),
            "{error:#}"
        );
    }

    #[test]
    fn a_scan_record_fails_closed_on_arity_types_and_ids() {
        let expected = OpHeadId::parse(&op_id('a')).unwrap();
        let tail = scan_record(expected.as_str(), true);
        for (bad, guard) in [
            (
                serde_json::json!({"id": op_id('b'), "description": ""}),
                "missing field",
            ),
            (
                serde_json::json!({"id": op_id('b'), "snapshot": true}),
                "missing field",
            ),
            (
                serde_json::json!({"id": op_id('b'), "snapshot": true, "description": "", "extra": true}),
                "unknown field",
            ),
            (
                serde_json::json!({"id": op_id('b'), "snapshot": "true", "description": ""}),
                "expected a boolean",
            ),
            (
                serde_json::json!({"id": "@", "snapshot": true, "description": ""}),
                "operation id",
            ),
            (
                serde_json::json!({"id": "A".repeat(128), "snapshot": true, "description": ""}),
                "operation id",
            ),
        ] {
            let error =
                scan_only_routine_ops(&format!("{bad}\n{tail}"), &expected, OpScan::Protection)
                    .unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
        let error = scan_only_routine_ops("", &expected, OpScan::Protection).unwrap_err();
        assert!(error.to_string().contains("no records"), "{error:#}");
    }

    #[test]
    fn operation_scan_accepts_only_the_exact_git_export_description() {
        let expected = OpHeadId::parse(&op_id('a')).unwrap();
        for (description, routine) in [
            ("export git refs", true),
            ("import git refs", false),
            ("import git head", false),
            ("before export git refs", false),
            ("export git refs\nmore work", false),
        ] {
            let middle = serde_json::json!({
                "id": op_id('b'), "snapshot": false, "description": description,
            });
            let output = format!(
                "{}{middle}\n{}",
                scan_record(&op_id('c'), true),
                scan_record(expected.as_str(), false)
            );
            assert_eq!(
                scan_only_routine_ops(&output, &expected, OpScan::Protection).unwrap(),
                routine,
                "{description:?}"
            );
        }
    }

    #[test]
    fn a_scan_still_answers_the_two_ordinary_questions() {
        // The refusals above must not have cost the function its job.
        let expected = OpHeadId::parse(&"a".repeat(OP_ID_HEX_LEN)).unwrap();
        let other = "b".repeat(OP_ID_HEX_LEN);
        let third = "c".repeat(OP_ID_HEX_LEN);

        let snapshots_only = format!(
            "{}{}",
            scan_record(&other, true),
            scan_record(expected.as_str(), false),
        );
        assert!(
            scan_only_routine_ops(&snapshots_only, &expected, OpScan::Protection).unwrap(),
            "the protection recheck accepts its own snapshots"
        );
        assert!(
            !scan_only_routine_ops(&snapshots_only, &expected, OpScan::History).unwrap(),
            "a restore would take those edits back"
        );

        let real_work = format!(
            "{}{}",
            scan_record(&other, false),
            scan_record(expected.as_str(), false),
        );
        assert!(
            !scan_only_routine_ops(&real_work, &expected, OpScan::Protection).unwrap(),
            "an operation other than a snapshot or Git export stops the scan"
        );

        let absent = format!("{}{}", scan_record(&other, true), scan_record(&third, true));
        assert!(
            !scan_only_routine_ops(&absent, &expected, OpScan::Protection).unwrap(),
            "not found within the limit is the fail-closed answer, not an error"
        );
    }

    #[test]
    fn an_empty_record_is_refused_rather_than_dropped_before_it_can_be_checked() {
        let expected = OpHeadId::parse(&op_id('a')).unwrap();
        let raw = format!(
            "{}\n{}",
            scan_record(&op_id('b'), true),
            scan_record(expected.as_str(), true)
        );
        let error = scan_only_routine_ops(&raw, &expected, OpScan::Protection).unwrap_err();
        assert!(error.to_string().contains("empty record"), "{error:#}");
        let raw = format!(
            "{}\n{}",
            op_log_record(&op_id('b'), "one", false, false),
            op_log_record(&op_id('a'), "two", false, true)
        );
        let error = parse_op_log_records(&raw).unwrap_err();
        assert!(error.to_string().contains("empty record"), "{error:#}");
    }

    #[test]
    fn operation_json_records_allow_a_missing_final_newline() {
        let expected = OpHeadId::parse(&op_id('a')).unwrap();
        let raw = scan_record(expected.as_str(), true);
        assert!(
            scan_only_routine_ops(raw.trim_end_matches('\n'), &expected, OpScan::Protection)
                .unwrap()
        );
        let raw = op_log_record(expected.as_str(), "one", false, true);
        assert_eq!(
            parse_op_log_records(raw.trim_end_matches('\n'))
                .unwrap()
                .len(),
            1
        );
        let error =
            parse_op_log_records(raw.trim_end_matches('\n').trim_end_matches('}')).unwrap_err();
        assert!(error.to_string().contains("invalid JSON"), "{error:#}");
    }

    #[test]
    fn operation_flags_must_be_json_booleans() {
        let expected = OpHeadId::parse(&op_id('a')).unwrap();
        for value in [" true", "true ", "\ntrue", "false"] {
            let record =
                serde_json::json!({"id": expected.as_str(), "snapshot": value, "description": ""});
            let error = scan_only_routine_ops(&record.to_string(), &expected, OpScan::Protection)
                .unwrap_err();
            assert!(
                format!("{error:#}").contains("expected a boolean"),
                "{error:#}"
            );
            for field in ["snapshot", "current"] {
                let mut record: serde_json::Value =
                    serde_json::from_str(&op_log_record(expected.as_str(), "", false, true))
                        .unwrap();
                record[field] = value.into();
                let error = parse_op_log_records(&record.to_string()).unwrap_err();
                assert!(
                    format!("{error:#}").contains("expected a boolean"),
                    "{error:#}"
                );
            }
        }
    }

    #[test]
    fn a_scan_validates_every_record_before_it_answers() {
        // Decoding is separated from deciding. Returning the moment the expected
        // id appears would leave the older records after it unread; they cannot
        // hide intervening work, but an unreadable record must still be an
        // error.
        let expected = OpHeadId::parse(&"a".repeat(OP_ID_HEX_LEN)).unwrap();
        let trailing_garbage = format!("{}garbage\n", scan_record(expected.as_str(), true));
        assert!(
            scan_only_routine_ops(&trailing_garbage, &expected, OpScan::Protection).is_err(),
            "a record after the expected id must still be read"
        );
    }

    #[test]
    fn enrichment_records_are_refused_rather_than_dropped() {
        let id = "k".repeat(32);
        let good =
            serde_json::json!({"change_id": id, "bookmarks": ["main"], "description": "desc"});
        let (revs, bms) = parse_workspace_revisions_with_bookmarks(&good.to_string()).unwrap();
        assert_eq!((revs.len(), bms.len()), (1, 1));
        let empty = serde_json::json!({"change_id": id, "bookmarks": [], "description": "desc"});
        assert_eq!(
            parse_workspace_revisions_with_bookmarks(&empty.to_string())
                .unwrap()
                .1,
            [] as [(String, String); 0]
        );
        let parse = |out: &str| parse_workspace_revisions_with_bookmarks(out).map(|_| ());
        for (field, value, guard) in [
            ("change_id", serde_json::json!("nope"), "change id"),
            ("extra", serde_json::json!(true), "unknown field"),
            ("change_id", serde_json::Value::Null, "expected a string"),
            (
                "bookmarks",
                serde_json::json!("main"),
                "expected a sequence",
            ),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            let error = parse(&bad.to_string()).unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
        let mut missing = good.clone();
        missing.as_object_mut().unwrap().remove("change_id");
        let error = parse(&missing.to_string()).unwrap_err();
        assert!(format!("{error:#}").contains("missing field"), "{error:#}");
        let raw = good.to_string();
        for (out, guard) in [
            (raw[..raw.len() - 1].to_string(), "EOF"),
            (format!("{raw}\n\n{raw}"), "empty record"),
            (format!("{raw}\n<Error: unavailable>"), "JSON record"),
        ] {
            let error = parse(&out).unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
    }

    /// One [`RICH_LIST_TEMPLATE`] record.
    fn rich_list_record(name: &str, change: &str, chain: serde_json::Value) -> String {
        serde_json::json!({
            "name": name, "root": format!("/w/{name}"), "change_id": change,
            "description": "", "chain": chain,
        })
        .to_string()
    }

    #[test]
    fn a_rich_list_chain_is_decoded_whole_or_refused() {
        let def = "k".repeat(32);
        let obs = "m".repeat(32);
        let rev = "n".repeat(32);
        let element =
            serde_json::json!({"change_id": rev, "bookmarks": ["feat"], "description": "d\n"})
                .to_string();
        let out = format!(
            "{}\n{}",
            rich_list_record("default", &def, serde_json::json!([])),
            rich_list_record("obs", &obs, serde_json::json!([element])),
        );
        let listed = parse_rich_workspace_list(&out).unwrap();
        assert_eq!(listed.len(), 2);
        let (entry, (revs, bms)) = &listed[1];
        assert_eq!(entry.name, "obs");
        assert_eq!(revs.len(), 1);
        assert_eq!(
            (revs[0].change_id.as_str(), revs[0].description.as_str()),
            (rev.as_str(), "d")
        );
        assert_eq!(bms, &[("feat".to_string(), rev.clone())]);
        assert!(listed[0].1.0.is_empty());

        let base = rich_list_record("default", &def, serde_json::json!([]));
        for (chain, guard) in [
            // An inline template error in place of the list is not JSON.
            (r#""<Error: Failed to evaluate revset>""#.to_string(), "invalid JSON record"),
            (r#"["<Error: x>"]"#.to_string(), "revisions of workspace obs"),
            (r#"[""]"#.to_string(), "revisions of workspace obs"),
            (
                format!("[{}]", serde_json::json!(serde_json::json!({"change_id": rev, "bookmarks": [], "description": "", "x": 1}).to_string())),
                "unknown field",
            ),
        ] {
            let obs_line = format!(
                r#"{{"name":"obs","root":"/w/obs","change_id":"{obs}","description":"","chain":{chain}}}"#
            );
            let error = parse_rich_workspace_list(&format!("{base}\n{obs_line}"))
                .err()
                .expect("a broken chain must be refused");
            assert!(format!("{error:#}").contains(guard), "{chain}: {error:#}");
        }
        // A record without its chain is not a rich record.
        let bare = serde_json::json!({"name": "obs", "root": "/w/obs", "change_id": obs, "description": ""});
        assert!(parse_rich_workspace_list(&format!("{base}\n{bare}")).is_err());
        // The identity checks are the shared ones: a second anchor is refused.
        let twice = format!("{base}\n{base}");
        assert!(
            format!(
                "{:#}",
                parse_rich_workspace_list(&twice).err().expect("refused")
            )
            .contains("more than once")
        );
    }

    #[test]
    fn the_rich_list_chain_starts_at_the_anchor_workspace() {
        assert!(
            RICH_LIST_TEMPLATE.contains(&format!(r#"revset("{ANCHOR_WORKSPACE}@..commit_id("#))
        );
        assert_eq!(
            RICH_LIST_TEMPLATE.matches(workspace_chain_expr!()).count(),
            2
        );
    }

    #[test]
    fn enrichment_survives_a_divergent_workspace_head() {
        // A *divergent* change id (two visible commits sharing it, as
        // concurrent rewrites in separate workspaces produce) does not resolve
        // as a revset (`RevsetResolutionError::DivergentChangeId`). Enrichment
        // queries that interpolated it would fail every ji command and TUI
        // refresh against a repository jj considers usable.
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        // A non-empty base, so the last-modified column has something to find.
        std::fs::write(root.join("f"), "x\n").unwrap();
        // `commit`, so the new workspace (on `default@`'s parents) sits on it.
        env.jj(&root, &["commit", "--message", "base"]);
        let ws = env.path().join("ws");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "obs",
                ws.to_str().unwrap(),
            ],
        );

        // Make `obs@`'s change id divergent (two visible commits sharing it).
        // That takes *concurrent* rewrites, which is what `--at-operation` on a
        // mutating command produces: the second describe branches from an
        // operation that never saw the first.
        let obs_id = env
            .jj(
                &ws,
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    "@",
                    "--template",
                    "change_id",
                ],
            )
            .trim()
            .to_string();
        let before = env
            .jj(
                &root,
                &[
                    "op",
                    "log",
                    "--no-graph",
                    "--limit",
                    "1",
                    "--template",
                    "id",
                ],
            )
            .trim()
            .to_string();
        // `jj describe` takes its revset positionally; it has no `--revision`.
        env.jj(&root, &["describe", &obs_id, "--message", "one"]);
        env.jj(
            &root,
            &[
                &format!("--at-operation={before}"),
                "describe",
                &obs_id,
                "--message",
                "two",
            ],
        );
        // `change_id(..)` selects every revision carrying the id; the *bare* id
        // does not resolve once it is divergent ("Change ID … is divergent").
        let divergent = env.jj(
            &root,
            &[
                "log",
                "--no-graph",
                "--revision",
                &format!("change_id({obs_id})"),
                "--template",
                r#""x\n""#,
            ],
        );
        assert!(
            divergent.lines().filter(|l| !l.is_empty()).count() >= 2,
            "the fixture must actually be divergent: {divergent:?}"
        );

        let root = std::fs::canonicalize(&root).unwrap();
        let ctx = crate::workspace_link::RepoContext::anchor_between_with_env(
            &root,
            &root,
            JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();

        let listed = match list_workspaces(&ctx) {
            Ok(listed) => listed,
            Err(e) => panic!("a divergent change id must not lock ji out: {e:#}"),
        };
        assert_eq!(listed.len(), 2, "both workspaces must still be listed");
        // Addressed by workspace symbol, the divergent workspace still has a
        // last-modified time; a bare change id would not resolve and read as
        // "no timestamp".
        assert!(
            listed.iter().all(|ws| ws.last_modified.is_some()),
            "every workspace keeps its last-modified time"
        );
    }

    #[test]
    fn a_failed_enrichment_query_is_not_a_workspace_with_no_bookmarks() {
        // A swallowed enrichment failure would leave the workspace with no
        // bookmarks and no revisions, and `create_or_switch` would then create
        // a second workspace for a bookmark that already has one.
        //
        // The seam is `set_phase_hook`, which fires before every identity
        // proof, including the one inside each enrichment call's command
        // builder.
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        env.jj(&root, &["commit", "--message", "base"]);
        let ws = env.path().join("ws");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "obs",
                ws.to_str().unwrap(),
            ],
        );
        let root = std::fs::canonicalize(&root).unwrap();
        let jj_env = JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf());
        let mut ctx =
            crate::workspace_link::RepoContext::anchor_between_with_env(&root, &root, jj_env)
                .unwrap();

        // The control: enrichment succeeds and the list is usable.
        let listed = match list_workspaces(&ctx) {
            Ok(listed) => listed,
            Err(e) => panic!("the fixture must list cleanly: {e:#}"),
        };
        assert_eq!(listed.len(), 2);

        // Break the repository after the first query's proof, so the *enrichment*
        // call is the one that fails. `proofs_taken` counts from
        // `set_phase_hook`: index 0 is the rich list's own proof (which carries
        // every non-default chain) and index 1 is the default workspace's
        // history query. A failing chain is covered by
        // `a_chain_that_fails_inside_the_template_fails_the_list`.
        let moved = root.join(".jj");
        ctx.set_phase_hook(move |n| {
            if n == 1 {
                std::fs::rename(moved.join("repo"), moved.join("repo-moved")).unwrap();
            }
        });

        let Err(err) = list_workspaces(&ctx) else {
            panic!("a failed enrichment query must not read as a workspace with no bookmarks");
        };
        // The message must name the *enrichment* call, not merely be some
        // error. Once the repository is moved every later query fails too, so
        // checking only that an error happened would pass with the enrichment
        // failure discarded.
        let text = format!("{err:#}");
        assert!(
            text.contains("reading revisions and bookmarks for the default workspace"),
            "the enrichment failure must be the one that surfaced, rather than \
             a later query's: {text}"
        );
    }

    /// A repository with one described, non-empty commit (`base`) under an
    /// empty `@`, and a context over it.
    fn config_policy_fixture() -> (ji_test_support::TestEnv, RepoContext, String) {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::write(root.join("f"), "x\n").unwrap();
        env.jj(&root, &["commit", "--message", "base"]);
        let base = env
            .jj(
                &root,
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    "@-",
                    "--template",
                    "change_id",
                ],
            )
            .trim()
            .to_string();
        let root = std::fs::canonicalize(&root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        (env, ctx, base)
    }

    #[test]
    fn retry_requires_the_primary_internal_error_and_two_short_operation_ids() {
        let message = "Internal error: The repo was loaded at operation 0123456789ab, \
            which seems to be a sibling of the working copy's operation cdef12345678";
        let matches = |stderr: &str| {
            JjCommandError::for_test(&["new", "--message", message], stderr).sibling_operation()
        };
        assert!(matches(&format!(
            "Concurrent modification detected\n{message}\nHint: recover"
        )));
        for other in [
            String::new(),
            format!("Error:\n{message}"),
            format!("Internal error: another failure\n{message}"),
            format!("Config error: unavailable\n{message}"),
            format!("Hint: {message}"),
            format!("Caused by:\n{message}"),
            message.replace("Internal error:", "Error:"),
            message.replace("0123456789ab", "0123456789"),
            message.replace("cdef12345678", "cdef1234567g"),
            format!("{message} trailing text"),
        ] {
            assert!(!matches(&other), "{other:?}");
        }
    }

    #[test]
    fn diverged_heads_require_the_primary_jj_diagnostic() {
        let message = r#"The "@" expression resolved to more than one operation"#;
        let check = |stderr: &str| {
            diverged_op_heads(&classify_jj_nonzero(
                &["log", "--revision", message],
                stderr.as_bytes(),
            ))
        };
        assert!(check(&format!(
            "Warning: note\nError: {message}\nHint: choose one"
        )));
        assert!(!check("Error: invalid revision"));
        assert!(!check(&format!("Error: other\nHint: {message}")));
        assert!(!check(&format!("Internal error: other\nError: {message}")));
        assert!(!check(&format!("Error: path {message}")));
        assert!(!diverged_op_heads(&anyhow::anyhow!("{message}")));
    }

    #[test]
    fn retry_diverged_heads_preserves_the_last_read_error() {
        let (_env, ctx, _) = config_policy_fixture();
        let attempts = std::cell::Cell::new(0);
        let err = read_reconciling::<()>(&ctx, || {
            let n = attempts.get() + 1;
            attempts.set(n);
            Err(classify_jj_nonzero(
                &["log"],
                br#"Error: The "@" expression resolved to more than one operation"#,
            )
            .context(format!("read {n}")))
        })
        .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            r#"read 5: jj log failed: Error: The "@" expression resolved to more than one operation"#
        );
        assert_eq!(attempts.get(), 5);
    }

    fn command_env(cmd: &Command, key: &str) -> Option<String> {
        cmd.get_envs()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
    }

    /// A `change_id` alias can make the graph marker name another real
    /// revision (here the parent). The isolated cross-check against the graph's
    /// own revset drops a mapping outside it, so the row cannot select a
    /// revision the graph does not show.
    #[test]
    fn a_change_id_alias_cannot_map_a_graph_row_outside_the_revset() {
        let (env, ctx, base) = config_policy_fixture();
        let at = env
            .jj(
                ctx.root(),
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    "@",
                    "--template",
                    "change_id",
                ],
            )
            .trim()
            .to_string();
        env.add_config(&format!(
            "revsets.log = \"@\"\n[template-aliases]\nchange_id = '\"{base}\"'\n"
        ));
        let (_, heads) = log_graph_with_heads(&ctx, Some(r#""row""#)).unwrap();
        assert!(
            heads.iter().flatten().all(|id| *id == at),
            "only the shown revision may be mapped: {heads:?} (base {base})"
        );
    }

    /// A `revsets.log` built on the user's own revset alias still maps its
    /// rows: the cross-check evaluates the shown set under the user's config.
    #[test]
    fn a_user_alias_in_revsets_log_keeps_graph_rows_mapped() {
        let (env, ctx, _) = config_policy_fixture();
        let at = env
            .jj(
                ctx.root(),
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    "@",
                    "--template",
                    "change_id",
                ],
            )
            .trim()
            .to_string();
        env.add_config("revsets.log = \"mine2\"\n[revset-aliases]\nmine2 = '@'\n");
        let (_, heads) = log_graph_with_heads(&ctx, Some(r#""row""#)).unwrap();
        assert!(
            heads.iter().flatten().any(|id| *id == at),
            "the shown revision must stay selectable: {heads:?}"
        );
    }

    /// Diverge the op heads so that merging them must rebase a commit: rewrite
    /// `base` (rebasing `@`), and concurrently add a child of the old `base`.
    fn diverge_op_heads(env: &ji_test_support::TestEnv, ctx: &RepoContext, base: &str) {
        let root = ctx.root();
        let op = env
            .jj(
                root,
                &[
                    "op",
                    "log",
                    "--no-graph",
                    "--limit",
                    "1",
                    "--template",
                    "id",
                ],
            )
            .trim()
            .to_string();
        env.jj(
            root,
            &[
                "--ignore-working-copy",
                "describe",
                base,
                "--message",
                "base2",
            ],
        );
        env.jj(
            root,
            &[
                "--ignore-working-copy",
                &format!("--at-operation={op}"),
                "new",
                base,
                "--message",
                "concurrent",
            ],
        );
        assert_eq!(
            read_op_heads(ctx).unwrap().as_slice().len(),
            2,
            "the fixture must diverge"
        );
    }

    /// An isolated read never merges diverged operation heads: merging can
    /// rebase commits, and under the isolated config they would carry no
    /// identity or signing. The read builder refuses instead, merging nothing.
    #[test]
    fn an_isolated_read_never_merges_diverged_operations() {
        let (env, ctx, base) = config_policy_fixture();
        diverge_op_heads(&env, &ctx, &base);
        let err = run_jj_inner(
            ctx.env(),
            jj_read_cmd(&ctx, OutputMode::Machine).unwrap(),
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                TMPL_CHANGE_ID,
            ],
        )
        .expect_err("an isolated read must not resolve diverged heads");
        assert!(diverged_op_heads(&err), "{err:#}");
        assert_eq!(
            read_op_heads(&ctx).unwrap().as_slice().len(),
            2,
            "nothing was merged"
        );
    }

    /// `run_jj_read` lets jj merge under the user's config, then reads.
    #[test]
    fn run_jj_read_reconciles_diverged_operations_under_user_config() {
        let (env, ctx, base) = config_policy_fixture();
        diverge_op_heads(&env, &ctx, &base);
        let out = run_jj_read(
            &ctx,
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                TMPL_CHANGE_ID,
            ],
        )
        .unwrap();
        assert_ne!(out, "", "the read answered");
        assert_eq!(
            read_op_heads(&ctx).unwrap().as_slice().len(),
            1,
            "jj merged the heads"
        );
    }

    /// User-layer aliases that invert emptiness do not reach a read.
    #[test]
    fn reads_ignore_user_aliases() {
        let (env, ctx, _) = config_policy_fixture();
        env.add_config(
            "[template-aliases]\nempty = \"false\"\n[revset-aliases]\n\"empty()\" = \"none()\"\n",
        );
        let template = r#"json({"empty" => empty}) ++ "\n""#;
        let excluded = run_jj_read(
            &ctx,
            &[
                "log",
                "--no-graph",
                "--revision",
                "@ ~ empty()",
                "--template",
                template,
            ],
        )
        .unwrap();
        assert_eq!(excluded, "", "the builtin empty() excludes the empty @");
        let at = run_jj_read(
            &ctx,
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                template,
            ],
        )
        .unwrap();
        assert_eq!(at, r#"{"empty":true}"#);
    }

    /// Shortest prefixes are disambiguated within the user's
    /// `revsets.short-prefixes` (which defaults to `revsets.log`), the set jj
    /// resolves a typed prefix against, so the prefix ji shows names the same
    /// commit in the user's own jj.
    #[test]
    fn shortest_prefixes_follow_the_users_short_prefixes() {
        for setting in ["short-prefixes", "log"] {
            // A fresh fixture per case: `add_config` appends a file, so a
            // reused one would keep the first case's setting active.
            let (env, ctx, _) = config_policy_fixture();
            let root = ctx.root().to_path_buf();
            for _ in 0..17 {
                env.jj(&root, &["new"]);
            }
            let ids: Vec<String> = env
                .jj(
                    &root,
                    &[
                        "log",
                        "--no-graph",
                        "--revision",
                        "all()",
                        "--template",
                        "change_id ++ \"\\n\"",
                    ],
                )
                .lines()
                .map(str::to_owned)
                .collect();
            // More ids than the 16-letter alphabet: at least two share a first
            // letter, so one of them needs two characters among all commits but
            // only one within a set holding just itself.
            let colliding = ids
                .iter()
                .find(|id| {
                    ids.iter()
                        .filter(|other| other.as_bytes()[0] == id.as_bytes()[0])
                        .count()
                        > 1
                })
                .unwrap()
                .clone();
            env.add_config(&format!("[revsets]\n{setting} = \"{colliding}\"\n"));
            let shortened = shortest_change_ids(&ctx, &[&colliding]).unwrap();
            let prefix = &shortened[&colliding];
            assert_eq!(prefix, &colliding[..1], "revsets.{setting}");
            let resolved = env.jj(
                &root,
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    prefix,
                    "--template",
                    "change_id",
                ],
            );
            assert_eq!(resolved.trim(), colliding, "revsets.{setting}");
        }
    }

    /// Only the ids asked about are answered: a user `change_id` alias that
    /// renders another revision cannot add an entry for it.
    #[test]
    fn shortest_prefixes_answer_only_requested_ids() {
        let (env, ctx, base) = config_policy_fixture();
        env.add_config("[template-aliases]\nchange_id = \"parents.first().change_id()\"\n");
        let at = {
            let out = run_jj_read(
                &ctx,
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    "@",
                    "--template",
                    "change_id",
                ],
            )
            .unwrap();
            out.trim().to_owned()
        };
        let shortened = shortest_change_ids(&ctx, &[&at]).unwrap();
        assert!(!shortened.contains_key(&base), "{shortened:?}");
    }

    /// A mutation still runs under the user's config: a user-layer
    /// `immutable_heads()` protects `base` from `abandon`.
    #[test]
    fn mutations_keep_user_config() {
        let (env, ctx, base) = config_policy_fixture();
        env.add_config("[revset-aliases]\n\"immutable_heads()\" = \"@-\"\n");
        let err = run_jj(&ctx, &["abandon", "--", &base])
            .expect_err("abandoning a user-immutable commit must fail");
        assert!(format!("{err:#}").contains("immutable"), "{err:#}");
    }

    /// The read builder replaces an inherited `JJ_CONFIG`; the mutation
    /// builder passes it through.
    #[test]
    fn an_inherited_jj_config_reaches_mutations_and_not_reads() {
        let (env, ctx, _) = config_policy_fixture();
        let fixture = env
            .env_map()
            .get(std::ffi::OsStr::new("JJ_CONFIG"))
            .expect("TestEnv sets JJ_CONFIG")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            command_env(
                &jj_read_cmd(&ctx, OutputMode::Machine).unwrap(),
                "JJ_CONFIG"
            ),
            Some(String::new())
        );
        assert_eq!(
            command_env(&jj_cmd(&ctx, OutputMode::Machine).unwrap(), "JJ_CONFIG"),
            Some(fixture)
        );
    }

    /// A `revset()` that fails while the template renders does not fail jj:
    /// it prints `<Error: …>` inline and exits 0. The list must still fail,
    /// and through the chain's decode, never as a workspace with no revisions.
    #[test]
    fn a_chain_that_fails_inside_the_template_fails_the_list() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        let ws = env.path().join("ws");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "obs",
                ws.to_str().unwrap(),
            ],
        );
        let root = std::fs::canonicalize(&root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        // Runtime-dependent, so it fails during rendering rather than parsing
        // (a literal missing symbol is rejected at parse time with exit 1).
        let broken = RICH_LIST_TEMPLATE.replace(
            r#"revset("default@..commit_id(""#,
            r#"revset("nosuch" ++ name ++ "@..commit_id(""#,
        );
        assert_ne!(broken, RICH_LIST_TEMPLATE, "the substitution must apply");
        let raw = env.jj_output(&root, &["workspace", "list", "--template", &broken]);
        assert!(raw.status.success(), "jj itself must exit 0 here: {raw:?}");
        assert!(
            String::from_utf8_lossy(&raw.stdout).contains("<Error"),
            "{raw:?}"
        );

        let Err(err) = list_workspaces_with(&ctx, &broken) else {
            panic!("an inline template error must not read as a workspace with no revisions");
        };
        let text = format!("{err:#}");
        assert!(text.contains("workspace list"), "{text}");
    }

    fn bookmark_hit_record(name: &str, change: &str, targets: serde_json::Value) -> String {
        serde_json::json!({
            "bookmarks": [{"name": name, "target": targets}],
            "change_id": change,
        })
        .to_string()
    }

    #[test]
    fn a_bookmark_hit_that_cannot_be_read_stops_every_bookmark_mutation() {
        let id = "k".repeat(32);
        let other = "m".repeat(32);
        let target = serde_json::json!(["a".repeat(40)]);
        let good = bookmark_hit_record("main", &id, target.clone());
        let hits = parse_bookmark_hits(&good, "t").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "main");
        assert!(!hits[0].conflicted);

        let empty = serde_json::json!({"bookmarks": [], "change_id": id}).to_string();
        assert!(parse_bookmark_hits(&empty, "t").unwrap().is_empty());
        assert!(parse_bookmark_hits("", "t").unwrap().is_empty());

        let two = format!("{good}\n{}", bookmark_hit_record("main", &other, target));
        let error = parse_bookmark_hits(&two, "t")
            .err()
            .expect("two clean targets must fail");
        assert!(error.to_string().contains("two unconflicted targets"));
        assert_eq!(
            parse_bookmark_hits(&format!("{good}\n{good}"), "t")
                .unwrap()
                .len(),
            2
        );

        let conflict = serde_json::json!(["a".repeat(40), "b".repeat(40), null]);
        let conflicted = format!(
            "{}\n{}",
            bookmark_hit_record("main", &id, conflict.clone()),
            bookmark_hit_record("main", &other, conflict),
        );
        let hits = parse_bookmark_hits(&conflicted, "t").unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|hit| hit.conflicted));

        for (out, guard) in [
            (
                good.replace("\"name\":", "\"surplus\":true,\"name\":"),
                "unknown field",
            ),
            (
                good.replace("\"target\":", "\"remote\":\"origin\",\"target\":"),
                "unknown field",
            ),
            (
                good.replace("\"target\":", "\"name\":\"duplicate\",\"target\":"),
                "duplicate field",
            ),
            (good.replace("\"name\":\"main\",", ""), "missing field"),
            (good.replace(&"a".repeat(40), "nope"), "commit"),
            (good.replace(&id, "nope"), "invalid change id"),
            (good.replace("\"main\"", "true"), "expected a string"),
            (
                good.replace(&format!("[\"{}\"]", "a".repeat(40)), "null"),
                "expected a sequence",
            ),
            (format!("{good} trailing"), "invalid JSON record"),
            (format!("{good}\n\n{good}"), "empty record"),
        ] {
            let error = parse_bookmark_hits(&out, "t")
                .err()
                .expect("corrupt records must fail");
            assert!(
                format!("{error:#}").contains(guard),
                "expected {guard}: {error:#}"
            );
        }
    }

    #[test]
    fn a_conflicted_bookmark_is_read_as_conflicted_whatever_the_spelling() {
        // RefTarget terms, including a deleted side, determine conflict exactly.
        let out = bookmark_hit_record(
            "main",
            &"k".repeat(32),
            serde_json::json!(["a".repeat(40), "b".repeat(40), null]),
        );
        assert!(parse_bookmark_hits(&out, "t").unwrap()[0].conflicted);
    }

    #[test]
    fn a_bookmark_name_carrying_a_delimiter_stays_one_bookmark() {
        let hostile = "feat\x1fx\x01y";
        let out = bookmark_hit_record(
            hostile,
            &"k".repeat(32),
            serde_json::json!(["a".repeat(40)]),
        );
        let hits = parse_bookmark_hits(&out, "t").unwrap();
        assert_eq!(hits.len(), 1, "one bookmark must stay one bookmark");
        assert_eq!(hits[0].name, hostile, "and its name must arrive whole");
    }

    #[test]
    fn git_refs_parse_by_jjs_rules() {
        let parsed = |full: &str| GitRef::parse(full).map(|r| (r.kind, r.remote, r.name));
        for (full, kind, remote, name) in [
            ("refs/heads/feat/x", GitRefKind::Branch, "git", "feat/x"),
            ("refs/tags/HEAD", GitRefKind::Tag, "git", "HEAD"),
            ("refs/remotes/up/a/b", GitRefKind::RemoteBranch, "up", "a/b"),
        ] {
            assert_eq!(
                parsed(full),
                Some((kind, remote.to_string(), name.to_string()))
            );
            assert_eq!(GitRef::parse(full).unwrap().full_name(), full);
        }
        for ignored in [
            "refs/heads/HEAD",
            "refs/remotes/up/HEAD",
            "refs/remotes/git/x",
            "refs/remotes/up",
            "refs/notes/x",
        ] {
            assert_eq!(parsed(ignored), None, "{ignored}");
        }
    }

    /// Run `script` in the fixture's shell with `GIT_DIR` naming the
    /// repository's Git directory.
    fn git_script(env: &ji_test_support::TestEnv, ctx: &RepoContext, script: &str) {
        let git_dir = git_dir(ctx).unwrap();
        let out = env
            .audited_utility(
                Path::new("/bin/sh"),
                env.path(),
                &[
                    "-ec",
                    &format!("git() {{ command git --git-dir \"$0\" \"$@\"; }}; {script}"),
                    git_dir.to_str().unwrap(),
                ],
            )
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Pending follows what jj would import, not what Git holds: a ref jj has
    /// recorded at the same commit is not pending, for branches and for both
    /// forms of tag, and moving it makes it pending again.
    #[test]
    fn only_refs_jj_has_not_recorded_at_their_commit_are_pending() {
        let (env, ctx, _) = local_bookmark_fixture(false);
        let pending = || {
            let mut names: Vec<String> = pending_git_refs(&ctx, |_| true)
                .unwrap()
                .iter()
                .map(GitRef::full_name)
                .collect();
            names.sort();
            names
        };
        env.jj(ctx.root(), &["git", "export"]);
        assert_eq!(pending(), Vec::<String>::new());

        let annotated =
            "git -c user.name=T -c user.email=t@example.invalid tag --force --annotate --message m";
        git_script(
            &env,
            &ctx,
            &format!(
                "git branch side main; git tag light main; {annotated} heavy main; \
                 git tag blob \"$(echo x | git hash-object -w --stdin)\""
            ),
        );
        let all = ["refs/heads/side", "refs/tags/heavy", "refs/tags/light"];
        assert_eq!(pending(), all, "a tag that names no commit is ignored");
        env.jj(ctx.root(), &["git", "import"]);
        assert_eq!(pending(), Vec::<String>::new());

        git_script(
            &env,
            &ctx,
            &format!(
                "git branch --force side main~1; git tag --force light main~1; \
                 {annotated} heavy main~1"
            ),
        );
        assert_eq!(pending(), all);
    }

    /// A ref whose object is missing does not stop reads that do not want it.
    #[test]
    fn a_broken_git_ref_does_not_stop_the_read() {
        let (_env, ctx, _) = local_bookmark_fixture(false);
        let heads = git_dir(&ctx).unwrap().join("refs/heads");
        std::fs::create_dir_all(&heads).unwrap();
        std::fs::write(heads.join("broken"), format!("{}\n", "b".repeat(40))).unwrap();
        assert_eq!(pending_git_refs(&ctx, |r| r.name == "x").unwrap(), []);
    }

    /// A Git read that fails is an error, never "nothing pending".
    #[test]
    fn a_failed_git_read_is_an_error() {
        let (_env, ctx, _) = local_bookmark_fixture(false);
        assert_eq!(pending_git_refs(&ctx, |_| true).unwrap(), []);
        std::fs::remove_file(git_dir(&ctx).unwrap().join("HEAD")).unwrap();
        let error = pending_git_refs(&ctx, |_| true).expect_err("Git cannot open the directory");
        assert!(format!("{error:#}").contains("git"), "{error:#}");
    }

    /// Git refuses to start in a deleted directory unless it is sent elsewhere.
    /// The working directory is process-wide, so instead of ji's own, the
    /// fixture's `git` moves into a directory it then deletes and runs the real
    /// one with the arguments it was given.
    #[test]
    fn the_git_read_works_when_the_working_directory_was_deleted() {
        use std::os::unix::fs::PermissionsExt as _;
        let (env, ctx, _) = local_bookmark_fixture(false);
        let bin = env.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let gone = env.path().join("gone");
        let shim = bin.join("git");
        let old_path = env.env_map()[std::ffi::OsStr::new("PATH")]
            .to_str()
            .unwrap();
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\nmkdir '{0}' && cd '{0}' && rmdir '{0}' || exit 99\n\
                 PATH='{old_path}'\nexec git \"$@\"\n",
                gone.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The premise: without `-C`, Git fails there.
        let bare = env
            .audited_utility(&shim, env.path(), &["--git-dir", "/", "for-each-ref"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&bare.stderr).contains("current working directory"),
            "{bare:?}"
        );

        env.jj(ctx.root(), &["git", "export"]);
        git_script(&env, &ctx, "git branch side main");
        let mut vars = env.env_map().clone();
        vars.insert(
            "PATH".into(),
            format!("{}:{old_path}", bin.display()).into(),
        );
        let ctx = RepoContext::anchor_between_with_env(
            ctx.root(),
            ctx.root(),
            JjEnv::exact(vars, env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let pending = pending_git_refs(&ctx, |r| r.name == "side").unwrap();
        assert_eq!(pending.len(), 1);
    }

    fn local_bookmark_fixture(conflicted: bool) -> (ji_test_support::TestEnv, RepoContext, String) {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["describe", "--message", "base"]);
        env.jj(&root, &["bookmark", "create", "main"]);
        env.jj(&root, &["new", "--message", "head"]);
        let id = env.jj(
            &root,
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                "change_id",
            ],
        );
        let before = env.jj(
            &root,
            &[
                "op",
                "log",
                "--no-graph",
                "--limit",
                "1",
                "--template",
                "id",
            ],
        );
        env.jj(&root, &["bookmark", "set", "main", "--revision", "@"]);
        if conflicted {
            // Concurrent move and delete leave a null term in the local target.
            env.jj(
                &root,
                &[
                    &format!("--at-operation={before}"),
                    "bookmark",
                    "delete",
                    "main",
                ],
            );
            env.jj(&root, &["status"]);
        }
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        (env, ctx, id)
    }

    #[test]
    fn bookmark_hits_reads_a_resolved_local_ref() {
        let (_env, ctx, id) = local_bookmark_fixture(false);
        let hits = bookmark_hits(&ctx, "bookmarks()", "resolved fixture").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "main");
        assert_eq!(hits[0].change_id, id);
        assert!(!hits[0].conflicted);
        assert_eq!(bookmark_target(&ctx, "main").unwrap(), Some(id));
    }

    #[test]
    fn bookmark_hits_detects_a_conflicted_local_ref_with_a_deleted_side() {
        let (_env, ctx, id) = local_bookmark_fixture(true);
        let hits = bookmark_hits(&ctx, "bookmarks()", "conflicted fixture").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "main");
        assert_eq!(hits[0].change_id, id);
        assert!(hits[0].conflicted);
        let error = bookmark_target(&ctx, "main").unwrap_err();
        assert!(error.to_string().contains("bookmark 'main' is conflicted"));
    }

    /// One [`OP_LOG_TEMPLATE`] record, as jj would emit it.
    fn op_log_record(id: &str, description: &str, is_snapshot: bool, is_current: bool) -> String {
        format!(
            "{}\n",
            serde_json::json!({"id": id, "description": description,
            "snapshot": is_snapshot, "current": is_current,
            "attributes": "args: jj describe", "time": "15:15"})
        )
    }

    #[test]
    fn an_operation_log_record_that_cannot_be_read_aborts_rather_than_vanishing() {
        let good = op_log_record(&op_id('a'), "describe", false, true);
        let short = serde_json::json!({"id": op_id('b'), "description": "", "snapshot": false});
        let error = parse_op_log_records(&format!("{short}\n{good}")).unwrap_err();
        assert!(format!("{error:#}").contains("missing field"), "{error:#}");
    }

    #[test]
    fn an_operation_log_record_with_a_surplus_field_is_corrupt_framing() {
        let good = op_log_record(&op_id('a'), "describe", false, true);
        let mut extra: serde_json::Value = serde_json::from_str(&good).unwrap();
        extra["extra"] = true.into();
        let error = parse_op_log_records(&format!("{extra}\n{good}")).unwrap_err();
        assert!(format!("{error:#}").contains("unknown field"), "{error:#}");
    }

    #[test]
    fn an_operation_log_flag_is_a_boolean_rather_than_one_spelling_of_one() {
        let good = op_log_record(&op_id('a'), "", true, true);
        for field in ["snapshot", "current"] {
            for value in [
                serde_json::json!("true"),
                serde_json::json!(1),
                serde_json::json!(null),
            ] {
                let mut bad: serde_json::Value = serde_json::from_str(&good).unwrap();
                bad[field] = value;
                let error = parse_op_log_records(&bad.to_string()).unwrap_err();
                assert!(
                    format!("{error:#}").contains("expected a boolean"),
                    "{error:#}"
                );
            }
        }
        let ops = parse_op_log_records(&good).unwrap();
        assert!(ops[0].is_snapshot && ops[0].is_current);
    }

    #[test]
    fn an_operation_log_id_is_validated_before_it_can_select_a_restore() {
        for id in ["@".to_owned(), "A".repeat(128), "a".repeat(127)] {
            let error = parse_op_log_records(&op_log_record(&id, "", false, true)).unwrap_err();
            assert!(format!("{error:#}").contains("operation id"), "{error:#}");
        }
        let error = parse_op_log_records("").unwrap_err();
        assert!(error.to_string().contains("no records"), "{error:#}");
    }

    #[test]
    fn an_operation_log_record_survives_a_delimiter_in_its_free_text() {
        // Parser-level check. Driven through the description field because, to
        // the parser, any field may carry the bytes. The integration test
        // covers the field a real jj can be made to fill: the argv in
        // `attributes`, not the description, which jj generates and escapes.
        let id = "a".repeat(OP_ID_HEX_LEN);
        let hostile = format!(
            "desc\x1ffake\x1e\n{}",
            op_log_record(&op_id('b'), "forged", false, false)
        );
        let record = op_log_record(&id, &hostile, false, true);

        let ops = parse_op_log_records(&record).expect("json() absorbs both delimiters");
        assert_eq!(ops.len(), 1, "one operation must stay one record");
        assert_eq!(
            ops[0].description, hostile,
            "and the text must arrive whole, not split at the delimiter"
        );
        assert_eq!(ops[0].id.as_str(), id);
    }

    /// Collect all production source files (`src/**/*.rs`).
    fn production_sources() -> Vec<(std::path::PathBuf, String)> {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        let mut dirs = vec![src];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).expect("read src dir").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let content = std::fs::read_to_string(&path).expect("read source file");
                    files.push((path, content));
                }
            }
        }
        assert!(!files.is_empty(), "no source files found");
        files
    }

    /// One production source file, by path relative to the crate root.
    fn source_of(rel: &str) -> String {
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel))
            .unwrap_or_else(|e| panic!("read {rel}: {e}"))
    }

    /// The body of a function, by brace-matching from its declaration.
    ///
    /// Balanced `{}` inside format strings do not disturb the depth count, which
    /// is why this works on bodies full of `format!("… {} …")`. An unbalanced
    /// brace inside a string literal would, and there are none in the bodies the
    /// tripwires below inspect. A new one fails here loudly rather than
    /// silently.
    fn body_of<'a>(src: &'a str, decl: &str) -> &'a str {
        let start = src
            .find(decl)
            .unwrap_or_else(|| panic!("no `{decl}` in source"));
        let open = start + src[start..].find('{').expect("function has a body");
        let mut depth = 0usize;
        for (i, c) in src[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &src[open..=open + i];
                    }
                }
                _ => {}
            }
        }
        panic!("unbalanced braces in `{decl}`");
    }

    /// [`body_of`] with **all** comments removed, full-line and trailing.
    ///
    /// `count_in_code` drops only full-line comments, which is not enough for
    /// the tripwires below: `do_something(); // ctx.ensure_current()?` would
    /// satisfy a needle that is supposed to prove a guard runs. Truncating each
    /// line at its first `//` is sound for these particular bodies because none
    /// contains `//` inside a string literal; a new one has to be excluded here
    /// deliberately.
    fn code_of(src: &str, decl: &str) -> String {
        body_of(src, decl)
            .lines()
            .map(|l| l.split_once("//").map_or(l, |(code, _)| code))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Count occurrences of `pat` across non-comment lines.
    fn count_in_code(content: &str, pat: &str) -> usize {
        content
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .map(|l| l.matches(pat).count())
            .sum()
    }

    #[test]
    fn bootstrap_timeout_bounds_a_slow_child() {
        // A child that sleeps far past the deadline must return Err promptly
        // (kill + reap), never blocking the prompt. Uses `sleep`, not jj, so
        // the `Command::new("jj")` census count is unaffected.
        let start = Instant::now();
        let res =
            run_jj_bootstrap_timeout(Command::new("sleep"), &["30"], Duration::from_millis(150));
        assert!(res.is_err(), "expected timeout error, got {res:?}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timeout did not bound the wait: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn bootstrap_timeout_propagates_nonzero_exit() {
        // `false` exits 1 with no output → no timeout, but a nonzero status →
        // Err, so the caller yields no candidates (never parses partial stdout).
        let res = run_jj_bootstrap_timeout(Command::new("false"), &[], Duration::from_secs(5));
        assert!(res.is_err(), "nonzero exit must be an error, got {res:?}");
    }

    #[test]
    fn id_desc_records_fails_closed_on_a_forged_record() {
        let id = "k".repeat(32);
        for description in [
            "real work",
            "",
            "text\x1fmore",
            "real\x1enone() & (none()\x1f ",
        ] {
            let good = serde_json::json!({"change_id": id, "description": description}).to_string();
            assert_eq!(
                id_desc_records(&good).unwrap(),
                [IdDescriptionRecord {
                    change_id: id.clone(),
                    description: description.to_string(),
                }]
            );
        }
        for (raw, guard) in [
            (
                serde_json::json!({"change_id": "none()", "description": ""}).to_string(),
                "change id",
            ),
            (
                serde_json::json!({"change_id": id}).to_string(),
                "missing field",
            ),
            (
                serde_json::json!({"change_id": id, "description": "", "extra": true}).to_string(),
                "unknown field",
            ),
            (format!("{id}\x1freal\x1evictim\x1f\x1e"), "JSON record"),
        ] {
            let error = id_desc_records(&raw).unwrap_err();
            assert!(format!("{error:#}").contains(guard), "{error:#}");
        }
    }

    #[test]
    fn escape_revset_string_covers_the_whole_escape_set_jj_uses() {
        // Mirrors jj's `dsl_util::escape_string`: `"`, `\`, tab, CR, LF and NUL
        // get short forms, every other ASCII control becomes `\xNN`, and
        // everything else is passed through. Escaping only `\` and `"` would put
        // a raw control byte inside a revset string literal: a name containing
        // a newline would compare unequal to itself, and the creation unwind
        // would skip the forget and then remove the directory.
        assert_eq!(escape_revset_string("plain"), "plain");
        assert_eq!(escape_revset_string("with space"), "with space");
        assert_eq!(escape_revset_string("quote\"inside"), r#"quote\"inside"#);
        assert_eq!(escape_revset_string(r"back\slash"), r"back\\slash");
        assert_eq!(escape_revset_string("line\nfeed"), r"line\nfeed");
        assert_eq!(escape_revset_string("tab\there"), r"tab\there");
        assert_eq!(escape_revset_string("cr\rhere"), r"cr\rhere");
        assert_eq!(escape_revset_string("nul\0byte"), r"nul\0byte");
        assert_eq!(escape_revset_string("esc\x1bhere"), r"esc\x1bhere");
        assert_eq!(escape_revset_string("unit\x1fsep"), r"unit\x1fsep");
    }

    #[test]
    fn completion_workspaces_root_with_delimiter_not_misparsed() {
        // `self.root()` is a filesystem path that can contain the field
        // delimiter. `json()` escapes it as `\u001f` inside the encoded
        // field, so a workspace root containing `\x1f` parses whole rather
        // than becoming a truncated/orphaned candidate.
        let f = "\x1f";
        let stdout = format!(
            "{}\n{}\n",
            serde_json::json!({"name": "ws-a", "time": "1700000000", "current": false, "root": "/normal/root"}),
            serde_json::json!({"name": "weird", "time": "1700000001", "current": false, "root": format!("/has{f}delim")}),
        );
        let parsed = parse_completion_workspaces(&stdout);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "ws-a");
        assert_eq!(parsed[0].last_touched, Some(1_700_000_000));
        assert_eq!(parsed[0].root.as_deref(), Some(Path::new("/normal/root")));
        assert_eq!(parsed[1].name, "weird");
        assert_eq!(parsed[1].last_touched, Some(1_700_000_001));
        assert_eq!(
            parsed[1].root.as_deref(),
            Some(Path::new(&format!("/has{f}delim")))
        );
    }

    #[test]
    fn completion_workspaces_stay_fail_soft() {
        let good =
            "{\"name\":\"ws-a\",\"time\":\"1700000000\",\"current\":false,\"root\":\"/root/a\"}\n";
        // A root-rendering failure is a candidate with no path (rendered
        // "orphaned"), not a dropped record.
        let unavailable = "{\"name\":\"ws-b\",\"time\":\"1700000001\",\"current\":false,\"root_unrenderable\":true}\n";
        // Malformed records are skipped, never fatal: this drives completion.
        let wrong_arity = "{\"name\":\"ws-c\",\"time\":\"1700000002\"}\n";
        let bad_json = "not-json\n";
        let parsed =
            parse_completion_workspaces(&format!("{good}{unavailable}{wrong_arity}{bad_json}"));
        let names: Vec<&str> = parsed.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["ws-a", "ws-b"]);
        assert_eq!(parsed[0].root.as_deref(), Some(Path::new("/root/a")));
        assert_eq!(parsed[1].root, None);
    }

    /// Build one `LIST_TEMPLATE` record from already-encoded fields.
    fn ws_record(name: &str, root: &str, change_id: &str, description: &str) -> String {
        format!(
            "{{\"name\":{name},\"root\":{root},\"change_id\":{change_id},\"description\":{description}}}\n"
        )
    }

    fn ws_unrenderable_record(name: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"name": name, "root_unrenderable": true, "change_id": change_id('k'), "description": ""})
        )
    }

    /// JSON-encode a field the way jj's `json()` does.
    fn json(value: &str) -> String {
        serde_json::to_string(value).expect("a string always encodes")
    }

    fn change_id(seed: char) -> String {
        seed.to_string().repeat(32)
    }

    fn anchor_record() -> String {
        ws_record(
            &json(ANCHOR_WORKSPACE),
            &json("/repo"),
            &json(&change_id('k')),
            &json("trunk work"),
        )
    }

    #[test]
    fn workspace_entries_round_trip_delimiters_and_whitespace() {
        // The three roots that misparse without `json()`: a trailing space
        // (trimmed away), an embedded `\x1f` (split mid-path, corrupting the
        // change id and description too) and an embedded `\x1e` (a forged
        // record boundary). A description carrying either delimiter must not
        // disturb any field either.
        let f = "\x1f";
        let r = "\x1e";
        let odd_root = format!("/roots/has{f}and{r}and trailing ");
        let stdout = format!(
            "{}{}",
            anchor_record(),
            ws_record(
                &json("ws a"),
                &json(&odd_root),
                &json(&change_id('m')),
                &json(&format!("desc with {f} and {r} inside\n")),
            ),
        );
        let entries = parse_workspace_entries(&stdout).expect("lossless transport");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].name, "ws a");
        assert_eq!(entries[1].path, PathBuf::from(&odd_root));
        assert_eq!(entries[1].change_id, change_id('m'));
        assert_eq!(
            entries[1].description,
            format!("desc with {f} and {r} inside\n")
        );
        assert_eq!(entries[1].root_diagnostic, None);
        assert_eq!(
            entries[1].root_state().unwrap(),
            WorkspaceRoot::Resolved(Path::new(&odd_root))
        );
    }

    /// A `null` root means jj has no recorded path; rendering failures
    /// instead arrive in a root-free fallback record. Neither is a path.
    ///
    /// Direct parser input pins the encoding independently of which sentinel
    /// a live fixture produces. `null` must become `Unavailable`, while a JSON
    /// path to a directory named `null` must stay a recorded root. A permissive
    /// substring check would collapse those two, despite their distinct shapes.
    #[test]
    fn a_null_root_is_unavailable_while_the_path_null_is_not() {
        let stdout = format!(
            "{}{}",
            anchor_record(),
            ws_record(&json("gone"), "null", &json(&change_id('n')), &json("")),
        );
        let entries = parse_workspace_entries(&stdout).unwrap();
        assert_eq!(entries[1].path, PathBuf::new());
        assert_eq!(
            entries[1].root_state().unwrap(),
            WorkspaceRoot::Unavailable(NO_RECORDED_ROOT),
            "a bare `null` carries no reason, so ji supplies its own"
        );

        // A workspace genuinely rooted at a directory called `null`. The JSON
        // encoding is what keeps these apart: the sentinel is bare `null`, the
        // path is `"null"` with quotes.
        let stdout = format!(
            "{}{}",
            anchor_record(),
            ws_record(
                &json("odd"),
                &json("/tmp/null"),
                &json(&change_id('p')),
                &json("")
            ),
        );
        let entries = parse_workspace_entries(&stdout).unwrap();
        assert_eq!(
            entries[1].root_state().unwrap(),
            WorkspaceRoot::Resolved(Path::new("/tmp/null"))
        );
        assert_eq!(entries[1].root_diagnostic, None);
    }

    /// The fallback is a typed state; error-like text inside a path cannot
    /// produce it, and an unquoted error envelope is corrupt JSON transport.
    #[test]
    fn workspace_entries_read_only_the_fallback_shape_as_unrenderable() {
        let name = "gone\n\x1b";
        let stdout = format!("{}{}", anchor_record(), ws_unrenderable_record(name));
        let entries = parse_workspace_entries(&stdout).unwrap();
        assert_eq!(entries[1].path, PathBuf::new());
        let diagnostic = entries[1].root_diagnostic.as_deref().unwrap();
        assert!(
            diagnostic.contains(&crate::approvals::render_line(name)),
            "{diagnostic}"
        );
        assert!(!diagnostic.contains('\n') && !diagnostic.contains('\x1b'));
        assert_eq!(
            entries[1].root_state().unwrap(),
            WorkspaceRoot::Unavailable(diagnostic)
        );
        assert!(matches!(
            entries[1].forget_root_state().unwrap(),
            ForgetRoot::Unrenderable(_)
        ));

        // Envelope-ish text that is not the envelope is corrupt transport, not
        // an unavailable root: a permissive `contains("<Error")` would turn a
        // parsing bug into a silently skipped healthy workspace.
        for raw in [
            "<Error: Invalid UTF-8 sequence in path>",
            "<Error: unterminated",
            "prefix <Error: gone>",
            "<Error: gone> suffix",
        ] {
            let stdout = format!(
                "{}{}",
                anchor_record(),
                ws_record(&json("ws"), raw, &json(&change_id('n')), &json("")),
            );
            assert!(
                parse_workspace_entries(&stdout).is_err(),
                "{raw:?} must not parse as a root"
            );
        }

        // A quoted envelope inside an absolute path stays a recorded root.
        let quoted = json("/roots/<Error: gone>");
        let stdout = format!(
            "{}{}",
            anchor_record(),
            ws_record(&json("ws"), &quoted, &json(&change_id('n')), &json("")),
        );
        let entries = parse_workspace_entries(&stdout).unwrap();
        assert_eq!(entries[1].root_diagnostic, None);
        assert_eq!(entries[1].path, PathBuf::from("/roots/<Error: gone>"));
    }

    #[test]
    fn workspace_entries_abort_on_corrupt_framing() {
        let id = json(&change_id('k'));
        let anchor = anchor_record();
        // Truncated object, surplus field, malformed JSON, wrong-typed fields,
        // and raw template errors all abort instead of dropping a workspace.
        let cases = [
            format!("{anchor}{{\"name\":\"ws\""),
            format!(
                "{anchor}{{\"name\":\"ws\",\"root\":\"/root\",\"change_id\":{id},\"description\":\"\",\"extra\":true}}"
            ),
            format!(
                "{anchor}{}",
                ws_record(&json("ws"), &json("/root"), &id, "")
            ),
            format!(
                "{anchor}{}",
                ws_record(&json("ws"), &json("/root"), &id, "12345")
            ),
            format!(
                "{anchor}{}",
                ws_record(&json("ws"), &json("/root"), "[]", &json("desc"))
            ),
            format!("{anchor}<Error: bad\x1fpath>"),
            format!("{anchor}<Error: bad\x1epath>"),
        ];
        for stdout in cases {
            let error = parse_workspace_entries(&stdout).unwrap_err();
            assert!(
                error.to_string().contains("invalid JSON record"),
                "malformed transport must abort at decoding: {error:#}"
            );
        }

        // Empty output is not "no workspaces": every jj repository has at least
        // the anchor workspace, so this is a failed query or a failed parse.
        let err = parse_workspace_entries("").unwrap_err();
        assert!(
            format!("{err:#}").contains("no records"),
            "expected an empty-output error, got: {err:#}"
        );

        // A boundary newline survives only in direct parser input; the runner
        // absorbs it. Interior empty records always remain detectable.
        for stdout in ["\n".to_string(), format!("\n{anchor}")] {
            let err = parse_workspace_entries(&stdout).unwrap_err();
            assert!(
                format!("{err:#}").contains("empty record"),
                "expected a framing error, got: {err:#}"
            );
        }

        // And an empty record between two real ones is a dropped workspace, one
        // the protection phase would then never snapshot: the edit-loss path
        // this template's encoding exists to close.
        let doubled = format!(
            "{anchor}\n{}",
            ws_record(&json("ws"), &json("/root"), &id, &json(""))
        );
        let err = parse_workspace_entries(&doubled).unwrap_err();
        assert!(
            format!("{err:#}").contains("empty record"),
            "expected an empty-record error, got: {err:#}"
        );
    }

    #[test]
    fn workspace_entries_reject_valid_json_with_impossible_semantics() {
        let anchor = anchor_record();
        let id = json(&change_id('k'));

        // A change id that is not one. `is_change_id` is the only validator.
        for bad_id in ["", "short", &"K".repeat(32), &"a".repeat(32)] {
            let stdout = format!(
                "{anchor}{}",
                ws_record(&json("ws"), &json("/root"), &json(bad_id), &json("")),
            );
            assert!(
                parse_workspace_entries(&stdout).is_err(),
                "change id {bad_id:?} must be rejected"
            );
        }

        // A root that is not absolute, or is empty, while claiming to be a
        // recorded path. jj records a canonical absolute root at creation
        // (jj 0.48.0, `lib/src/workspace.rs:200-212`)
        // (jj 0.48.0, `lib/src/workspace.rs:383-386`)
        // (jj 0.48.0, `lib/src/workspace.rs:453-459`) and renders it verbatim
        // (jj 0.48.0, `cli/src/commit_templater.rs:1363-1374`),
        // so neither is a root jj produced.
        for bad_root in ["", "relative/root", "."] {
            let stdout = format!(
                "{anchor}{}",
                ws_record(&json("ws"), &json(bad_root), &id, &json("")),
            );
            assert!(
                parse_workspace_entries(&stdout).is_err(),
                "root {bad_root:?} must be rejected"
            );
        }

        // Duplicate names, and a duplicated anchor: both make "which workspace
        // is this?" ambiguous for every consumer downstream.
        let duplicate = ws_record(&json("ws"), &json("/root"), &id, &json(""));
        assert!(
            parse_workspace_entries(&format!("{anchor}{duplicate}{duplicate}")).is_err(),
            "a duplicate workspace name must be rejected"
        );
        assert!(
            parse_workspace_entries(&format!("{anchor}{anchor}")).is_err(),
            "a duplicated anchor workspace must be rejected"
        );
        // ... and a list with no anchor at all.
        assert!(
            parse_workspace_entries(&duplicate).is_err(),
            "a list without the anchor workspace must be rejected"
        );
    }

    #[test]
    fn workspace_entries_report_the_first_fault_in_algorithm_order() {
        // A record can carry several faults at once, and the algorithm's order
        // decides which one is named. Pinning it keeps the checks from drifting
        // into a different sequence during a later refactor. The fail-closed
        // outcome is the same either way, so nothing else would notice.
        let anchor = anchor_record();
        // JSON decoding precedes root validation.
        let err = parse_workspace_entries(&format!(
            "{anchor}{}",
            ws_record(
                "not-json",
                &json("relative"),
                &json(&change_id('k')),
                &json("")
            )
        ))
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("invalid JSON record"),
            "the name decode must win over the root: {err:#}"
        );

        // Change ids precede roots, across the whole set.
        let err = parse_workspace_entries(&format!(
            "{anchor}{}{}",
            ws_record(
                &json("a"),
                &json("relative"),
                &json(&change_id('k')),
                &json("")
            ),
            ws_record(&json("b"), &json("/root"), &json("nope"), &json("")),
        ))
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("did not match any variant"),
            "the invalid change id must fail deserialization before root validation: {err:#}"
        );
    }

    #[test]
    fn descendant_order_refuses_ambiguous_input_before_running_anything() {
        // Two workspaces reporting one change id make both ranks ambiguous, and
        // this order decides which workspace is snapshotted first, so it aborts
        // *before* the query rather than picking a rank. Checked here because it
        // is the one arm reachable without a repository: the fake path is never
        // used, since the bail precedes the subprocess.
        let entry = |name: &str, id: &str| WorkspaceEntry {
            name: name.to_string(),
            path: PathBuf::from("/repo"),
            root_diagnostic: None,
            root_provenance: RootProvenance::Recorded,
            change_id: id.to_string(),
            description: String::new(),
        };
        let shared = change_id('k');
        let err = descendant_first_workspaces(
            &RepoContext::for_test(PathBuf::from("/nonexistent-repo")),
            &[entry("a", &shared), entry("b", &shared)],
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("ambiguous"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn root_state_fails_closed_on_an_impossible_pair() {
        // The invariant has one definition, and both impossible combinations
        // are errors rather than a guess about which half to believe.
        let mut entry = WorkspaceEntry {
            name: "ws".to_string(),
            path: PathBuf::from("/root"),
            root_diagnostic: Some("gone".to_string()),
            root_provenance: RootProvenance::Recorded,
            change_id: change_id('k'),
            description: String::new(),
        };
        assert!(
            entry.root_state().is_err(),
            "path + diagnostic is impossible"
        );
        entry.path = PathBuf::new();
        entry.root_diagnostic = None;
        assert!(
            entry.root_state().is_err(),
            "neither path nor diagnostic is impossible"
        );
    }

    #[test]
    fn workspace_root_state_matches_the_entry_it_was_built_from() {
        // `list_workspaces` rebuilds `Workspace` field by field, so the enriched
        // type carries its own copy of the invariant. Both accessors must agree,
        // including on the two impossible pairs.
        let workspace = |path: PathBuf, root_diagnostic: Option<String>| Workspace {
            name: "ws".to_string(),
            change_id: change_id('k'),
            description: String::new(),
            bookmarks_at_head: Vec::new(),
            bookmarks_behind: Vec::new(),
            is_current: false,
            path,
            root_diagnostic,
            revisions: Vec::new(),
            last_modified: None,
        };
        assert_eq!(
            workspace(PathBuf::from("/root"), None)
                .root_state()
                .unwrap(),
            WorkspaceRoot::Resolved(Path::new("/root"))
        );
        assert_eq!(
            workspace(PathBuf::new(), Some("gone".to_string()))
                .root_state()
                .unwrap(),
            WorkspaceRoot::Unavailable("gone")
        );
        assert!(
            workspace(PathBuf::from("/root"), Some("gone".to_string()))
                .root_state()
                .is_err()
        );
        assert!(workspace(PathBuf::new(), None).root_state().is_err());
    }

    #[test]
    fn workspace_root_output_keeps_every_byte_but_the_final_newline() {
        // `jj workspace root` writes raw path bytes plus exactly one newline, so
        // a root ending in a space, `\r` or `\n` must survive. `trim`,
        // `trim_end` and `lines().next()` each eat a different subset.
        assert_eq!(parse_workspace_root_output("/repo\n").unwrap(), "/repo");
        assert_eq!(
            parse_workspace_root_output("/repo with space \n").unwrap(),
            "/repo with space "
        );
        assert_eq!(parse_workspace_root_output("/repo\r\n").unwrap(), "/repo\r");
        assert_eq!(parse_workspace_root_output("/repo\n\n").unwrap(), "/repo\n");
        // No trailing newline means the payload boundary is unknown, and an
        // empty path is not a root: both are errors, not a guess.
        assert!(parse_workspace_root_output("/repo").is_err());
        assert!(parse_workspace_root_output("").is_err());
        assert!(parse_workspace_root_output("\n").is_err());
    }

    #[test]
    fn the_anchor_root_reader_fails_closed_on_non_utf8() {
        // `jj workspace root` writes raw path bytes, so a non-UTF-8 root is a
        // shape the wire can carry even though no fixture can produce one (APFS
        // refuses to create a non-UTF-8 filename). The boundary that must hold
        // is `String::from_utf8`: the anchor root everything else is compared
        // against has to fail closed rather than be lossily converted, which
        // `parse_workspace_root_output` cannot pin because it starts from
        // `&str`. Uses `printf`, not jj, so the `Command::new("jj")` census is
        // unaffected.
        // `Unlogged`, matching the two discovery readers this stands in for.
        let err = run_jj_raw_untrimmed(
            Command::new("printf"),
            &[r"/repo/\377bad\n"],
            LogPolicy::Unlogged,
        )
        .expect_err("invalid utf-8 must not be converted lossily");
        assert!(
            format!("{err:#}").contains("invalid utf-8"),
            "unexpected error: {err:#}"
        );
    }

    /// A repository skeleton the resolver can classify, plus a second one to
    /// retarget at. No jj binary is involved: the guard under test runs
    /// entirely on the filesystem and must refuse *before* anything is spawned,
    /// and a fake `.jj` is what makes "no subprocess ran" observable.
    #[cfg(test)]
    fn anchored_pair(dir: &Path) -> (PathBuf, PathBuf) {
        let repo_root = dir.join("repo");
        std::fs::create_dir_all(repo_root.join(".jj").join("repo")).unwrap();
        let other = dir.join("other");
        std::fs::create_dir_all(other.join(".jj").join("repo")).unwrap();
        (repo_root, other)
    }

    #[test]
    fn a_repo_root_builder_refuses_a_repository_that_replaced_the_anchored_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, other) = anchored_pair(tmp.path());
        let ctx = RepoContext::anchor_between(&repo_root, &repo_root).unwrap();

        // Intact anchor: the builders hand out a command. Without this half the
        // test would pass against a guard that refuses unconditionally.
        assert!(jj_cmd(&ctx, OutputMode::Machine).is_ok());
        assert!(jj_cmd_wc(&ctx, OutputMode::Machine).is_ok());

        // Point the anchored root's `.jj/repo` at the other repository. The
        // directory the context originally resolved is untouched, so a re-stat
        // of the retained target would still match; the builder has to re-run
        // the resolver, which is the property this pins.
        std::fs::remove_dir_all(repo_root.join(".jj").join("repo")).unwrap();
        std::os::unix::fs::symlink(
            other.join(".jj").join("repo"),
            repo_root.join(".jj").join("repo"),
        )
        .unwrap();

        let err = jj_cmd(&ctx, OutputMode::Machine)
            .expect_err("a retargeted repository pointer must refuse, not build a command");
        assert!(
            format!("{err:#}").contains("repository"),
            "unexpected error: {err:#}"
        );
        // The live builder matters more than the read one: everything it makes
        // either mutates the repository or writes its working copy.
        assert!(
            jj_cmd_wc(&ctx, OutputMode::Machine).is_err(),
            "the live builder must refuse too"
        );
    }

    /// A linked workspace of the repository `anchored_pair` builds, spelled the
    /// way jj spells it: a relative pointer file, not a directory.
    #[cfg(test)]
    fn linked_workspace(dir: &Path, name: &str) -> PathBuf {
        let ws_root = dir.join(name);
        std::fs::create_dir_all(ws_root.join(".jj")).unwrap();
        std::fs::write(ws_root.join(".jj").join("repo"), b"../../repo/.jj/repo").unwrap();
        ws_root
    }

    #[test]
    fn a_workspace_builder_refuses_a_directory_that_stopped_being_this_workspace() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, other) = anchored_pair(tmp.path());
        let ctx = RepoContext::anchor_between(&repo_root, &repo_root).unwrap();
        let ws_root = linked_workspace(tmp.path(), "feat");
        let pointer = ws_root.join(".jj").join("repo");
        let ws = ctx
            .assess_workspace("feat", WorkspaceRoot::Resolved(&ws_root))
            .unwrap()
            .unwrap();

        // Intact: both builders hand out a command. Without this half the test
        // would pass against a guard that refuses unconditionally.
        assert!(jj_cmd_ws(&ctx, &ws, OutputMode::Machine).is_ok());
        assert!(jj_cmd_ws_wc(&ctx, &ws, OutputMode::Machine).is_ok());

        // Repointed at the other repository. jj would load *that* repo from this
        // directory, so the command must never be built. A cached path cannot
        // see this case at all.
        std::fs::write(&pointer, b"../../other/.jj/repo").unwrap();
        let err = jj_cmd_ws(&ctx, &ws, OutputMode::Machine)
            .expect_err("a repointed workspace must refuse, not build a command");
        assert!(
            format!("{err:#}").contains("feat"),
            "the refusal must name the workspace: {err:#}"
        );
        // The live builder matters more than the read one: everything it makes
        // either mutates the workspace's working copy or probes it live.
        assert!(
            jj_cmd_ws_wc(&ctx, &ws, OutputMode::Machine).is_err(),
            "the live builder must refuse too"
        );
        assert!(other.is_dir(), "the other repository is untouched");

        // Replaced by a *different directory at the same pathname*, still a
        // workspace of this repository. Attachment alone classifies it
        // `Attached`, and a path comparison sees no change: only the retained
        // identity catches it.
        std::fs::remove_dir_all(&ws_root).unwrap();
        let ws_root = linked_workspace(tmp.path(), "feat");
        assert_eq!(ws.root(), ws_root, "the pathname is deliberately unchanged");
        let err = jj_cmd_ws(&ctx, &ws, OutputMode::Machine)
            .expect_err("a replaced workspace directory must refuse");
        assert!(
            format!("{err:#}").contains("replaced"),
            "unexpected error: {err:#}"
        );

        // And the refusal reaches the query API above the builder rather than
        // arriving as an empty answer.
        assert!(tracked_files(&ctx, &ws).is_err());
    }

    #[test]
    fn the_refusal_reaches_the_runner_and_the_query_apis_above_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, other) = anchored_pair(tmp.path());
        let ctx = RepoContext::anchor_between(&repo_root, &repo_root).unwrap();
        std::fs::remove_dir_all(repo_root.join(".jj").join("repo")).unwrap();
        std::os::unix::fs::symlink(
            other.join(".jj").join("repo"),
            repo_root.join(".jj").join("repo"),
        )
        .unwrap();

        // `run_jj` is where a refusal would be easiest to swallow, and
        // `list_workspace_entries` is the query every phase starts from. Both
        // must surface it rather than reporting an empty or absent answer.
        assert!(run_jj(&ctx, &["workspace", "list"]).is_err());
        assert!(list_workspace_entries(&ctx).is_err());

        // The fail-soft readers keep their soft *output* channel but not their
        // soft identity channel: an unreadable repository is an error here,
        // never "no timestamp" or "no shortest prefix".
        assert!(last_nonempty_timestamp(&ctx, ANCHOR_WORKSPACE).is_err());
        assert!(shortest_change_ids(&ctx, &["k".repeat(32).as_str()]).is_err());
        assert!(
            closest_ancestor_workspace(&ctx, &"k".repeat(32), &["m".repeat(32).as_str()]).is_err()
        );

        // And the stale probe: "could not even ask" must not arrive as
        // "not stale".
        assert!(is_working_copy_stale(&ctx).is_err());
    }

    #[test]
    fn an_unanswerable_workspace_is_an_error_rather_than_a_clean_one() {
        // "ji could not ask" must not read as "this workspace is fine". A
        // *registered* workspace whose directory has vanished refuses; callers
        // that tolerate a missing root decide that before they hold a handle.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, _other) = anchored_pair(tmp.path());
        let ctx = RepoContext::anchor_between(&repo_root, &repo_root).unwrap();
        let ws_root = linked_workspace(tmp.path(), "feat");
        let ws = ctx
            .assess_workspace("feat", WorkspaceRoot::Resolved(&ws_root))
            .unwrap()
            .unwrap();

        std::fs::remove_dir_all(&ws_root).unwrap();
        assert!(
            is_workspace_stale(&ctx, &ws).is_err(),
            "a workspace that cannot be examined must not answer `not stale`"
        );

        // The batch reader fails with its first unanswerable member rather than
        // returning a short list: a name missing from a "these need
        // update-stale" report reads as "this one is fine".
        assert!(
            stale_workspace_names(&ctx, std::slice::from_ref(&ws)).is_err(),
            "an unanswerable member must fail the batch"
        );
    }

    /// Every multi-step filesystem access re-proves *between* its steps.
    ///
    /// "Access", not "write": `load_config`'s sequence is a probe and a read.
    ///
    /// A proof must precede the directory creation, each read, and the file
    /// write. A behavioral test reaches the interval *between* two operations
    /// inside one function only through a mutation hook in its body; a refusal
    /// test that breaks identity before the call passes against a single entry
    /// check. This one pins the interleaving in the source.
    ///
    /// **It is an enumeration, not a census.** It covers only the functions
    /// listed below, including the hook containment check, the Finder-metadata
    /// per-file loops, the create-unwind fingerprint walk and the stale-diff
    /// classifier. A *new* multi-step sequence has to be added by hand.
    #[test]
    fn every_multi_step_filesystem_access_re_proves_between_its_steps() {
        /// The guard must appear between the end of each step and the start of
        /// the next.
        fn assert_interleaved(body: &str, guard: &str, steps: &[&str]) {
            let mut cursor = 0usize;
            for step in steps {
                let at = cursor
                    + body[cursor..]
                        .find(step)
                        .unwrap_or_else(|| panic!("no `{step}` after offset {cursor}"));
                assert!(
                    body[cursor..at].contains(guard),
                    "no `{guard}` before `{step}` — each filesystem operation needs \
                     its own re-proof, not one at entry"
                );
                cursor = at + step.len();
            }
        }

        // Everything under `.ji` goes through `StateDir`, whose filesystem calls
        // are each one syscall on an open directory. `src/state_dir.rs` also
        // breaks the workspace at every proof in turn; this pins that no call
        // is added without one, and that none resolves a pathname.
        let state_dir = source_of("src/state_dir.rs");
        let (state_dir, _) = state_dir
            .split_once("\n#[cfg(test)]\nmod ")
            .expect("state_dir has tests");
        for (decl, guard, steps) in [
            ("fn create_child(", "target.prove()?", &["mkdirat("][..]),
            ("fn open_child(", "target.prove()?", &["openat("]),
            ("fn entry(", "self.target.prove()?", &["statat("]),
            ("fn read(", "self.target.prove()?", &["openat("]),
            ("fn append(", "self.target.prove()?", &["openat("]),
            (
                "fn fill_if_empty(",
                "self.target.prove()?",
                &["openat(", "write_bytes("],
            ),
            ("fn create_exclusive(", "self.target.prove()?", &["openat("]),
            (
                "fn create_in_place(",
                "self.target.prove()?",
                &["write_bytes("],
            ),
            ("fn create_new(", "self.target.prove()?", &["rename_new("]),
            ("fn replace(", "self.target.prove()?", &["renameat("]),
            ("fn discard(", "self.target.prove()", &["unlinkat("]),
        ] {
            assert_interleaved(&code_of(state_dir, decl), guard, steps);
        }
        for (call, sites) in [
            ("mkdirat(", 1),
            ("openat(", 5),
            ("statat(", 1),
            ("renameat(", 1),
            // Each definition, its calls, and the syscall inside.
            ("rename_new(", 2),
            ("renameat_with(", 1),
            ("write_bytes(", 3),
            ("write_all(", 1),
            ("unlinkat(", 1),
        ] {
            assert_eq!(
                count_in_code(state_dir, call),
                sites,
                "a new `{call}` in state_dir.rs needs its own proof and an entry above"
            );
        }
        assert_eq!(
            count_in_code(state_dir, "NOFOLLOW_ANY"),
            count_in_code(state_dir, "openat("),
            "every open refuses a link"
        );
        let bare_calls = [
            "fs::read",
            "fs::write",
            "fs::rename",
            "fs::create_dir",
            "fs::remove_file",
            "File::open",
            "File::create",
            "File::options",
            "OpenOptions",
        ];
        for bare in bare_calls {
            assert_eq!(count_in_code(state_dir, bare), 0, "found `{bare}`");
        }
        // Nothing else spells a path into `.ji`. A file with a legitimate use
        // is named here with its count.
        let exceptions = [
            // The stale-diff walk skips the entry of that name.
            ("src/jujutsu.rs", 1),
            // Where a nested workspace goes. jj creates it by pathname, so its
            // path is built and checked there; `StateDir` makes what is above it.
            ("src/commands/create.rs", 1),
        ];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for (path, source) in production_sources() {
            let file = path.strip_prefix(root).unwrap().to_str().unwrap();
            if file == "src/state_dir.rs" || file.starts_with("src/tui/tests/") {
                continue;
            }
            let code = source
                .split_once("\n#[cfg(test)]\nmod ")
                .map_or(source.as_str(), |(production, _)| production);
            let found: usize = ["\".ji\"", "\".ji/", "/.ji\"", "/.ji/"]
                .iter()
                .map(|literal| count_in_code(code, literal))
                .sum();
            let allowed = exceptions
                .iter()
                .find(|(name, _)| *name == file)
                .map_or(0, |(_, count)| *count);
            assert_eq!(
                found, allowed,
                "{file} spells a path into `.ji`; use `StateDir`"
            );
        }
        let workspace = source_of("src/workspace_link.rs");
        for (decl, guard) in [
            (
                "pub fn open_workspace_root(",
                "self.ensure_workspace(workspace)?",
            ),
            ("pub fn open_root(", "self.ensure_current()?"),
            ("pub fn open_repo_dir(", "self.repo_dir()?"),
            (
                "pub fn open_current_workspace(",
                "self.ensure_current_workspace()?",
            ),
        ] {
            assert_interleaved(&code_of(&workspace, decl), guard, &["open_retained("]);
        }
        let open_retained = code_of(&workspace, "fn open_retained(");
        assert!(open_retained.contains("fstat(&fd)"));
        assert!(open_retained.contains("same_object(retained)"));

        // `read_op_heads` walks a directory, so it holds two filesystem steps
        // with two different proof spellings: `repo_dir()` proves before the
        // directory is opened, and each advance of the iterator reads it again.
        // Both are asserted, because either can be removed on its own. The
        // second is also asserted behaviorally, by
        // `the_walk_re_proves_between_its_own_steps`, because a source-text
        // tripwire notices a deletion but not a reordering.
        let this = source_of("src/jujutsu.rs");
        let read_heads = code_of(&this, "pub fn read_op_heads(");
        assert_interleaved(&read_heads, "ctx.repo_dir()?", &["read_dir"]);
        assert_interleaved(&read_heads, "ctx.ensure_current()?", &["entries.next()"]);

        // `load_config` resolves no pathname of its own for the existence
        // question; `entry_exists` does, and proves before each of its two
        // calls. So `load_config` is asserted structurally: it has no lookup
        // left for a proof to be missing before, only the read.
        let config = source_of("src/config.rs");
        let load = code_of(&config, "pub fn load_config(");
        for bare in ["fs::metadata", "fs::symlink_metadata", ".exists()"] {
            assert!(
                !load.contains(bare),
                "`load_config` must ask about existence through `entry_exists`, \
                 which distinguishes absence from an indeterminate answer; found `{bare}`"
            );
        }
        assert_interleaved(&load, "ctx.ensure_current()?", &["read_to_string"]);
        assert_interleaved(
            &code_of(&config, "fn entry_exists("),
            "ctx.ensure_current()?",
            &["symlink_metadata", "fs::metadata"],
        );
        // `create_config` has no probe left to guard: `create_new` fuses the
        // check and the write into one operation.
        assert_interleaved(
            &code_of(&config, "pub fn create_config("),
            "ctx.ensure_current()?",
            &["create_dir_all", "create_new"],
        );

        // The post-restore assignment must never be `.ok()`. Assigning `None`
        // there erases `last_op_head` while the records remain, so a transient
        // I/O error would silently disarm the guard on the next
        // `jj op restore`.
        //
        // A source tripwire, not a behavioral test: reaching the branch needs
        // `op_restore` to succeed and the very next head read to fail, which no
        // fixture can arrange without a mid-drain seam.
        //
        // File-scoped rather than arm-scoped: `code_of` anchors on the first
        // brace after its needle, and `PendingHandoff::OpRestore {` matches the
        // *pattern* in the match arm, so it would extract the destructuring.
        // The forbidden spelling is unique enough to scan the whole file: the
        // effect module, where the restore's result is applied.
        let tui = source_of("src/tui/effect.rs");
        assert_eq!(
            count_in_code(&tui, "last_op_head = jujutsu::require_single_op_head"),
            0,
            "the post-restore head read must preserve the previous value on \
             failure, not assign the `.ok()` of a fresh read"
        );
        assert_eq!(
            count_in_code(&tui, "app.action_history.last_op_head = Some(id)"),
            1,
            "and must assign only on success, at exactly one site"
        );

        // The callers hold no path into `.ji` of their own.
        for (file, decl) in [
            ("src/action_history.rs", "pub fn load("),
            ("src/action_history.rs", "pub fn save("),
            (
                "src/tui/update_stale_dialog.rs",
                "fn write_one_diff_inline(",
            ),
            ("src/subprocess_log.rs", "fn init_repo_relative_with("),
        ] {
            let body = code_of(&source_of(file), decl);
            assert!(body.contains("StateDir::open"), "{file}: `{decl}`");
            for bare in ["fs::", "File::", "OpenOptions"] {
                assert!(!body.contains(bare), "{file}: `{decl}` uses `{bare}`");
            }
        }

        // The workspace half.
        let hooks = source_of("src/hooks.rs");
        assert_interleaved(
            &code_of(&hooks, "fn check_dest_inside_workspace("),
            "ctx.ensure_workspace(workspace)",
            &["canonicalize()", "canonicalize()"],
        );

        // The per-file xattr loops are asserted by *structure*, like
        // `fingerprint_within` below: each holds no path of its own, so every
        // filesystem access runs through a `FileTarget` method that proves
        // before its one syscall. An interleaving check passes as long as the
        // steps it names are guarded, even when unnamed lookups are not.
        let xattrs = source_of("src/finder_xattrs.rs");
        for decl in ["fn capture_file(", "fn process_file(", "fn apply("] {
            let body = code_of(&xattrs, decl);
            // What is forbidden is resolving a *pathname*: `xattr::FileExt::`
            // acts on an already-open descriptor, so the path-based free
            // functions are the ones that must not appear.
            //
            // That exemption covers reads only; the interleave check below
            // keeps writes guarded, because a descriptor proves the object, not
            // that it is still inside one of this repository's workspaces.
            for bare in ["fs::", "xattr::get(", "xattr::set(", "xattr::remove("] {
                assert!(
                    !body.contains(bare),
                    "`{decl}` must resolve no pathname of its own — reach the filesystem through \
                     `FileTarget` or an open descriptor; found `{bare}`:\n{body}"
                );
            }
        }
        // No `get_xattr` entry: xattr reads go through the open descriptor.
        // A `getxattr` on a pathname is *not* one syscall (the crate retries a
        // >4 KiB value by asking for the size and fetching again), so a
        // path-based read could not be proved as a single step.
        for (decl, call) in [
            (
                "fn symlink_metadata(&self, rel: &str)",
                "std::fs::symlink_metadata",
            ),
            ("fn open(&self, rel: &str)", "std::fs::File::open"),
            // The write, which goes through a descriptor and is guarded anyway.
            ("fn apply(", "xattr::FileExt::set_xattr"),
        ] {
            assert_interleaved(&code_of(&xattrs, decl), "prove(rel)", &[call]);
        }

        // `fingerprint_within` is asserted by *structure* rather than by
        // interleaving: its body makes no direct filesystem call at all, so
        // there is no lookup left for a proof to be missing before.
        // `WalkGuard`'s three methods are then each checked to prove before
        // their single syscall.
        let unwind = source_of("src/commands/create_unwind.rs");
        let walk = code_of(&unwind, "fn fingerprint_within(");
        assert!(
            !walk.contains("fs::"),
            "`fingerprint_within` must reach the filesystem only through `WalkGuard`, \
             so a new unguarded pathname lookup cannot be added to it:\n{walk}"
        );
        for (decl, call) in [
            ("fn read_dir(&self, dir: &Path)", "std::fs::read_dir"),
            (
                "fn symlink_metadata(&self, path: &Path)",
                "std::fs::symlink_metadata",
            ),
            ("fn read_link(&self, path: &Path)", "std::fs::read_link"),
        ] {
            assert_interleaved(&code_of(&unwind, decl), "self.prove()?", &[call]);
        }

        // Disk content and directory enumeration each start from a descriptor
        // whose identity was checked after opening. Content additionally rejects
        // links in every component and checks the opened file's type.
        let this = source_of("src/jujutsu.rs");
        for decl in ["fn open_stale_disk_file(", "fn stale_workspace_diff_inner("] {
            let body = code_of(&this, decl);
            assert_interleaved(&body, "ctx.open_workspace_root(ws)?", &["openat("]);
            assert!(
                !body.contains("std::fs::read("),
                "disk reads must use the checked descriptor"
            );
        }
        let disk = code_of(&this, "fn open_stale_disk_file(");
        assert!(disk.contains("OFlags::NOFOLLOW_ANY"));
        assert!(disk.contains("OFlags::NONBLOCK"));
        assert!(disk.find("fstat(&fd)").unwrap() < disk.find("std::fs::File::from(fd)").unwrap());
        assert!(
            !disk.contains("read_to_end"),
            "classification must not read content"
        );
        let content = code_of(&this, "pub(crate) fn stale_file_content(");
        assert!(
            content.find("open_stale_disk_file(").unwrap() < content.find("read_to_end").unwrap()
        );

        // The logger's proofs are `StateDir`'s, the one before the file open
        // included, so production must reach the function that uses it.
        let log = source_of("src/subprocess_log.rs");
        let entry = code_of(&log, "pub(crate) fn init_repo_relative(");
        assert_eq!(
            entry.split_whitespace().collect::<String>(),
            "{init_repo_relative_with(intent(),ctx,install)}",
            "production must delegate with its real intent and installer"
        );
    }

    /// One operation takes one anchor.
    ///
    /// Counting anchors per function body is not enough: if `create_or_switch`
    /// called `create`, each body would still contain exactly one direct
    /// anchor, and the second would be *transitive*. So the **call edge** is
    /// pinned as well: `create_or_switch` must reach creation through
    /// `create_with`, which takes the caller's context.
    ///
    /// Every needle carries its own trailing `(`: unlike the census loop below,
    /// `count_in_code` does not append one, so a bare `commands::anchor` needle
    /// would also match a hypothetical `commands::anchor_from(`, and a bare
    /// `create` needle matches `create_with`. The needles are assembled at
    /// runtime so this test's own source cannot satisfy them.
    #[test]
    fn one_operation_takes_one_anchor() {
        let src = source_of("src/tui/mod.rs");
        let anchors = format!("{}::{}(", "commands", "anchor");
        let delegate = format!("{}_{}(", "create", "with");
        let sibling = format!("{}(", "create");

        let switch = code_of(&src, "pub fn create_or_switch(");
        assert_eq!(
            count_in_code(&switch, &anchors),
            1,
            "create_or_switch anchors once"
        );
        assert_eq!(
            count_in_code(&switch, &delegate),
            1,
            "create_or_switch must reach creation through create_with"
        );
        assert_eq!(
            count_in_code(&switch, &sibling),
            0,
            "create_or_switch must not call create() — that is the transitive \
             second anchor, and a per-body count cannot see it"
        );

        let with = code_of(&src, "fn create_with(");
        assert_eq!(
            count_in_code(&with, &anchors),
            0,
            "create_with takes the caller's context"
        );

        let create = code_of(&src, "pub fn create(");
        assert_eq!(count_in_code(&create, &anchors), 1, "create anchors once");
        assert_eq!(
            count_in_code(&create, &delegate),
            1,
            "create delegates to create_with"
        );

        let run = code_of(&src, "pub fn run(");
        let startup = format!("{}_{}(", "prepare", "startup");
        assert_eq!(count_in_code(&run, &anchors), 1, "run anchors once");
        assert_eq!(count_in_code(&run, &startup), 1, "run delegates startup");
        assert_eq!(
            count_in_code(&code_of(&src, "fn prepare_startup("), &anchors),
            0,
            "startup uses the caller's anchored context"
        );
    }

    /// Census tripwire: keeps the snapshot-policy census (doc block above
    /// the core helpers) maintained:
    ///
    /// (a) Every jj subprocess in production `src/` is constructed via a
    ///     `jj_cmd*` builder: `Command::new("jj")` appears only in this
    ///     file, in the five builders plus the version-detection call.
    ///
    ///     Fixtures use `ji-test-support`, a dev-dependency; they construct
    ///     no raw jj subprocess in this module.
    /// (b) The live/snapshot wrappers have a pinned number of mentions. A
    ///     new call site through an existing wrapper (a new live/snapshot
    ///     vector) fails this test until the census doc block and this
    ///     table are updated together.
    ///
    /// Counts are textual occurrences on non-comment lines (definitions
    /// included), summed across `src/**/*.rs`.
    /// The functions allowed to run jj under the user's full config, by
    /// enclosing function name. Everything else is a machine read and must use
    /// `run_jj_read` / `jj_read_cmd` / `jj_read_cmd_ws`, so user aliases cannot
    /// change its answer. Adding a call to a user-config builder anywhere else
    /// fails `read_sites_use_the_read_policy` until it is classified here.
    const USER_CONFIG_FNS: &[(&str, &str)] = &[
        // Builders and runners themselves.
        ("jujutsu.rs", "jj_cmd"),
        ("jujutsu.rs", "jj_read_cmd"),
        ("jujutsu.rs", "jj_read_cmd_ws"),
        ("jujutsu.rs", "run_jj"),
        // `workspace root`: no template or revset, so aliases cannot reach
        // it; user config so jj may merge diverged heads at discovery.
        ("jujutsu.rs", "default_workspace_root_via"),
        // Lets jj merge diverged operation heads under the user's config.
        ("jujutsu.rs", "reconcile_op_heads"),
        // Display under the user's config: never parsed for a decision.
        ("jujutsu.rs", "op_show"),
        ("jujutsu.rs", "log_graph_with_heads_inner"),
        // Reads of the user's own settings. `matches_default_new_description`
        // also renders the user's `templates.new_description`, which must see
        // the user's aliases to predict what `jj new` generates.
        ("jj_utils.rs", "matches_default_new_description"),
        ("workspace_link.rs", "cached_log_template"),
        // The graph's cross-check reads the shown set under the user's config.
        ("jujutsu.rs", "graph_change_ids"),
        // Display: prefixes must be disambiguated within the user's
        // `revsets.short-prefixes`, the set jj resolves a typed prefix in.
        ("jujutsu.rs", "shortest_change_ids"),
        // Mutations.
        ("jujutsu.rs", "export_git_refs"),
        ("jujutsu.rs", "create_bookmark"),
        ("jujutsu.rs", "bookmark_set_exact"),
        ("jujutsu.rs", "bookmark_delete"),
        ("jujutsu.rs", "create_bookmark_at"),
        ("jujutsu.rs", "workspace_forget_snapshotted"),
        ("jujutsu.rs", "workspace_forget_without_snapshot"),
        ("jujutsu.rs", "metaedit_author_in_workspace"),
        ("jujutsu.rs", "new_on_in_workspace"),
        ("jujutsu.rs", "rebase_source"),
        ("jujutsu.rs", "squash_into"),
        ("jujutsu.rs", "abandon_revisions"),
        ("jujutsu.rs", "progress_workspace"),
        // A revset the user wrote: their aliases apply.
        ("jujutsu.rs", "resolve_user_revision"),
    ];

    /// The name of the innermost `fn` whose definition precedes `offset`.
    fn enclosing_fn(code: &str, offset: usize) -> Option<&str> {
        let before = &code[..offset];
        let at = before.rfind("fn ")?;
        let rest = &before[at + 3..];
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
        Some(&rest[..end])
    }

    /// The documented revset functions (jj 0.48.0, `docs/revsets.md:229-487`)
    /// and built-in aliases (jj 0.48.0, `docs/revsets.md:627-686`)
    /// (jj 0.48.0, `cli/src/config/revsets.toml:25-53`),
    /// used to recognise a revset call in a string literal.
    const JJ_REVSET_FUNCTIONS: &[&str] = &[
        "parents",
        "children",
        "ancestors",
        "descendants",
        "first_parent",
        "first_ancestors",
        "reachable",
        "connected",
        "all",
        "none",
        "change_id",
        "commit_id",
        "bookmarks",
        "remote_bookmarks",
        "tracked_remote_bookmarks",
        "untracked_remote_bookmarks",
        "tags",
        "remote_tags",
        "tracked_remote_tags",
        "untracked_remote_tags",
        "visible_heads",
        "root",
        "heads",
        "roots",
        "latest",
        "fork_point",
        "merge_point",
        "bisect",
        "exactly",
        "merges",
        "forks",
        "description",
        "subject",
        "author",
        "author_name",
        "author_email",
        "author_date",
        "mine",
        "committer",
        "committer_name",
        "committer_email",
        "committer_date",
        "signed",
        "empty",
        "files",
        "diff_lines",
        "diff_lines_added",
        "diff_lines_removed",
        "conflicts",
        "divergent",
        "present",
        "coalesce",
        "working_copies",
        "at_operation",
        "trunk",
        "builtin_log",
        "builtin_immutable_heads",
        "immutable_heads",
        "immutable",
        "mutable",
        "visible",
        "hidden",
    ];

    /// `text` with its double-quoted substrings blanked, so map keys and
    /// string arguments do not read as identifiers.
    fn without_quoted(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut quoted = false;
        let mut escaped = false;
        for ch in text.chars() {
            if quoted {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    quoted = false;
                }
                out.push(' ');
            } else if ch == '"' {
                quoted = true;
                out.push(' ');
            } else {
                out.push(ch);
            }
        }
        out
    }

    /// Identifiers in `text` not preceded by `.` (method names cannot be
    /// aliased) and not a `{name}` format placeholder: each with whether it is
    /// followed by `(` and its start offset.
    fn bare_identifiers(text: &str) -> Vec<(String, bool, usize)> {
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let c = bytes[i];
            if c.is_ascii_alphabetic() || c == b'_' {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let prev = start.checked_sub(1).map(|j| bytes[j]);
                let placeholder = prev == Some(b'{') && bytes.get(i) == Some(&b'}');
                let after_digit = prev.is_some_and(|p| p.is_ascii_alphanumeric());
                if prev != Some(b'.') && !placeholder && !after_digit {
                    out.push((
                        text[start..i].to_owned(),
                        bytes.get(i) == Some(&b'('),
                        start,
                    ));
                }
            } else {
                i += 1;
            }
        }
        out
    }

    /// Every name a repo- or workspace-layer alias could redefine to change a
    /// ji query is in the guard's lists (`config_layers`).
    #[test]
    fn every_production_template_and_revset_name_is_guarded() {
        use crate::config_layers::{REVSET_NAMES, TEMPLATE_NAMES};
        let mut missing = std::collections::BTreeSet::new();
        for (path, source) in production_sources() {
            if path.components().any(|c| c.as_os_str() == "tests") {
                continue;
            }
            let code = source
                .split_once("\n#[cfg(test)]\nmod ")
                .map_or(source.as_str(), |(production, _)| production);
            let code: String = code
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            // Templates: every raw literal containing `json(`.
            let mut rest = code.as_str();
            while let Some(at) = rest.find("r#\"") {
                let body = &rest[at + 3..];
                let Some(end) = body.find("\"#") else { break };
                let literal = &body[..end];
                rest = &body[end + 2..];
                if !literal.contains("json(") {
                    continue;
                }
                for (name, _, _) in bare_identifiers(&without_quoted(literal)) {
                    if name != "true" && name != "false" && !TEMPLATE_NAMES.contains(&name.as_str())
                    {
                        missing.insert(format!("template {name} ({})", path.display()));
                    }
                }
            }
            // Revsets: a jj revset function called anywhere outside a Rust
            // function definition (`fn subject(` is not a revset).
            for (name, call, start) in bare_identifiers(&code) {
                if call
                    && !code[..start].ends_with("fn ")
                    && JJ_REVSET_FUNCTIONS.contains(&name.as_str())
                    && !REVSET_NAMES.contains(&name.as_str())
                {
                    missing.insert(format!("revset {name}() ({})", path.display()));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "names ji's queries use but config_layers does not guard:\n{}",
            missing.into_iter().collect::<Vec<_>>().join("\n")
        );
    }

    #[test]
    fn read_sites_use_the_read_policy() {
        // Assembled at runtime so this test's own source never matches.
        let builders: Vec<String> = ["run_jj", "jj_cmd", "jj_cmd_ws", "jj_cmd_at"]
            .iter()
            .map(|name| format!("{name}("))
            .collect();
        let mut seen: HashSet<(&str, String)> = HashSet::new();
        let mut stray = Vec::new();
        for (path, source) in production_sources() {
            if path.components().any(|c| c.as_os_str() == "tests") {
                continue;
            }
            let file = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_owned();
            let code = source
                .split_once("\n#[cfg(test)]\nmod ")
                .map_or(source.as_str(), |(production, _)| production);
            for builder in &builders {
                for (offset, _) in code.match_indices(builder.as_str()) {
                    // A longer identifier (`run_jj_read(`) or a definition
                    // (`fn run_jj(`) is not a call of this builder.
                    let prev = code[..offset].chars().next_back();
                    if prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                        continue;
                    }
                    if code[..offset].ends_with("fn ") {
                        continue;
                    }
                    let line_start = code[..offset].rfind('\n').map_or(0, |i| i + 1);
                    if code[line_start..offset].trim_start().starts_with("//") {
                        continue;
                    }
                    let Some(func) = enclosing_fn(code, offset) else {
                        continue;
                    };
                    match USER_CONFIG_FNS
                        .iter()
                        .find(|(f, n)| *f == file && *n == func)
                    {
                        Some(&(f, n)) => {
                            seen.insert((f, n.to_owned()));
                        }
                        None => {
                            let line = code[..offset].matches('\n').count() + 1;
                            stray.push(format!("{file}:{line} {func} calls {builder}"));
                        }
                    }
                }
            }
        }
        assert!(
            stray.is_empty(),
            "machine reads must use the isolated read builders, or be classified in \
             USER_CONFIG_FNS:\n{}",
            stray.join("\n")
        );
        let unused: Vec<_> = USER_CONFIG_FNS
            .iter()
            .filter(|(f, n)| !seen.contains(&(*f, (*n).to_owned())))
            .collect();
        assert!(
            unused.is_empty(),
            "stale USER_CONFIG_FNS entries: {unused:?}"
        );
    }

    #[test]
    fn jj_call_census_is_maintained() {
        let files = production_sources();

        // (a) Builder boundary. The pattern is assembled at runtime so this
        // test's own source never matches it.
        let cmd_pat = format!("{}({:?})", "Command::new", "jj");
        for (path, content) in &files {
            let n = count_in_code(content, &cmd_pat);
            if path.ends_with("jujutsu.rs") {
                assert_eq!(
                    n, 6,
                    "expected exactly 6 jj Command constructions in jujutsu.rs \
                     (5 builders + version detection), found {n}"
                );
            } else {
                assert_eq!(
                    n,
                    0,
                    "raw jj subprocess outside jujutsu.rs in {} — route it \
                     through a jj_cmd* builder",
                    path.display()
                );
            }
        }

        // (b) Live/snapshot wrapper tripwire. Function names only; the `(`
        // is appended at runtime so the table doesn't count itself.
        let expected: &[(&str, usize)] = &[
            ("snapshot_ws", 11),
            // Def + snapshot_ws, guarded_new, and edit_workspace_head.
            ("run_jj_ws_live", 4),
            // Def + step_head and describe_empty_merge.
            ("run_jj_ws_live_once", 3),
            // Def + run_jj_ws_live and create_workspace.
            ("run_live_retrying", 3),
            // Def + `jj_cmd_wc`-built commands (op_restore, create_workspace,
            // split_revision, update_stale, is_working_copy_stale) + the two
            // builder-guard assertions.
            ("jj_cmd_wc", 8),
            // Def + fourteen production calls (`jj_read_cmd`'s delegation, `run_jj`,
            // the graph render and its cross-check, both forgets,
            // `rebase_source`, `squash_into`, three bookmark symbol mutations and one delete,
            // `abandon_revisions`, `export_git_refs`) + two builder-guard assertions +
            // two TestEnv builders in the recovery tests. Machine reads go
            // through `jj_read_cmd`.
            ("jj_cmd", 20),
            // Shared dispatch + its two output adapters; only this helper marks.
            ("dispatch_jj_mutation", 3),
            ("mark_iwc_mutation_dispatched", 2),
            ("run_jj_mutation", 11),
            ("run_jj_mutation_warning_lines", 3),
            // Definition and explicit export only; export must not re-arm.
            ("run_jj_warning_lines", 2),
            ("export_git_refs", 2),
            ("anchor_colocated", 2),
            // Def + `jj_cmd_ws_wc`-built commands (run_jj_ws_live, run_jj_ws_live_once,
            // is_workspace_stale, update_workspace_stale) + the two
            // builder-guard assertions.
            ("jj_cmd_ws_wc", 7),
            // Definition + five callers (`jj_read_cmd_ws`'s delegation, the
            // three ignore-WC mutations: metaedit, new_on_in_workspace,
            // progress_workspace, and `resolve_user_revision`, which needs the
            // user's config) + three guard fixtures. The recorded-state
            // reads (workspace_head_id, tracked_files_at, file_show_raw; scan and
            // save share the last, pinned to the preview commit) use
            // `jj_read_cmd_ws`.
            ("jj_cmd_ws", 9),
            ("is_workspace_stale", 7),
            ("stale_workspace_names", 3),
            // Also the in-crate ABA unwind fixture's post-add source repair.
            ("update_workspace_stale", 10),
            ("update_stale", 2),
            // The workspace identity rule is about which directory a jj
            // subprocess runs *in*, and (a) does not pin that: a new function
            // could take a `jj_cmd`/`jj_cmd_ws` command and override its
            // `current_dir` to a bare path, constructing no `Command` of its
            // own and passing every count above. Six here (`jj_cmd_at`,
            // `jj_cmd_wc`, `jj_cmd_ws`, `jj_cmd_ws_wc`, `JjEnv::apply`, and
            // `version_command`'s gated-command directory; bootstrap receives
            // its cwd from the environment) plus one in `hooks::prepare_hook`,
            // shared by both hook phases. A new one is either a jj command escaping its
            // builder's cwd or a new non-jj subprocess; both need classifying
            // before the count moves.
            //
            // Pins the method-call spelling only. A UFCS call
            // (`Command::current_dir(&mut cmd, path)`) would not move it, but
            // pinning `::current_dir(` would also count the six unrelated
            // `std::env::current_dir()` sites. A tripwire against drift, not a
            // proof.
            (".current_dir", 7),
            // Anchoring-only bare-path builder: the definition, `jj_cmd`'s
            // delegation (which keeps the raw `Command::new` count at 6, per
            // (a) above), and `default_workspace_root_via`, the one caller that
            // cannot hold a context because it asks the question whose answer
            // becomes one. Any *other* caller would be a repo-root call
            // escaping the identity guard.
            ("jj_cmd_at", 3),
            // Non-mutating completion bootstrap readers (ignore-WC, bounded
            // timeout): def + the production callers + two completion fixtures
            // + the output-policy builder test (which spawns no command)
            // (+ timeout-runner tests for run_jj_bootstrap_timeout).
            // Pinned so new completion readers trip
            // this until classified in the census doc block above.
            ("jj_cmd_bootstrap", 7),
            ("run_jj_bootstrap_timeout", 7),
            // Anchoring is a single production entry point. `commands::anchor`
            // is the only caller of `RepoContext::discover`, because it is also
            // where deferred `JI_LOG=1` initialization fires. A second caller
            // would anchor correctly and silently lose subprocess logging.
            //
            // Unqualified: a `RepoContext::`-prefixed entry would
            // miss the in-module spellings `Self::discover_from(` and
            // `Self::discover_from_with_env(`, which are exactly the bypasses
            // this is meant to see. The three names do not cross-match, because
            // the loop appends `(` and requires it immediately after the name.
            //
            // Def + `commands::anchor`'s call.
            ("discover", 2),
            // Def + `discover`'s delegation.
            ("discover_from", 2),
            // Def + `discover_from`'s delegation + the in-crate TUI test fixture
            // in `tui/dialog_common.rs`, the renamed-parent TUI fixture, and
            // the graph-pane rendering fixture.
            // Integration fixtures use this too, but
            // they live outside `src/` and so do not count here.
            ("discover_from_with_env", 5),
            // Pinned separately: counting `discover` counts anchoring *sites*,
            // not how many times one operation anchors.
            // `one_operation_takes_one_anchor` covers that second half. The
            // definition (`pub fn anchor`) does not match this pattern; these
            // are the ten production entry points: six in `main.rs` (close,
            // transfer, sync, ls, init, approvals-add) and four in `tui/mod.rs`
            // (switch, create_or_switch, create, run). `init` and
            // `approvals-add` anchor because config access takes the context.
            ("commands::anchor", 10),
            // Bootstrap current-workspace resolution, discovery-only. A cwd
            // workspace repointed between anchoring and a later probe would be
            // loaded through neither identity guard, so the only caller is
            // `RepoContext::discover`. Post-anchor code reads
            // `ctx.current_workspace_root()` instead, a different method that is
            // unrestricted, so there is no second resolution to race.
            //
            // Textual like every entry here: an import or alias followed by an
            // unqualified call would evade it.
            ("jujutsu::current_workspace_root", 1),
        ];
        for (name, want) in expected {
            let pat = format!("{name}(");
            let got: usize = files.iter().map(|(_, c)| count_in_code(c, &pat)).sum();
            assert_eq!(
                got, *want,
                "census drift for `{pat}`: expected {want} mentions, found {got}. \
                 Classify the new/removed site in the snapshot-policy census \
                 (src/jujutsu.rs) and update this table."
            );
        }
    }

    #[test]
    fn iwc_mutation_dispatch_census() {
        let source = include_str!("jujutsu.rs");
        for name in [
            "create_bookmark",
            "bookmark_set_exact",
            "bookmark_delete",
            "create_bookmark_at",
            "abandon_revisions",
            "metaedit_author_in_workspace",
            "new_on_in_workspace",
            "rebase_source",
            "squash_into",
            "progress_workspace",
            "workspace_forget_snapshotted",
            "workspace_forget_without_snapshot",
            "export_git_refs",
        ] {
            let start = source.find(&format!("fn {name}(")).unwrap();
            let body = source[start..].split_once("\n}").unwrap().0;
            let runner = if name == "export_git_refs" {
                "run_jj_warning_lines"
            } else if name.starts_with("workspace_forget_") {
                "run_jj_mutation_warning_lines"
            } else {
                "run_jj_mutation"
            };
            assert!(
                body.contains(&format!("{runner}(")),
                "{name} must use {runner}"
            );
            if name == "export_git_refs" {
                assert!(
                    !body.contains("run_jj_mutation"),
                    "export must not re-arm the flag"
                );
            }
        }
    }
}
