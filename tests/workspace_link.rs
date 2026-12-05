//! The hostile-state matrix: what ji does when a workspace this repository has
//! registered is not, in fact, a workspace of this repository.
//!
//! This file holds the states themselves and what each entry point does when
//! it meets one. Cases that extend one of `tests/jj_integration.rs`'s own
//! scenarios, such as `protection_skips_stale_third_party_and_reports`, stay
//! there.
//!
//! Everything here is reachable from a real filesystem and a real jj. The
//! repo-side registration always survives the break: `jj workspace list` goes
//! on reporting the workspace while jj cannot load it, so the two directions
//! disagree and only the workspace side knows. Corrupt *transport* (bytes no
//! jj binary emits) is not a filesystem state and is tested against the pure
//! parser in `src/jujutsu.rs` instead.

use std::path::{Path, PathBuf};
use std::process::Stdio;

mod common;
use common::{
    BreakMode, DANGLING_POINTER, Indirection, TestRepo, add_ws, break_ws_link, ji_in, make_stale,
    op_head, protection_setup, stored_pointer, symlink_ws_link,
};

use ji::commands::types::{BookmarkAction, CloseMethod, TransferMethod};
use ji::jujutsu::{self, WorkspaceEntry, WorkspaceRoot};
use ji::workspace_link::{self, LinkBreak, RepoContext, WorkspaceAssessment, WorkspaceIssue};
use ji::{commands, jj_utils};

// ---------------------------------------------------------------------------
// Reading the state back the way production reads it
// ---------------------------------------------------------------------------

/// The registration `jj workspace list` still reports for `name`.
///
/// Assessment starts from the registration, never from a path the test kept:
/// a test that classified its own `PathBuf` would prove nothing about the entry
/// jj actually hands the protection phase, including its recorded root spelling.
fn entry_of(ctx: &RepoContext, name: &str) -> WorkspaceEntry {
    jujutsu::list_workspace_entries(ctx)
        .expect("the workspace list must parse")
        .into_iter()
        .find(|e| e.name == name)
        .unwrap_or_else(|| panic!("workspace {name} must still be registered"))
}

/// The classification a broken `name` reaches, failing the test if attachment
/// could not be determined at all.
fn issue_of(ctx: &RepoContext, name: &str) -> WorkspaceIssue {
    let entry = entry_of(ctx, name);
    match ctx
        .assess_entry(&entry)
        .unwrap_or_else(|e| panic!("assessing {name} must be determinate: {e:#}"))
    {
        WorkspaceAssessment::Issue(issue) => issue,
        WorkspaceAssessment::Attached(_) => {
            panic!("workspace {name} classified as attached, but the test broke it")
        }
    }
}

/// Assert `name` classifies as a workspace of this repository.
fn assert_attached(ctx: &RepoContext, name: &str, why: &str) {
    let entry = entry_of(ctx, name);
    match ctx
        .assess_entry(&entry)
        .unwrap_or_else(|e| panic!("assessing {name} must be determinate: {e:#}"))
    {
        WorkspaceAssessment::Attached(_) => {}
        WorkspaceAssessment::Issue(issue) => {
            panic!("{name} must classify as attached ({why}), got: {issue}")
        }
    }
}

/// A second, independent repository inside the same fixture boundary.
///
/// Inside it rather than in a second `TestRepo` so both repositories share one
/// hermetic environment and one allocation sentinel; two `TestEnv`s would make
/// "did the operation touch the other repository?" a question about two
/// different jails.
fn other_repo(repo: &TestRepo, name: &str) -> PathBuf {
    let root = repo.tmp().join(name);
    std::fs::create_dir_all(&root).expect("create the second repository's directory");
    repo.jj_at(&root, &["git", "init", "--no-colocate"]);
    root
}

/// Whether `jj status` can load a workspace: jj's own verdict, for the cases
/// that assert ji's classification is *not* a mirror of it.
fn jj_can_load(repo: &TestRepo, ws: &Path) -> bool {
    repo.env.jj_output(ws, &["status"]).status.success()
}

// ---------------------------------------------------------------------------
// One case per state the resolver can positively establish
// ---------------------------------------------------------------------------

/// Every filesystem break, each to its own workspace, classified in one pass.
///
/// A table rather than ten fixtures: the cases are homogeneous (break it,
/// name the state), and ten `jj git init`s to assert ten enum variants would
/// spend most of the runtime proving jj can create a repository.
///
/// The two `MissingRepoEntry` rows and the two `NoJjDir` rows are not
/// duplicates. Each pair reaches its state by a different route (outright
/// absence versus metadata that says "not a directory", and a removed entry
/// versus a symlink to nothing), and the second of each is what a
/// `symlink_metadata` regression would break while the first still passed.
#[test]
fn every_filesystem_break_classifies_as_its_own_state() {
    type Expect = fn(&WorkspaceIssue) -> bool;

    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let elsewhere = other_repo(&repo, "elsewhere");
    let elsewhere_repo_dir = elsewhere.join(".jj").join("repo");

    let cases: Vec<(&str, BreakMode<'_>, Expect, &str)> = vec![
        (
            "dangle",
            BreakMode::Dangling,
            |i| {
                matches!(
                    i,
                    WorkspaceIssue::Unlinked(LinkBreak::DanglingPointer { .. })
                )
            },
            "Unlinked(DanglingPointer)",
        ),
        (
            "newline",
            BreakMode::TrailingNewline,
            |i| {
                matches!(
                    i,
                    WorkspaceIssue::Unlinked(LinkBreak::DanglingPointer { .. })
                )
            },
            "Unlinked(DanglingPointer)",
        ),
        (
            "nojj",
            BreakMode::NoJjDir,
            |i| matches!(i, WorkspaceIssue::Unlinked(LinkBreak::NoJjDir)),
            "Unlinked(NoJjDir)",
        ),
        (
            "jjfile",
            BreakMode::JjNotADirectory,
            |i| matches!(i, WorkspaceIssue::Unlinked(LinkBreak::NoJjDir)),
            "Unlinked(NoJjDir)",
        ),
        (
            "noentry",
            BreakMode::NoRepoEntry,
            |i| {
                matches!(
                    i,
                    WorkspaceIssue::Unlinked(LinkBreak::MissingRepoEntry { .. })
                )
            },
            "Unlinked(MissingRepoEntry)",
        ),
        (
            "entrylink",
            BreakMode::DanglingRepoEntryLink,
            |i| {
                matches!(
                    i,
                    WorkspaceIssue::Unlinked(LinkBreak::MissingRepoEntry { .. })
                )
            },
            "Unlinked(MissingRepoEntry)",
        ),
        (
            "fifo",
            BreakMode::FifoRepoEntry,
            |i| {
                matches!(
                    i,
                    WorkspaceIssue::Unlinked(LinkBreak::InvalidRepoEntry { .. })
                )
            },
            "Unlinked(InvalidRepoEntry)",
        ),
        (
            "toafile",
            BreakMode::PointerToFile,
            |i| matches!(i, WorkspaceIssue::Unlinked(LinkBreak::NotARepoDir { .. })),
            "Unlinked(NotARepoDir)",
        ),
        (
            "foreign",
            BreakMode::PointerTo(&elsewhere_repo_dir),
            |i| {
                matches!(
                    i,
                    WorkspaceIssue::Unlinked(LinkBreak::DifferentRepoDir { .. })
                )
            },
            "Unlinked(DifferentRepoDir)",
        ),
    ];

    // Broken first, assessed after, so the second pass also proves that nine
    // simultaneously broken workspaces do not stop the list resolving, nor each
    // other from being classified. Assessing each one as it is broken would
    // never reach that state.
    let mut expectations = Vec::new();
    for (name, mode, expect, expected) in cases {
        add_ws(&repo, name, &m0);
        break_ws_link(&repo, &repo.tmp().join(name), mode);
        expectations.push((name, expect, expected));
    }

    for (name, expect, expected) in expectations {
        let issue = issue_of(&ctx, name);
        assert!(
            expect(&issue),
            "{name} must classify as {expected}, got: {issue:?}"
        );
    }
}

/// The pointer and the entry path are carried into the state, not just its
/// name. A variant that reported the right *kind* of break while naming the
/// wrong path or quoting nothing would satisfy every `matches!` above and tell
/// the user nothing they can act on.
#[test]
fn a_broken_state_carries_the_evidence_for_its_own_message() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");

    let dangling = add_ws(&repo, "dangling", &m0);
    break_ws_link(&repo, &dangling, BreakMode::Dangling);
    match issue_of(&ctx, "dangling") {
        WorkspaceIssue::Unlinked(LinkBreak::DanglingPointer { stored }) => assert_eq!(
            stored,
            stored_pointer(&dangling),
            "the reported pointer must be the bytes on disk"
        ),
        other => panic!("expected a dangling pointer, got: {other:?}"),
    }

    let noentry = add_ws(&repo, "noentry", &m0);
    break_ws_link(&repo, &noentry, BreakMode::NoRepoEntry);
    match issue_of(&ctx, "noentry") {
        WorkspaceIssue::Unlinked(LinkBreak::MissingRepoEntry { path }) => assert_eq!(
            path,
            entry_of(&ctx, "noentry").path.join(".jj").join("repo"),
            "the missing entry must be named by its full path"
        ),
        other => panic!("expected a missing repo entry, got: {other:?}"),
    }
}

/// A pointer with a trailing newline resolves nowhere, and jj agrees.
///
/// jj reads the pointer with `file_util::path_from_bytes` and does not trim it,
/// so a ji that trimmed would call this workspace healthy and then hand jj a
/// workspace jj refuses to load. The assertion that matters is the pair: ji
/// says broken, jj says broken.
#[test]
fn a_trailing_newline_in_the_pointer_breaks_it_for_ji_exactly_as_for_jj() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let ws = add_ws(&repo, "nl", &m0);
    assert!(jj_can_load(&repo, &ws), "the fixture starts healthy");

    break_ws_link(&repo, &ws, BreakMode::TrailingNewline);

    assert!(
        matches!(
            issue_of(&ctx, "nl"),
            WorkspaceIssue::Unlinked(LinkBreak::DanglingPointer { .. })
        ),
        "ji must not trim the pointer"
    );
    assert!(
        !jj_can_load(&repo, &ws),
        "and jj must not load it either — if this ever passes, jj started \
         trimming and ji has to follow"
    );
}

/// A `.jj` or a `.jj/repo` reached through a symlink is healthy.
///
/// The two guards against a future `symlink_metadata` "hardening": jj follows
/// symlinks (`is_dir()`/`is_file()`), so ji must too, and a change that made
/// these fail would reject legitimate workspaces while every break above still
/// classified correctly.
#[test]
fn a_symlinked_jj_dir_or_repo_entry_is_still_attached() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");

    let via_dir = add_ws(&repo, "viadir", &m0);
    symlink_ws_link(&via_dir, Indirection::JjDir);
    assert_attached(&ctx, "viadir", "its .jj is a symlink to a real .jj");

    let via_entry = add_ws(&repo, "viaentry", &m0);
    symlink_ws_link(&via_entry, Indirection::RepoEntry);
    assert_attached(
        &ctx,
        "viaentry",
        "its .jj/repo is a symlink to a real pointer",
    );
}

/// jj reports the recorded path even after the directory is deleted
/// (jj 0.48.0, `lib/src/simple_workspace_store.rs:223-237`).
/// Root-level absence is positive proof and permits an uninvolved skip; errors
/// inside a resolvable root remain fatal rather than being read as absence.
#[test]
fn a_deleted_root_is_missing_with_its_recorded_path() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let gone = add_ws(&repo, "gone", &repo.change_id("@"));
    std::fs::remove_dir_all(&gone).unwrap();
    assert_eq!(
        issue_of(&ctx, "gone"),
        WorkspaceIssue::MissingRoot { root: gone.clone() }
    );
    assert_eq!(entry_of(&ctx, "gone").path, gone);
}

/// A stale workspace is attached. Staleness is a different axis, with its own
/// recovery path (`jj workspace update-stale`), and the existing
/// stale-skip behavior in `tests/jj_integration.rs` depends on this classifying
/// as healthy.
#[test]
fn a_stale_workspace_is_attached_not_broken() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let obs = add_ws(&repo, "obs", &m0);
    make_stale(&repo, "obs", "stale-maker.txt");

    assert_attached(&ctx, "obs", "staleness is not detachment");
    assert!(
        !jj_can_load(&repo, &obs),
        "the fixture is genuinely stale — jj refuses it"
    );
}

/// "`jj status` succeeds iff attached" is false in both directions; each
/// direction is asserted with its own state.
///
/// So classifying by "shell out to jj and see" would be wrong: it would call
/// the foreign workspace healthy, because jj loads it for the *other*
/// repository, which is exactly the mutation ji must not make. And it would
/// call the stale and working-copy-damaged ones detached, though they are
/// attached and have their own recovery paths.
#[test]
fn attachment_is_not_a_mirror_of_whether_jj_can_load_it() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");

    // Direction 1: jj loads it, ji says foreign.
    let foreign = faithful_foreign_workspace(&repo, "foreign");
    assert!(
        jj_can_load(&repo, &foreign),
        "the foreign workspace is a real, loadable workspace — of the other repo"
    );
    assert!(
        matches!(
            issue_of(&ctx, "foreign"),
            WorkspaceIssue::Unlinked(LinkBreak::DifferentRepoDir { .. })
        ),
        "loadable by jj is not the same as attached here"
    );

    // Direction 2a: jj refuses it, ji says attached (staleness).
    let stale = add_ws(&repo, "stale", &m0);
    make_stale(&repo, "stale", "stale-maker.txt");
    assert!(!jj_can_load(&repo, &stale));
    assert_attached(&ctx, "stale", "a stale workspace is still this repo's");

    // Direction 2b: jj refuses it, ji says attached (damaged working-copy
    // state). `Attached` proves only that the repo pointer resolves here;
    // `snapshot_ws` then fails loudly.
    let damaged = add_ws(&repo, "damaged", &m0);
    std::fs::remove_dir_all(damaged.join(".jj").join("working_copy"))
        .expect("remove the workspace's working-copy state");
    assert!(!jj_can_load(&repo, &damaged));
    assert_attached(
        &ctx,
        "damaged",
        "a damaged working copy is still this repo's",
    );
}

/// A workspace of repository B, registered in repository A, at a path A still
/// believes is its own.
///
/// Repointing an existing workspace of A at B is *not* this state: its
/// `.jj/working_copy` still belongs to A, so jj cannot load it for B either and
/// the fixture would prove only that a corrupt directory is corrupt. The
/// faithful shape is A's registration outliving the directory: add to A, move
/// the directory aside, and let B create a real workspace of its own at the
/// pathname A recorded.
fn faithful_foreign_workspace(repo: &TestRepo, name: &str) -> PathBuf {
    let m0 = repo.change_id("@");
    let path = add_ws(repo, name, &m0);
    let aside = repo.tmp().join(format!("{name}-old"));
    std::fs::rename(&path, &aside).expect("move A's workspace directory aside");

    let elsewhere = other_repo(repo, &format!("{name}-repo"));
    repo.jj_r(
        &elsewhere,
        &[
            "workspace",
            "add",
            "--revision",
            "@-",
            &path.to_string_lossy(),
            "--name",
            name,
        ],
    );
    path
}

// ---------------------------------------------------------------------------
// What the entry points do when they meet one
// ---------------------------------------------------------------------------

/// The frozen source-revision set an abandon carries from the dialog.
///
/// Only the change ids are compared (`src/commands/close.rs`, the `live_set !=
/// frozen_set` check), so the description is free, which is why this does not
/// spend a query per revision to recover the real ones.
fn frozen_revisions(repo: &TestRepo, ws: &str) -> Vec<jujutsu::RevisionInfo> {
    jj_utils::workspace_unique_change_ids(&repo.ctx(), ws)
        .expect("the source's live revision set")
        .into_iter()
        .map(|change_id| jujutsu::RevisionInfo {
            change_id,
            description: "frozen".to_string(),
        })
        .collect()
}

fn close_params<'a>(
    ctx: &'a RepoContext,
    source: (&'a str, &'a Path),
    target: (&'a str, &'a Path),
    method: CloseMethod,
    revisions: &'a [jujutsu::RevisionInfo],
) -> commands::close::CloseParams<'a> {
    commands::close::CloseParams {
        ctx,
        source_name: source.0,
        source_path: source.1,
        target_name: target.0,
        target_path: target.1,
        target_change_id: "",
        method,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    }
}

/// Assert an involved-workspace refusal names what the user needs: which
/// workspace, that it is part of *this* operation, the pointer to correct, and a
/// repair. A refusal missing any of those is a dead end for whoever hits it.
fn assert_involved_refusal(text: &str, name: &str, context: &str) {
    for expected in [name, "part of this operation", DANGLING_POINTER] {
        assert!(
            text.contains(expected),
            "{context}: the refusal must name {expected:?}, got: {text}"
        );
    }
    assert!(
        text.contains("jj workspace"),
        "{context}: the refusal must name a repair, not just a cause: {text}"
    );
}

/// A detached uninvolved workspace, on the disposal path. `close --method
/// abandon` destroys revisions, so "proceed anyway" is the strongest form of
/// the skip, and the advisory has to say plainly that the skipped workspace's
/// pending edits were *not* captured, or "proceeded" reads as "handled".
#[test]
fn an_abandon_close_proceeds_past_a_detached_third_party_with_an_advisory() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, feat) = protection_setup(&repo);
    let obs = add_ws(&repo, "obs", &m0);
    break_ws_link(&repo, &obs, BreakMode::Dangling);

    let revisions = frozen_revisions(&repo, "feat");
    let params = close_params(
        &ctx,
        ("feat", &feat),
        ("default", repo.root()),
        CloseMethod::Abandon,
        &revisions,
    );
    let result =
        commands::close::close(&params).expect("a detached third party must not block an abandon");

    let advisory = result
        .warnings
        .first()
        .expect("the skip advisory must be reported");
    assert!(
        advisory.contains("obs") && advisory.contains(DANGLING_POINTER),
        "the advisory must name the workspace and its pointer: {advisory}"
    );
    assert!(
        advisory.contains("could NOT capture pending edits"),
        "the advisory must not read as \"handled\": {advisory}"
    );
    assert!(
        advisory.contains("jj workspace forget"),
        "the advisory must name a repair: {advisory}"
    );

    // And the abandon really ran; the skip did not turn it into a no-op.
    assert!(
        !jujutsu::list_workspace_entries(&ctx)
            .expect("the workspace list must parse")
            .iter()
            .any(|e| e.name == "feat"),
        "the source workspace must have been abandoned and forgotten"
    );
}

/// A foreign uninvolved workspace. Skipping it matters more than skipping a
/// broken one: the alternative is not a failed snapshot but a successful
/// mutation of somebody else's repository.
///
/// The op head of repository B is the witness. Every jj operation moves it, so
/// if ji had snapshotted `obs` as a workspace of A (which is what
/// `jj -R A workspace list` invites), B's head would have moved.
#[test]
fn an_operation_never_reaches_the_repository_a_foreign_workspace_belongs_to() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    let obs = faithful_foreign_workspace(&repo, "obs");

    // A pending un-snapshotted edit, so there is something a snapshot would
    // capture and something for B's head to move over.
    std::fs::write(obs.join("pending.txt"), "unsaved").expect("write B's pending edit");
    let b_root = repo.tmp().join("obs-repo");
    // The other repository gets its own anchored context: reading a
    // repository's op heads requires proving which repository it is, even for
    // a test asserting that ji left it alone.
    let b_ctx = ji::workspace_link::RepoContext::discover_from_with_env(&b_root, repo.jj_env())
        .expect("anchor the foreign repository");
    let before = jujutsu::read_op_heads(&b_ctx).expect("B has an operation head");

    let params = close_params(
        &ctx,
        ("feat", &feat),
        ("default", repo.root()),
        CloseMethod::Merge,
        &[],
    );
    let result = commands::close::close(&params)
        .expect("a foreign third party must not block the operation");

    let advisory = result
        .warnings
        .first()
        .expect("the skip advisory must be reported");
    assert!(
        advisory.contains("obs") && advisory.contains("belongs to a different repository"),
        "the advisory must name the workspace and the relationship: {advisory}"
    );
    assert!(
        advisory.contains("Do NOT simply repoint it"),
        "repointing is the obvious move and the wrong one — the advisory must say so: {advisory}"
    );
    assert_eq!(
        jujutsu::read_op_heads(&b_ctx).expect("B still has an operation head"),
        before,
        "the other repository must not have been operated on at all"
    );
}

fn run_sync(ctx: &RepoContext, source: &Path, target: &Path) -> anyhow::Result<()> {
    commands::sync::sync(&commands::sync::SyncParams {
        ctx,
        source_name: "feat",
        source_path: source,
        target_name: "mate",
        target_path: target,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    })
    .map(|_| ())
}

fn run_transfer(ctx: &RepoContext, source: &Path, target: &Path) -> anyhow::Result<()> {
    commands::transfer::transfer(&commands::transfer::TransferParams {
        ctx,
        source_name: "feat",
        source_path: source,
        target_name: "mate",
        target_path: target,
        method: TransferMethod::Rebase,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    })
    .map(|_| ())
}

fn run_close(ctx: &RepoContext, source: &Path, target: &Path) -> anyhow::Result<()> {
    commands::close::close(&close_params(
        ctx,
        ("feat", source),
        ("mate", target),
        CloseMethod::Merge,
        &[],
    ))
    .map(|_| ())
}

/// A broken workspace the operation *consumes* is fatal in every role.
///
/// Skipping is defensible only for a workspace the operation does not touch: a
/// source's or target's pending edits are an input, so proceeding without them
/// would silently operate on a state the user never had.
///
/// Both roles are linked workspaces rather than `default`.
/// Breaking `default` is a different failure (it fails at the anchor, before
/// any role exists), so using it as the target would test the anchor twice and
/// the target never.
///
/// One fixture for all six: each attempt aborts, and the assertion that nothing
/// moved is also what makes reuse sound.
#[test]
fn every_involved_role_refuses_a_detached_workspace() {
    type Run = fn(&RepoContext, &Path, &Path) -> anyhow::Result<()>;

    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, feat) = protection_setup(&repo);
    let mate = add_ws(&repo, "mate", &m0);
    let healthy = [stored_pointer(&feat), stored_pointer(&mate)];
    let before = op_head(&repo);

    let cases: &[(&str, usize, Run)] = &[
        ("sync (source)", 0, run_sync),
        ("sync (target)", 1, run_sync),
        ("transfer (source)", 0, run_transfer),
        ("transfer (target)", 1, run_transfer),
        ("close (source)", 0, run_close),
        ("close (target)", 1, run_close),
    ];

    for (label, which, run) in cases {
        let (name, path) = if *which == 0 {
            ("feat", &feat)
        } else {
            ("mate", &mate)
        };
        break_ws_link(&repo, path, BreakMode::Dangling);

        match run(&ctx, &feat, &mate) {
            Ok(()) => panic!("{label}: a detached workspace in this role must be fatal"),
            Err(err) => assert_involved_refusal(&format!("{err:#}"), name, label),
        }
        assert_eq!(
            op_head(&repo),
            before,
            "{label}: nothing may be mutated before the refusal"
        );

        std::fs::write(path.join(".jj").join("repo"), &healthy[*which])
            .expect("repair the pointer for the next role");
    }
}

/// The same refusal at the CLI's own entry point.
///
/// `snapshot_workspaces` is where a command that never builds a full operation
/// still touches its workspaces, so a guard that lived only inside the
/// protection phase would leave this path open.
#[test]
fn the_cli_entry_snapshot_refuses_a_detached_workspace() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, _feat) = protection_setup(&repo);
    let obs = add_ws(&repo, "obs", &m0);
    break_ws_link(&repo, &obs, BreakMode::Dangling);
    let before = op_head(&repo);

    let err = commands::snapshot_workspaces(&ctx, &[("obs", WorkspaceRoot::Resolved(&obs))])
        .expect_err("the entry snapshot must refuse a workspace it cannot snapshot");
    assert_involved_refusal(&format!("{err:#}"), "obs", "snapshot_workspaces");
    assert_eq!(op_head(&repo), before, "nothing may be snapshotted");
}

/// Forgetting a broken workspace still works. It is the one operation that
/// must stay available, because it is the repair.
///
/// It is also the reason `workspace_forget_without_snapshot` exists: the
/// snapshotting variant would try to load the workspace first and fail, leaving
/// the user with a registration they cannot drop through ji at all.
#[test]
fn a_detached_workspace_can_still_be_forgotten() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let orphan = add_ws(&repo, "orphan", &m0);
    break_ws_link(&repo, &orphan, BreakMode::Dangling);

    jujutsu::workspace_forget_without_snapshot(&ctx, "orphan")
        .expect("a broken workspace must still be forgettable");

    assert!(
        !jujutsu::list_workspace_entries(&ctx)
            .expect("the workspace list must parse")
            .iter()
            .any(|e| e.name == "orphan"),
        "the registration must be gone"
    );
    assert!(
        orphan.exists(),
        "and the directory is left alone — forget is not delete"
    );
}

/// An *indeterminate* link aborts rather than being skipped; the skip rule
/// rests on this distinction.
///
/// A symlink cycle rather than `chmod 000`: ELOOP is deterministic on macOS,
/// while permission behavior varies under root and on unusual CI. The state is
/// close to a skippable one (the pointer is readable, a path exists) and
/// differs only in that resolving it yields neither an answer nor absence.
/// Anything short of positive proof aborts.
#[test]
fn an_indeterminate_link_aborts_rather_than_being_skipped() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, feat) = protection_setup(&repo);
    let obs = add_ws(&repo, "obs", &m0);
    break_ws_link(&repo, &obs, BreakMode::SymlinkLoop);
    let before = op_head(&repo);

    let params = close_params(
        &ctx,
        ("feat", &feat),
        ("default", repo.root()),
        CloseMethod::Merge,
        &[],
    );
    let Err(err) = commands::close::close(&params) else {
        panic!("an undeterminable third party must abort, not be skipped");
    };
    let text = format!("{err:#}");
    assert!(
        text.contains("loop-a"),
        "the abort must name what could not be resolved: {text}"
    );
    assert_eq!(op_head(&repo), before, "and nothing may be mutated");
}

#[test]
fn an_indeterminate_jj_directory_aborts_the_protection_phase() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, feat) = protection_setup(&repo);
    let orphan = add_ws(&repo, "orphan", &m0);
    let info = commands::detect_sync_mode(&ctx, "feat", "default").unwrap();
    let marker = orphan.join(".jj");
    std::fs::rename(&marker, orphan.join(".jj-saved")).unwrap();
    let partner = repo.tmp().join("jj-loop-partner");
    std::os::unix::fs::symlink(&partner, &marker).unwrap();
    std::os::unix::fs::symlink(&marker, &partner).unwrap();
    let before = op_head(&repo);
    let err = commands::prepare_execution_freshness(
        &ctx,
        &info,
        "feat",
        &feat,
        "default",
        repo.root(),
        true,
        true,
        None,
        false,
        None,
    )
    .err()
    .expect("an error inside a resolvable root must abort");
    let text = format!("{err:#}");
    assert!(
        text.contains(&ji::approvals::render_path(&marker)),
        "{text}"
    );
    assert!(text.contains("Too many levels of symbolic links"), "{text}");
    assert_eq!(
        op_head(&repo),
        before,
        "protection must abort before snapshotting"
    );
}

// ---------------------------------------------------------------------------
// Transport and rendering
// ---------------------------------------------------------------------------

/// Add a workspace whose *name* is not its directory name, for the cases about
/// what a name does to a message rather than to the filesystem.
fn add_named_ws(repo: &TestRepo, dir: &str, name: &str, rev: &str) -> PathBuf {
    let path = repo.tmp().join(dir);
    repo.jj_r(
        repo.root(),
        &[
            "workspace",
            "add",
            &path.to_string_lossy(),
            "--name",
            name,
            "--revision",
            rev,
            "-m",
            "start",
        ],
    );
    path
}

/// The advisory a close emits for whatever it skipped.
fn skip_advisory(repo: &TestRepo, ctx: &RepoContext, feat: &Path) -> String {
    let params = close_params(
        ctx,
        ("feat", feat),
        ("default", repo.root()),
        CloseMethod::Merge,
        &[],
    );
    commands::close::close(&params)
        .expect("the skipped workspace must not block the operation")
        .warnings
        .first()
        .expect("the skip advisory must be reported")
        .clone()
}

fn loop_root(repo: &TestRepo, root: &Path) {
    let partner = repo.tmp().join("root-loop-partner");
    std::fs::remove_dir_all(root).unwrap();
    std::os::unix::fs::symlink(&partner, root).unwrap();
    std::os::unix::fs::symlink(root, &partner).unwrap();
}

/// The root-level exception permits an uninvolved skip with ji's OS error.
/// The same ELOOP inside a resolvable root's `.jj` or `.jj/repo` still aborts.
#[test]
fn an_unresolvable_root_is_skipped_and_says_why() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, feat) = protection_setup(&repo);
    let orphan = add_ws(&repo, "orphan", &m0);
    loop_root(&repo, &orphan);
    let advisory = skip_advisory(&repo, &ctx, &feat);
    for expected in [
        "orphan",
        &ji::approvals::render_path(&orphan),
        "Too many levels of symbolic links",
    ] {
        assert!(
            advisory.contains(expected),
            "missing {expected}: {advisory}"
        );
    }
    match issue_of(&ctx, "orphan") {
        WorkspaceIssue::RootUnavailable { diagnostic, .. } => {
            assert_ne!(diagnostic, jujutsu::NO_RECORDED_ROOT);
        }
        other => panic!("expected an unavailable root, got {other:?}"),
    }
}

/// Neither error is a pathless jj report: ji distinguishes positive absence
/// from an indeterminate root, preserving the path and cause in its advice.
#[test]
fn an_absent_root_and_an_unreadable_one_do_not_read_the_same() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, _) = protection_setup(&repo);
    let absent = add_ws(&repo, "absent", &m0);
    std::fs::remove_dir_all(&absent).unwrap();
    let unreadable = add_ws(&repo, "unreadable", &m0);
    loop_root(&repo, &unreadable);
    assert_eq!(
        issue_of(&ctx, "absent"),
        WorkspaceIssue::MissingRoot { root: absent }
    );
    assert!(
        matches!(issue_of(&ctx, "unreadable"), WorkspaceIssue::RootUnavailable { root: Some(root), diagnostic } if root == unreadable && diagnostic.contains("Too many levels of symbolic links"))
    );
}

#[test]
fn an_unresolvable_involved_root_is_fatal() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, feat) = protection_setup(&repo);
    let mate = add_ws(&repo, "mate", &m0);
    let assessed = repo.assessed("feat", &feat);
    let selected = ctx
        .select_switch_target("feat", WorkspaceRoot::Resolved(&feat))
        .unwrap()
        .unwrap();
    loop_root(&repo, &feat);
    std::fs::write(mate.join("pending.txt"), "not snapshotted").unwrap();
    let before = op_head(&repo);
    let err = run_transfer(&ctx, &feat, &mate).unwrap_err();
    let text = format!("{err:#}");
    for expected in [
        "part of this operation",
        "feat",
        "Too many levels of symbolic links",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    let err = ctx.ensure_workspace(&assessed).unwrap_err();
    assert!(
        format!("{err:#}").contains("Too many levels of symbolic links"),
        "{err:#}"
    );
    let disposition = ctx.revalidate_switch_target(&selected).unwrap();
    assert!(
        matches!(disposition, ji::workspace_link::SwitchDisposition::Refuse(ref reason) if reason.contains("Too many levels of symbolic links")),
        "{disposition:?}"
    );
    assert_eq!(op_head(&repo), before, "nothing may be snapshotted");
}

/// A *default* workspace root ending in a space, a `\r` or a `\n` anchors
/// losslessly.
///
/// No third-party case can reach this. The default root is what
/// `jj workspace root --name default` returns and what the whole operation is
/// then anchored to, and `jj workspace root` writes the path followed by exactly
/// one newline, so a `trim()` there silently mangles the identity everything
/// else is compared against, and `lines()`, `trim_end()` and `trim()` each eat a
/// different subset of these three.
///
/// The change id is round-tripped through a live repository in the same pass,
/// which also exercises the JSON field encoding.
#[test]
fn a_default_root_ending_in_whitespace_anchors_losslessly() {
    for suffix in [" ", "\r", "\n"] {
        let layout = format!("repo/main{suffix}");
        let repo = TestRepo::with_layout(&layout);
        let why = format!("default root ending in {suffix:?}");
        repo.commit_file("base.txt", "base", "M0");

        let ctx = repo.ctx();
        assert_eq!(
            ctx.root(),
            repo.root(),
            "{why}: anchoring must keep the root byte for byte"
        );

        let entry = entry_of(&ctx, "default");
        assert_eq!(
            entry.path,
            repo.root().canonicalize().expect("canonicalize the root"),
            "{why}: the listed root must survive the transport too"
        );
        assert_eq!(
            entry.change_id,
            repo.jj_query(repo.root(), "@", "change_id"),
            "{why}: and the neighbouring change id must be undisturbed"
        );
        assert_attached(&ctx, "default", &why);
    }
}

/// A workspace name and a stored pointer are attacker-adjacent text, and both
/// reach the user through the advisory.
///
/// A name carrying ESC could repaint the terminal and a `\n` could scroll the
/// warning away, on a message whose job is to say that pending edits were not
/// captured. And the pointer is file *contents*, so unlike a filename
/// it need not be UTF-8: rendering it lossily would collapse every invalid
/// sequence to U+FFFD, telling the user to fix a pointer while refusing to show
/// it, and making two different broken pointers indistinguishable.
/// The name and the pointer are checked separately.
///
/// One combined advisory would let pointer-side escaping regress while the
/// name supplied the same escapes. Each half below carries all five controls,
/// and each is asserted against a string only that half can have contributed
/// to: the pointer against `LinkBreak`'s own rendering, which contains no name
/// at all, and the name against the advisory.
///
/// The two go through different escapers (`render_line` for the name, which is
/// `str`, and `render_bytes` for the pointer, which is file *contents* and need
/// not be UTF-8), so covering one proves nothing about the other.
///
/// They are also separate fixtures, not two halves of one. Sharing a fixture
/// would put two broken workspaces in one repository, and the advisory this
/// asserts on is the *first* warning, from whichever workspace the phase
/// happened to reach first. The name assertions would then pass on the
/// pointer's escapes.
const HOSTILE_RAW: [char; 5] = ['\u{1b}', '\r', '\n', '\u{1f}', '\u{1e}'];
const HOSTILE_ESCAPED: [&str; 5] = ["\\u{1b}", "\\u{d}", "\\u{a}", "\\u{1f}", "\\u{1e}"];

/// The pointer half, asserted twice: against `LinkBreak`'s own rendering (which
/// contains no workspace name, so nothing there can have come from one), and
/// then against the advisory the user actually sees, which is the surface the
/// case is about. The workspace is named `ptr`, so it contributes no escapes of
/// its own to the second assertion either.
#[test]
fn a_hostile_stored_pointer_is_escaped_byte_for_byte() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, feat) = protection_setup(&repo);

    let ws = add_named_ws(&repo, "ptr", "ptr", &m0);
    break_ws_link(
        &repo,
        &ws,
        BreakMode::PointerBytes(b"\xff\xfe\x1b\r\n\x1e\x1f/gone"),
    );

    let rendered = issue_of(&ctx, "ptr").to_string();
    for (raw, escaped) in HOSTILE_RAW.iter().zip(HOSTILE_ESCAPED) {
        assert!(
            !rendered.contains(*raw),
            "the pointer must not render a raw {raw:?}: {rendered:?}"
        );
        assert!(
            rendered.contains(escaped),
            "the pointer's {escaped} must appear escaped: {rendered:?}"
        );
    }
    for escaped in ["\\xff", "\\xfe"] {
        assert!(
            rendered.contains(escaped),
            "the pointer's {escaped} must appear escaped: {rendered:?}"
        );
    }
    assert!(
        !rendered.contains('\u{fffd}'),
        "invalid bytes must be escaped, not replaced: {rendered:?}"
    );

    // And through the surface the case is actually about. `ptr` is the only
    // broken workspace here and its name is plain, so every escape below came
    // from the pointer.
    let advisory = skip_advisory(&repo, &ctx, &feat);
    for (raw, escaped) in HOSTILE_RAW.iter().zip(HOSTILE_ESCAPED) {
        assert!(
            !advisory.contains(*raw),
            "the advisory must not emit a raw {raw:?}: {advisory:?}"
        );
        assert!(
            advisory.contains(escaped),
            "the pointer's {escaped} must reach the advisory escaped: {advisory:?}"
        );
    }
    for escaped in ["\\xff", "\\xfe"] {
        assert!(
            advisory.contains(escaped),
            "the pointer's {escaped} must reach the advisory escaped: {advisory:?}"
        );
    }
    assert!(
        !advisory.contains('\u{fffd}'),
        "and must not be lossily replaced on the way: {advisory:?}"
    );
}

/// The name half, through the advisory that actually reaches the user.
///
/// Exactly one workspace is broken, and its pointer is the plain
/// [`DANGLING_POINTER`], which holds no control bytes, so every escape asserted
/// below can only have come from the name.
#[test]
fn a_hostile_workspace_name_is_escaped_in_the_advisory() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, feat) = protection_setup(&repo);

    let name = "od\u{1b}d\rn\u{1f}x\u{1e}y\nz";
    let ws = add_named_ws(&repo, "hostile", name, &m0);
    break_ws_link(&repo, &ws, BreakMode::Dangling);
    assert!(
        !DANGLING_POINTER.contains(HOSTILE_RAW),
        "the pointer must contribute no control bytes, or this proves nothing"
    );

    let advisory = skip_advisory(&repo, &ctx, &feat);
    for (raw, escaped) in HOSTILE_RAW.iter().zip(HOSTILE_ESCAPED) {
        assert!(
            !advisory.contains(*raw),
            "the advisory must not emit a raw {raw:?}: {advisory:?}"
        );
        assert!(
            advisory.contains(escaped),
            "the name's {escaped} must appear escaped: {advisory:?}"
        );
    }
}

/// Two different unreadable pointers must not render the same.
///
/// Injectivity is what makes the advisory actionable at all, and it is the
/// property `to_string_lossy` would destroy while every other assertion above
/// still passed.
#[test]
fn two_different_invalid_pointers_render_differently() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");

    let one = add_ws(&repo, "one", &m0);
    let two = add_ws(&repo, "two", &m0);
    break_ws_link(&repo, &one, BreakMode::PointerBytes(b"\xff\xfe"));
    break_ws_link(&repo, &two, BreakMode::PointerBytes(b"\xfe\xff"));

    let rendered = |name: &str| format!("{}", issue_of(&ctx, name));
    assert_ne!(
        rendered("one"),
        rendered("two"),
        "two distinct pointers rendered identically — the escaping is not injective"
    );
}

// ---------------------------------------------------------------------------
// The incident, end to end
// ---------------------------------------------------------------------------

/// Renaming the repository directory detaches an older workspace, replayed
/// through the real binary, with its negative control.
///
/// A workspace's `.jj/repo` holds a relative path, while the repo records
/// its workspaces relative to `.jj/repo`, so renaming the repository directory
/// keeps the repo→workspace direction intact and breaks only the
/// workspace→repo one. `jj workspace list` therefore still reports `obs` as
/// healthy, nothing notices until an operation tries to snapshot it, and `feat`
/// and `feat2`, added *after* the rename, are fine: the repository looks normal
/// from every direction except `obs`'s own.
///
/// Through `CARGO_BIN_EXE_ji` rather than the command functions, because the
/// user-visible property is the exit status: one detached directory must not
/// make every sync/close/transfer in the repository fail. The fixture
/// configures no hooks, so no approval store is needed.
#[test]
fn the_repository_rename_scenario_end_to_end_through_the_binary() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let obs = add_ws(&repo, "obs", &m0);

    // The rename. `repo.root()` is stale from here on; the repository lives at
    // `renamed`, and every later call names it explicitly.
    let renamed = repo.tmp().join("repo").join("renamed");
    std::fs::rename(repo.root(), &renamed).expect("rename the repository directory");

    // Added after the rename, as they were: these two are healthy throughout.
    // Each gets described work, because an *adaptive* close (what bare
    // `ji close` resolves to) has nothing to decide between two empty
    // workspaces, and the default method is the one the user actually ran.
    let mut added = Vec::new();
    for name in ["feat", "feat2"] {
        let path = repo.tmp().join(name);
        repo.jj_r(
            &renamed,
            &[
                "workspace",
                "add",
                &path.to_string_lossy(),
                "--name",
                name,
                "--revision",
                &m0,
                "-m",
                "start",
            ],
        );
        repo.jj_at(&path, &["new", "-m", "work"]);
        std::fs::write(path.join(format!("{name}.txt")), "work").expect("write the workspace file");
        repo.jj_at(&path, &["describe", "-m", &format!("{name}: work")]);
        added.push(path);
    }
    let (feat, feat2) = (&added[0], &added[1]);

    // The asymmetry, asserted before ji is involved at all: the repository
    // still resolves `obs`'s root, and `obs` cannot load the repository.
    let ctx = ji::workspace_link::RepoContext::discover_from_with_env(&renamed, repo.jj_env())
        .expect("the renamed repository still anchors");
    assert_eq!(
        entry_of(&ctx, "obs").path,
        obs.canonicalize().expect("canonicalize obs"),
        "the repo→workspace direction still resolves, which is what hid this"
    );
    assert!(
        !jj_can_load(&repo, &obs),
        "and the workspace→repo direction is broken"
    );

    // A detached uninvolved workspace must not make the close fail.
    let out = ji_in(&repo.env, feat)
        .args(["close", "default"])
        .stdin(Stdio::null())
        .output()
        .expect("run ji close");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "one detached workspace must not block the close; stderr: {err}"
    );
    assert!(
        err.contains("(ji)::warning:") && err.contains("obs"),
        "the advisory must reach the user on stderr: {err}"
    );
    assert!(
        err.contains("could NOT capture pending edits"),
        "and must not read as \"handled\": {err}"
    );
    assert!(
        !jujutsu::list_workspace_entries(&ctx)
            .expect("the workspace list must parse")
            .iter()
            .any(|e| e.name == "feat"),
        "the close really happened"
    );

    // The negative control. Repairing `obs` means writing the pointer jj would
    // have written: relative to `<obs>/.jj`, which is what makes it survive a
    // later rename of the workspace and not of the repository.
    std::fs::write(obs.join(".jj").join("repo"), b"../../repo/renamed/.jj/repo")
        .expect("repair the pointer");
    repo.jj_at(&obs, &["workspace", "update-stale"]);
    assert!(jj_can_load(&repo, &obs), "obs is repaired");

    // `feat2`, because `feat` was consumed above.
    let out = ji_in(&repo.env, feat2)
        .args(["close", "default"])
        .stdin(Stdio::null())
        .output()
        .expect("run ji close");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "the repaired repo closes too: {err}");
    assert!(
        !err.contains("obs"),
        "a repaired workspace must produce no advisory at all: {err}"
    );
}

// ---------------------------------------------------------------------------
// Subprocess logging: what `JI_LOG` captures, and what it must not
// ---------------------------------------------------------------------------

/// Repository discovery is unlogged in both `JI_LOG` modes.
///
/// `JI_LOG=1` cannot record discovery (the log lives in the current
/// workspace's `.ji`, and which directory that is is what discovery is
/// answering), so recording it under an explicit path alone would make the two
/// modes capture different call sets for a reason no reader of the log could
/// infer. Driven through the binary because the property is about a whole
/// process's startup, not about one function.
#[test]
fn repository_discovery_is_not_captured_by_the_subprocess_log() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");
    let log = repo.tmp().join("explicit.log");

    let out = repo
        .ji()
        .env("JI_LOG", &log)
        .arg("ls")
        .stdin(Stdio::null())
        .output()
        .expect("run ji ls");
    assert!(
        out.status.success(),
        "ji ls failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let captured = std::fs::read_to_string(&log).expect("the explicit log was written");
    assert!(
        !captured.contains("workspace root"),
        "discovery must not appear in the log; got:\n{captured}"
    );
    assert!(
        !captured.trim().is_empty(),
        "but the log must still capture the command's own jj calls"
    );
}

/// After the root stops being a workspace of this
/// repository, TUI startup `.ji` creation must refuse rather than operate on
/// whatever is there now.
///
/// Through the real fixture rather than a filesystem-only tree, because the
/// in-crate test in `src/jj_utils.rs` already covers the classifier half; what
/// this adds is that a context built by real discovery against a real jj
/// repository refuses the same way.
#[test]
fn tui_startup_ji_creation_refuses_a_root_that_stopped_being_ours() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");
    let ctx = repo.ctx();

    // Happy path first, so the refusal below cannot be an artifact of an
    // unusable fixture.
    let ji = jj_utils::ensure_ji_dir(jj_utils::JiDir::Repo(&ctx)).expect("the intact root");
    assert!(ji.is_dir());
    std::fs::remove_dir_all(&ji).expect("remove the .ji we just made");

    // The root stops being a workspace at all. `jj workspace list` from
    // elsewhere would still report it; only this direction knows.
    std::fs::rename(repo.root().join(".jj"), repo.root().join(".jj-moved"))
        .expect("move the repository metadata aside");

    let err = jj_utils::ensure_ji_dir(jj_utils::JiDir::Repo(&ctx))
        .expect_err("a root that stopped being ours must not get a .ji directory");
    assert!(
        workspace_link::is_identity_refusal(&err),
        "expected an identity refusal, got: {err:#}"
    );
    assert!(
        !ji.exists(),
        "nothing may be created in a directory that stopped being ours"
    );
}

/// Logging is best-effort, including at the one point only the binary
/// reaches: the `OpenOptions::open` itself.
///
/// A *directory* where the log file belongs makes the open fail with the
/// repository intact, and the command must still succeed. Nothing in-process
/// can cover this: `open` writes the process-global `LOG`, so an in-crate test
/// would bind the whole test binary.
#[test]
fn an_unopenable_repo_relative_log_does_not_fail_the_command() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");
    std::fs::create_dir_all(repo.root().join(".ji").join("subprocess.log"))
        .expect("a directory where the log file belongs");

    let out = repo
        .ji()
        .env("JI_LOG", "1")
        .arg("ls")
        .stdin(Stdio::null())
        .output()
        .expect("run ji ls");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "an unopenable log must not fail the command: {err}"
    );
    assert!(
        err.contains("cannot open"),
        "the failure must still be reported: {err}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "and the command's own output must be unaffected"
    );
}

/// Config reads against a repository that stopped being ours must refuse, not
/// read it as an *unconfigured* one.
///
/// `load_config` answers a missing file with
/// `Config::default()`, and a default config has no hooks, so a silent
/// fall-through here would also mean creation proceeds with no approval gate at
/// all, against a repository nobody proved.
#[test]
fn config_reads_refuse_a_root_that_stopped_being_ours() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");
    let ctx = repo.ctx();
    assert!(
        ji::config::load_config(&ctx).is_ok(),
        "the intact root reads"
    );

    std::fs::rename(repo.root().join(".jj"), repo.root().join(".jj-moved"))
        .expect("move the repository metadata aside");

    assert!(
        ji::config::load_config(&ctx).is_err(),
        "an unprovable repository must not read as an unconfigured one"
    );
    assert!(
        ji::config::create_config(&ctx).is_err(),
        "and must not be written into"
    );
    assert!(
        !repo.root().join(".config").exists(),
        "nothing may be created in a directory that stopped being ours"
    );
}

/// `ji init` writes into the *default* workspace, not the one it was invoked
/// from.
///
/// Also the only test that proves `ji init` is wired through `create_config`
/// at all; the test above calls the function, not the command.
#[test]
fn ji_init_writes_the_config_into_the_default_workspace() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let linked = add_ws(&repo, "feat", &m0);

    let out = ji_in(&repo.env, &linked)
        .arg("init")
        .stdin(Stdio::null())
        .output()
        .expect("run ji init");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "ji init failed: {err}");

    assert!(
        repo.root().join(".config").join("ji.toml").is_file(),
        "the template lands in the default workspace: {err}"
    );
    assert!(
        !linked.join(".config").exists(),
        "and not in the workspace it was invoked from"
    );
}

/// Action-history load and save both refuse a root that stopped being ours.
///
/// They fail for different reasons: the load would otherwise hand back another
/// repository's undo stack, and the save would write this one's into it.
#[test]
fn action_history_access_refuses_a_root_that_stopped_being_ours() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");
    let ctx = repo.ctx();
    jj_utils::ensure_ji_dir(jj_utils::JiDir::Repo(&ctx)).expect("the .ji directory");

    // Happy path first.
    let history = ji::action_history::ActionHistory::load(&ctx).expect("the intact root loads");
    history.save(&ctx).expect("and saves");

    std::fs::rename(repo.root().join(".jj"), repo.root().join(".jj-moved"))
        .expect("move the repository metadata aside");

    assert!(
        ji::action_history::ActionHistory::load(&ctx).is_err(),
        "an undo stack read from a repository we cannot prove would offer the \
         user an undo of work that is not theirs"
    );
    assert!(
        history.save(&ctx).is_err(),
        "and this repository's stack must not be written into that one"
    );
}
