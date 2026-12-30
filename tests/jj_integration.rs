//! Integration tests for jj.rs functions.
//!
//! These tests create real jj repos in temp directories and verify that
//! workspace operations behave correctly. They require `jj` and `git`
//! to be installed.

use std::path::{Path, PathBuf};

mod common;
use common::{
    BreakMode, DANGLING_POINTER, TestRepo, add_ws, break_ws_link, make_stale, op_head,
    protection_setup, without_backtrace, ws_revisions,
};

// ---------------------------------------------------------------------------
// Original regression tests
// ---------------------------------------------------------------------------

#[test]
fn workspace_revisions_returns_only_unique_revisions() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "commit A");
    repo.jj_new("commit B");
    repo.commit_file("b.txt", "b", "commit B");
    repo.jj_new("commit C");
    repo.commit_file("c.txt", "c", "commit C");

    let ws_path = repo.tmp().join("ws-feature");
    repo.jj_at(
        repo.root(),
        &[
            "workspace",
            "add",
            &ws_path.to_string_lossy(),
            "--revision",
            "@",
            "-m",
            "ws start",
        ],
    );
    repo.jj_at(&ws_path, &["new", "-m", "ws commit 1"]);
    std::fs::write(ws_path.join("ws1.txt"), "ws1").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "ws commit 1"]);
    repo.jj_at(&ws_path, &["new", "-m", "ws commit 2"]);
    std::fs::write(ws_path.join("ws2.txt"), "ws2").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "ws commit 2"]);

    repo.jj_at(repo.root(), &["new", "-m", "post-fork default commit"]);
    std::fs::write(repo.root().join("d.txt"), "d").unwrap();
    repo.jj_at(repo.root(), &["describe", "-m", "post-fork default commit"]);

    let ws_head = repo.change_id("ws-feature@");
    let default_id = repo.change_id("default@");
    let revs = ws_revisions(&repo, &ws_head, &default_id);

    assert_eq!(
        revs.len(),
        3,
        "expected 3 workspace-only revisions, got {}: {:?}",
        revs.len(),
        revs
    );
}

#[test]
fn workspace_root_returns_default_not_current() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");

    let ws_path = repo.tmp().join("ws-other");
    repo.jj_at(
        repo.root(),
        &[
            "workspace",
            "add",
            &ws_path.to_string_lossy(),
            "--revision",
            "@",
            "-m",
            "other ws",
        ],
    );

    let root = PathBuf::from(repo.jj_at(&ws_path, &["workspace", "root", "--name", "default"]));

    assert_eq!(
        root,
        repo.root()
            .canonicalize()
            .unwrap_or_else(|_| repo.root().to_path_buf()),
    );
    assert_ne!(
        root,
        ws_path.canonicalize().unwrap_or_else(|_| ws_path.clone())
    );
}

#[test]
fn workspace_revisions_with_deep_shared_history() {
    let repo = TestRepo::new();
    for i in 0..20 {
        repo.commit_file(
            &format!("file{i}.txt"),
            &format!("c{i}"),
            &format!("shared {i}"),
        );
        if i < 19 {
            repo.jj_new(&format!("wip {}", i + 1));
        }
    }

    let ws_path = repo.tmp().join("ws-deep");
    repo.jj_at(
        repo.root(),
        &[
            "workspace",
            "add",
            &ws_path.to_string_lossy(),
            "--revision",
            "@",
            "-m",
            "deep ws",
        ],
    );
    repo.jj_at(&ws_path, &["new", "-m", "ws deep 1"]);
    std::fs::write(ws_path.join("d1.txt"), "d1").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "ws deep 1"]);
    repo.jj_at(&ws_path, &["new", "-m", "ws deep 2"]);
    std::fs::write(ws_path.join("d2.txt"), "d2").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "ws deep 2"]);

    let ws_head = repo.change_id("ws-deep@");
    let default_id = repo.change_id("default@");
    let revs = ws_revisions(&repo, &ws_head, &default_id);

    assert_eq!(revs.len(), 3, "expected 3, got {}: {:?}", revs.len(), revs);
}

#[test]
fn forget_then_rebase_works() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    repo.jj_new("default wip");
    let default_head = repo.change_id("@");

    let ws_path = repo.tmp().join("ws-rebase");
    repo.jj_at(
        repo.root(),
        &[
            "workspace",
            "add",
            &ws_path.to_string_lossy(),
            "--revision",
            &default_head,
            "-m",
            "ws to rebase",
        ],
    );
    repo.jj_at(&ws_path, &["new", "-m", "ws work"]);
    std::fs::write(ws_path.join("work.txt"), "work").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "ws work"]);

    repo.jj_at(repo.root(), &["new", "-m", "post-fork"]);
    std::fs::write(repo.root().join("post.txt"), "post").unwrap();
    repo.jj_at(repo.root(), &["describe", "-m", "post-fork"]);

    let new_default_head = repo.change_id("default@");
    let ws_revs = ws_revisions(&repo, &repo.change_id("ws-rebase@"), &new_default_head);
    let root_rev = ws_revs.last().unwrap();

    repo.jj_r(repo.root(), &["workspace", "forget", "ws-rebase"]);
    repo.jj_r(
        repo.root(),
        &["rebase", "-s", root_rev, "-d", &new_default_head],
    );

    let parent = repo.change_id(&format!("{root_rev}-"));
    assert_eq!(parent, new_default_head);
}

#[test]
fn closing_one_workspace_doesnt_affect_another() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let default_head = repo.change_id("@");

    let ws_a = repo.tmp().join("ws-a");
    let ws_b = repo.tmp().join("ws-b");
    repo.jj_at(
        repo.root(),
        &[
            "workspace",
            "add",
            &ws_a.to_string_lossy(),
            "--revision",
            &default_head,
            "-m",
            "ws-a start",
        ],
    );
    repo.jj_at(
        repo.root(),
        &[
            "workspace",
            "add",
            &ws_b.to_string_lossy(),
            "--revision",
            &default_head,
            "-m",
            "ws-b start",
        ],
    );

    repo.jj_at(&ws_a, &["new", "-m", "a work"]);
    std::fs::write(ws_a.join("a.txt"), "a-work").unwrap();
    repo.jj_at(&ws_a, &["describe", "-m", "a work"]);

    repo.jj_at(&ws_b, &["new", "-m", "b work"]);
    std::fs::write(ws_b.join("b.txt"), "b-work").unwrap();
    repo.jj_at(&ws_b, &["describe", "-m", "b work"]);

    let default_id = repo.change_id("default@");
    let ws_a_revs = ws_revisions(&repo, &repo.change_id("ws-a@"), &default_id);

    repo.jj_r(repo.root(), &["workspace", "forget", "ws-a"]);
    let mut args = vec!["abandon"];
    let refs: Vec<&str> = ws_a_revs.iter().map(String::as_str).collect();
    args.extend(&refs);
    repo.jj_r(repo.root(), &args);

    let ws_b_revs = ws_revisions(&repo, &repo.change_id("ws-b@"), &default_id);
    assert_eq!(
        ws_b_revs.len(),
        2,
        "ws-b should still have 2 revisions, got {ws_b_revs:?}"
    );
}

// ---------------------------------------------------------------------------
// Triangle merge scenario: the full close workflow test
//
// Graph:
//   main:  M0 -> M1 (default @)
//   z:     branches from M0, has 3 parallel revisions (p1, p2, p3) merged into z@
//   a:     branches from p1, has 2 commits
//   b:     branches from p2, has 3 commits
//   c:     branches from p3, has 1 commit
//
// Close operations:
//   a: rebase (keep all revisions, move onto default @)
//   b: squash + rebase (collapse to 1, move onto default @)
//   c: abandon (discard all work)
// ---------------------------------------------------------------------------

/// Build the full triangle merge scenario and test all three close workflows.
#[test]
fn triangle_merge_close_workflows() {
    let repo = TestRepo::new();
    let wsdir = repo.tmp().join("ws");
    std::fs::create_dir_all(&wsdir).unwrap();

    // --- Build main history ---
    repo.commit_file("base.txt", "base", "M0: initial");
    repo.jj_new("M1");
    repo.commit_file("main.txt", "main", "M1: main work");
    let m0 = repo.change_id("@-");

    // --- Create workspace z branching from M0 ---
    let z_path = wsdir.join("z");
    repo.jj_r(
        repo.root(),
        &[
            "workspace",
            "add",
            &z_path.to_string_lossy(),
            "--revision",
            &m0,
            "-m",
            "z: workspace",
        ],
    );

    // In z, create 3 parallel revisions off of z's initial commit.
    // All operations use -R to avoid stale working copy issues.
    let z_base = repo.change_id("z@");

    // p1: branch from z_base
    repo.jj_r(repo.root(), &["new", &z_base, "-m", "p1: feature alpha"]);
    let p1 = repo.change_id("@");
    // Edit from z workspace to write files there
    repo.jj_r(repo.root(), &["edit", &p1, "--ignore-working-copy"]);

    // p2: branch from z_base
    repo.jj_r(repo.root(), &["new", &z_base, "-m", "p2: feature beta"]);
    let p2 = repo.change_id("@");

    // p3: branch from z_base
    repo.jj_r(repo.root(), &["new", &z_base, "-m", "p3: feature gamma"]);
    let p3 = repo.change_id("@");

    // Merge p1, p2, p3 into z's head (edit z workspace to the merge)
    repo.jj_at(&z_path, &["workspace", "update-stale"]);
    repo.jj_at(&z_path, &["new", &p1, &p2, &p3, "-m", "z: merge p1+p2+p3"]);

    // --- Create workspaces a, b, c branching from the parallel revisions ---

    // Workspace a: branches from p1, gets 2 commits
    let a_path = wsdir.join("a");
    repo.jj_r(
        repo.root(),
        &[
            "workspace",
            "add",
            &a_path.to_string_lossy(),
            "--revision",
            &p1,
            "-m",
            "a: start",
        ],
    );
    repo.jj_at(&a_path, &["new", "-m", "a: commit 1"]);
    std::fs::write(a_path.join("a1.txt"), "a1").unwrap();
    repo.jj_at(&a_path, &["describe", "-m", "a: commit 1"]);
    repo.jj_at(&a_path, &["new", "-m", "a: commit 2"]);
    std::fs::write(a_path.join("a2.txt"), "a2").unwrap();
    repo.jj_at(&a_path, &["describe", "-m", "a: commit 2"]);

    // Workspace b: branches from p2, gets 3 commits
    let b_path = wsdir.join("b");
    repo.jj_r(
        repo.root(),
        &[
            "workspace",
            "add",
            &b_path.to_string_lossy(),
            "--revision",
            &p2,
            "-m",
            "b: start",
        ],
    );
    repo.jj_at(&b_path, &["new", "-m", "b: commit 1"]);
    std::fs::write(b_path.join("b1.txt"), "b1").unwrap();
    repo.jj_at(&b_path, &["describe", "-m", "b: commit 1"]);
    repo.jj_at(&b_path, &["new", "-m", "b: commit 2"]);
    std::fs::write(b_path.join("b2.txt"), "b2").unwrap();
    repo.jj_at(&b_path, &["describe", "-m", "b: commit 2"]);
    repo.jj_at(&b_path, &["new", "-m", "b: commit 3"]);
    std::fs::write(b_path.join("b3.txt"), "b3").unwrap();
    repo.jj_at(&b_path, &["describe", "-m", "b: commit 3"]);

    // Workspace c: branches from p3, gets 1 commit
    let c_path = wsdir.join("c");
    repo.jj_r(
        repo.root(),
        &[
            "workspace",
            "add",
            &c_path.to_string_lossy(),
            "--revision",
            &p3,
            "-m",
            "c: start",
        ],
    );
    repo.jj_at(&c_path, &["new", "-m", "c: commit 1"]);
    std::fs::write(c_path.join("c1.txt"), "c1").unwrap();
    repo.jj_at(&c_path, &["describe", "-m", "c: commit 1"]);

    // --- Verify the setup ---
    let default_id = repo.change_id("default@");

    // The revsets include shared ancestors (z_base, p1/p2/p3) that aren't
    // reachable from default. Exact counts depend on the graph structure.
    // What matters: each workspace has revisions, and close operations work.
    let a_revs = ws_revisions(&repo, &repo.change_id("a@"), &default_id);
    assert!(
        !a_revs.is_empty(),
        "a should have unique revisions: {a_revs:?}"
    );

    let b_revs = ws_revisions(&repo, &repo.change_id("b@"), &default_id);
    assert!(
        !b_revs.is_empty(),
        "b should have unique revisions: {b_revs:?}"
    );

    let c_revs = ws_revisions(&repo, &repo.change_id("c@"), &default_id);
    assert!(
        !c_revs.is_empty(),
        "c should have unique revisions: {c_revs:?}"
    );

    // Also verify that z's revisions are separate from a/b/c
    let z_revs = ws_revisions(&repo, &repo.change_id("z@"), &default_id);
    // z has: z_base, p1, p2, p3, merge = 5 revisions
    // But a/b/c also branch from p1/p2/p3 — the revset should still correctly
    // scope z's unique revisions as those reachable from z@ but not from default@
    assert!(
        !z_revs.is_empty(),
        "z should have unique revisions: {z_revs:?}"
    );

    // ====================================================================
    // CLOSE A: rebase (keep all revisions, move onto default @)
    // ====================================================================
    let a_root = a_revs.last().unwrap().clone();
    let default_head = repo.change_id("default@");

    // Forget first, then rebase
    repo.jj_r(repo.root(), &["workspace", "forget", "a"]);
    repo.jj_r(repo.root(), &["rebase", "-s", &a_root, "-d", &default_head]);

    // Verify: a's revisions are now descendants of default head
    let a_parent = repo.change_id(&format!("{a_root}-"));
    assert_eq!(
        a_parent, default_head,
        "after rebase, a's root parent should be default head"
    );
    // All 3 revisions should still exist
    assert!(
        repo.rev_exists(&a_revs[0]),
        "a's head should still exist after rebase"
    );
    assert!(
        repo.rev_exists(&a_revs[1]),
        "a's middle commit should still exist after rebase"
    );
    assert!(
        repo.rev_exists(&a_revs[2]),
        "a's root should still exist after rebase"
    );
    // Directory can be removed
    std::fs::remove_dir_all(&a_path).unwrap();

    // ====================================================================
    // CLOSE B: squash + rebase (collapse to 1 revision, move onto default @)
    // ====================================================================
    let default_head = repo.change_id("default@");

    // Forget first
    repo.jj_r(repo.root(), &["workspace", "forget", "b"]);

    // Squash from head toward root (newest first, skip the last which is the root)
    for rev in &b_revs[..b_revs.len().saturating_sub(1)] {
        repo.jj_r(repo.root(), &["squash", "-r", rev, "-u"]);
    }
    let b_root = b_revs.last().unwrap();

    // Rebase the remaining single revision
    repo.jj_r(repo.root(), &["rebase", "-s", b_root, "-d", &default_head]);

    // Verify: b's root is now a child of default head
    let b_parent = repo.change_id(&format!("{b_root}-"));
    assert_eq!(
        b_parent, default_head,
        "after squash+rebase, b's root parent should be default head"
    );
    // The squashed revisions (b_revs[0], [1], [2]) should be abandoned/gone
    // Only b_root should remain (with all content squashed into it)
    assert!(
        repo.rev_exists(b_root),
        "b's root (squash target) should exist"
    );
    // Directory can be removed
    std::fs::remove_dir_all(&b_path).unwrap();

    // ====================================================================
    // CLOSE C: abandon (discard all work)
    // ====================================================================

    // Forget first
    repo.jj_r(repo.root(), &["workspace", "forget", "c"]);

    // Abandon all of c's revisions
    let mut abandon_args = vec!["abandon"];
    let c_refs: Vec<&str> = c_revs.iter().map(String::as_str).collect();
    abandon_args.extend(&c_refs);
    repo.jj_r(repo.root(), &abandon_args);

    // Verify: c's revisions should be hidden (abandoned)
    for rev in &c_revs {
        assert!(
            !repo.rev_exists(rev),
            "c's revision {rev} should be abandoned/hidden"
        );
    }
    // Directory can be removed
    std::fs::remove_dir_all(&c_path).unwrap();

    // ====================================================================
    // Verify z is completely unaffected by all the close operations
    // ====================================================================
    // z@ should still resolve (workspace not accidentally forgotten)
    assert!(
        repo.rev_exists("z@"),
        "z workspace should still exist after closing a/b/c"
    );
}

// ---------------------------------------------------------------------------
// Merge detection and squash safety
// ---------------------------------------------------------------------------

#[test]
fn squash_fails_on_merge_revision() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");

    // Create two branches
    repo.jj_at(repo.root(), &["new", "-m", "branch-a"]);
    std::fs::write(repo.root().join("b.txt"), "b").unwrap();
    let branch_a = repo.jj_query(repo.root(), "@", "change_id");

    repo.jj_at(repo.root(), &["new", "@--", "-m", "branch-b"]);
    std::fs::write(repo.root().join("c.txt"), "c").unwrap();
    let branch_b = repo.jj_query(repo.root(), "@", "change_id");

    // Merge: create a revision with two parents
    repo.jj_at(repo.root(), &["new", &branch_a, &branch_b, "-m", "merge"]);
    let merge_id = repo.jj_query(repo.root(), "@", "change_id");

    // Verify: jj squash -r <merge> -u should fail because it's a merge
    // Non-asserting: the failure is the property under test.
    let output = repo.env.jj_output(
        repo.root(),
        &[
            "--repository",
            &repo.root().to_string_lossy(),
            "squash",
            "-r",
            &merge_id,
            "-u",
        ],
    );
    assert!(
        !output.status.success(),
        "jj squash -r should fail on a merge revision"
    );

    // Verify: parents.len() template detects the merge
    let parent_count = repo.jj_query(repo.root(), &merge_id, "parents.len()");
    assert_eq!(
        parent_count.trim(),
        "2",
        "merge revision should have 2 parents"
    );
}

#[test]
fn squash_all_but_root_collapses_linear_chain() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    repo.jj_new("default wip");
    let default_head = repo.jj_query(repo.root(), "@", "change_id");

    // Create workspace with 3 linear commits
    let ws_path = repo.tmp().join("ws-squash");
    repo.jj_at(
        repo.root(),
        &[
            "workspace",
            "add",
            &ws_path.to_string_lossy(),
            "--revision",
            &default_head,
            "-m",
            "ws root",
        ],
    );
    repo.jj_at(&ws_path, &["new", "-m", "ws mid"]);
    std::fs::write(ws_path.join("mid.txt"), "mid").unwrap();
    repo.jj_at(&ws_path, &["new", "-m", "ws head"]);
    std::fs::write(ws_path.join("head.txt"), "head").unwrap();

    let ws_name = "ws-squash";
    let ws_id = repo.jj_query(repo.root(), &format!("{ws_name}@"), "change_id");

    let revs = ws_revisions(&repo, &ws_id, &default_head);
    assert_eq!(revs.len(), 3, "workspace should have 3 unique revisions");

    // Forget workspace, then squash all but root (same sequence as execute_close_inline)
    repo.jj_r(repo.root(), &["workspace", "forget", ws_name]);

    // Squash head-to-root (all but last)
    for rev in &revs[..revs.len() - 1] {
        repo.jj_r(repo.root(), &["squash", "-r", rev, "-u"]);
    }

    // Root should still exist and contain all files
    let root = revs.last().unwrap();
    assert!(
        repo.rev_exists(root),
        "root revision should still exist after squash"
    );
    // Intermediates should be abandoned
    for rev in &revs[..revs.len() - 1] {
        assert!(
            !repo.rev_exists(rev),
            "intermediate revision {rev} should be abandoned after squash"
        );
    }
}

// ---------------------------------------------------------------------------
// Freshness gates: conditional snapshot, check_freshness,
// validate_head_info, abandon-set verification (plan: happy-mapping-hinton)
// ---------------------------------------------------------------------------

use ji::commands::types::{BookmarkAction, CloseMethod, SyncMode, SyncModeInfo, TransferMethod};
use ji::{commands, jujutsu};

#[test]
fn detach_moves_singular_bookmark_and_abandons_trivial_tip() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let recovery = repo.tmp().join("recovery");
    repo.jj_r(
        repo.root(),
        &[
            "workspace",
            "add",
            &recovery.to_string_lossy(),
            "--name",
            "recovery",
            "--revision",
            &base,
            "--message",
            "rec",
        ],
    );
    let trivial_tip = repo.change_id("recovery@");
    repo.jj_r(
        repo.root(),
        &[
            "bookmark",
            "create",
            "--revision",
            "recovery@",
            "--",
            "recovery",
        ],
    );

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "recovery",
        source_path: &recovery,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: &base,
        method: CloseMethod::Detach,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: vec!["recovery".into()],
        revisions: &[],
        workspace_path_template: "{{ bookmark }}",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let result = commands::close::close(&params).expect("detach should succeed");

    assert!(result.post_errors.is_empty(), "{:?}", result.post_errors);
    assert_eq!(repo.change_id("recovery"), base);
    assert!(
        !repo.rev_exists(&trivial_tip),
        "unreferenced trivial workspace tip should be abandoned"
    );
    assert!(
        !repo
            .registered_workspaces(repo.root())
            .contains(&"recovery".to_string()),
        "workspace should be forgotten"
    );
}

#[test]
fn detach_abandons_stacked_unreferenced_trivial_tips() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let recovery = repo.tmp().join("recovery");
    repo.jj_r(
        repo.root(),
        &[
            "workspace",
            "add",
            &recovery.to_string_lossy(),
            "--name",
            "recovery",
            "--revision",
            &base,
            "--message",
            "rec",
        ],
    );
    let lower_tip = repo.change_id("recovery@");
    repo.jj_at(&recovery, &["new", "--message", "wip"]);
    let upper_tip = repo.change_id("recovery@");
    repo.jj_r(
        repo.root(),
        &[
            "bookmark",
            "create",
            "--revision",
            "recovery@",
            "--",
            "recovery",
        ],
    );

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "recovery",
        source_path: &recovery,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: &base,
        method: CloseMethod::Detach,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: vec!["recovery".into()],
        revisions: &[],
        workspace_path_template: "{{ bookmark }}",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let result = commands::close::close(&params).expect("detach should succeed");

    assert!(result.post_errors.is_empty(), "{:?}", result.post_errors);
    assert_eq!(repo.change_id("recovery"), base);
    assert!(!repo.rev_exists(&upper_tip));
    assert!(!repo.rev_exists(&lower_tip));
}

#[test]
fn detach_preserves_trivial_tip_pinned_by_no_action_bookmark() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let recovery = repo.tmp().join("recovery");
    repo.jj_r(
        repo.root(),
        &[
            "workspace",
            "add",
            &recovery.to_string_lossy(),
            "--name",
            "recovery",
            "--revision",
            &base,
            "--message",
            "rec",
        ],
    );
    let trivial_tip = repo.change_id("recovery@");
    for bookmark in ["recovery", "keep"] {
        repo.jj_r(
            repo.root(),
            &[
                "bookmark",
                "create",
                "--revision",
                "recovery@",
                "--",
                bookmark,
            ],
        );
    }

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "recovery",
        source_path: &recovery,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: &base,
        method: CloseMethod::Detach,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: vec!["recovery".into(), "keep".into()],
        revisions: &[],
        workspace_path_template: "{{ bookmark }}",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let result = commands::close::close(&params).expect("detach should succeed");

    assert!(result.post_errors.is_empty(), "{:?}", result.post_errors);
    assert_eq!(repo.change_id("recovery"), base);
    assert_eq!(repo.change_id("keep"), trivial_tip);
    assert!(repo.rev_exists(&trivial_tip));
}

/// A stale ancestor marker must not lock ji out of a repository jj is happy
/// with.
///
/// jj leaves one behind whenever a head removal does not complete
/// (`remove_op_head` swallows `NotFound`, its comment saying "we'll probably end
/// up with two current heads. We'll detect that next time we load the view")
/// and heals it on its next command. A ji that refused on two markers before
/// asking jj would never reach the call that heals them, so an interrupted jj
/// would lock ji out until the user ran jj by hand.
#[test]
fn a_stale_ancestor_marker_resolves_instead_of_refusing() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");

    let heads_dir = repo.root().join(".jj/repo/op_heads/heads");
    let stale = op_head(&repo);
    let stale = stale.single().expect("one head to start from").to_string();

    // Move the head, then put the parent's marker back exactly as a failed
    // removal would leave it.
    repo.commit_file("b.txt", "b", "second");
    std::fs::write(heads_dir.join(&stale), b"").unwrap();
    assert!(
        op_head(&repo).is_divergent(),
        "the fixture must present two markers, or this proves nothing"
    );

    // The directory alone cannot tell this from real divergence, so ji asks jj.
    let resolved = jujutsu::require_single_op_head(&repo.ctx())
        .expect("a stale ancestor marker must resolve, not refuse");
    assert_ne!(
        resolved.as_str(),
        stale,
        "the resolution must be the live head, not the marker jj eliminated"
    );

    // Asking jj healed it; nothing else would have removed that marker.
    let after = op_head(&repo);
    assert_eq!(
        after.single().map(ji::jujutsu::OpHeadId::as_str),
        Some(resolved.as_str()),
        "resolving must leave one marker behind: {after:?}"
    );
}

/// Genuine divergence resolves too, not just a stale ancestor marker.
///
/// A resolver that passed `--at-op=@` would fail here: an explicit `@` goes
/// through `resolve_op_for_load`, whose callback is `Err(MultipleOperations)`
/// (jj 0.48.0, `lib/src/op_walk.rs:87-105`). Ancestors would still heal,
/// because `resolve_op_heads` eliminates those before reaching the callback
/// (jj 0.48.0, `core/src/op_heads_store.rs:141-169`), so only a sibling head
/// separates the two.
#[test]
fn genuinely_divergent_heads_resolve_rather_than_refusing() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let ctx = repo.ctx();

    let base = op_head(&repo)
        .single()
        .expect("one head to fork from")
        .to_string();
    repo.jj_at(repo.root(), &["describe", "-m", "child A"]);
    // A *sibling*: mutating at `base` gives the new operation `base` as its
    // parent, so neither head is an ancestor of the other.
    repo.jj_at(
        repo.root(),
        &["--at-operation", &base, "describe", "-m", "child B"],
    );
    let heads = op_head(&repo);
    assert!(
        heads.is_divergent(),
        "the fixture must actually diverge: {heads:?}"
    );

    let resolved =
        jujutsu::require_single_op_head(&ctx).expect("genuine divergence must resolve, not refuse");
    let after = op_head(&repo);
    assert_eq!(
        after.single().map(ji::jujutsu::OpHeadId::as_str),
        Some(resolved.as_str()),
        "resolving must leave exactly the head jj chose: {after:?}"
    );
}

/// Markers naming operations that do not exist must fail closed even though ji
/// asks jj to resolve them, and the error names how many were found.
#[test]
fn markers_jj_cannot_resolve_fail_closed() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let heads_dir = repo.root().join(".jj/repo/op_heads/heads");
    // Anchor before breaking the store: anchoring itself loads the repository,
    // so leaving it until afterwards would fail there instead of where this
    // test is looking.
    let ctx = repo.ctx();

    // The real markers, captured *before* the synthetic ones are written, so
    // cleanup removes exactly the synthetic names. Filtering by a leading `a`
    // or `b` instead would also catch the real head one run in eight, since an
    // operation id is a hex digest.
    let real: Vec<_> = std::fs::read_dir(&heads_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();

    // Two markers naming operations with no object behind them. jj cannot read
    // them, so there is no resolution to adopt.
    for fill in ['a', 'b'] {
        let name: String = std::iter::repeat_n(fill, 128).collect();
        std::fs::write(heads_dir.join(name), b"").unwrap();
    }
    for name in real {
        std::fs::remove_file(heads_dir.join(name)).unwrap();
    }

    let err = format!("{:#}", jujutsu::require_single_op_head(&ctx).unwrap_err());
    assert!(
        err.contains("2 operation head markers") && err.contains("could not resolve"),
        "an unresolvable marker set must be reported as such, naming how many: {err}"
    );
}

/// A clean working copy, including an mtime-only touch, creates no operation;
/// adding a file or changing only its content moves the head and folds the edit.
#[test]
fn snapshot_ws_is_conditional() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");

    let default = repo.assessed_default();
    let h0 = op_head(&repo);
    let op_ids = || {
        jujutsu::op_log(&repo.ctx(), 5)
            .unwrap()
            .into_iter()
            .map(|operation| operation.id)
            .collect::<Vec<_>>()
    };
    let log0 = op_ids();
    jujutsu::snapshot_ws(&repo.ctx(), &default).unwrap();
    assert_eq!(op_head(&repo), h0, "clean WC: op head untouched");
    assert_eq!(op_ids(), log0, "clean WC: visible op log unchanged");

    // mtime-only change: still no operation.
    let f = std::fs::File::options()
        .write(true)
        .open(repo.root().join("a.txt"))
        .unwrap();
    f.set_modified(std::time::SystemTime::now()).unwrap();
    drop(f);
    jujutsu::snapshot_ws(&repo.ctx(), &default).unwrap();
    assert_eq!(op_head(&repo), h0, "mtime-only touch: op head untouched");
    assert_eq!(op_ids(), log0, "mtime-only touch: visible op log unchanged");

    std::fs::write(repo.root().join("b.txt"), "pending").unwrap();
    jujutsu::workspace_head_commit_id(&repo.ctx(), &default).unwrap();
    assert_eq!(op_head(&repo), h0, "recorded-state read must not snapshot");
    assert_eq!(
        op_ids(),
        log0,
        "recorded-state read must not change the log"
    );
    jujutsu::snapshot_ws(&repo.ctx(), &default).unwrap();
    assert_ne!(op_head(&repo), h0, "dirty WC: op head moved");
    // The edit is folded into @.
    let shown = repo.jj_at(repo.root(), &["file", "show", "-r", "@", "b.txt"]);
    assert_eq!(shown, "pending");

    let h1 = op_head(&repo);
    std::fs::write(repo.root().join("b.txt"), "content-only edit").unwrap();
    jujutsu::snapshot_ws(&repo.ctx(), &default).unwrap();
    assert_ne!(op_head(&repo), h1, "content-only edit: op head moved");
    let shown = repo.jj_at(repo.root(), &["file", "show", "-r", "@", "b.txt"]);
    assert_eq!(shown, "content-only edit");
}

/// `snapshot_ws` FAILS on a jj-stale working copy — the premise of both
/// `workspace_forget`'s contract and the protection phase's stale-skip
/// classifier (`commands::prepare_execution_freshness`).
#[test]
fn snapshot_ws_fails_on_stale_workspace() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let feat = add_ws(&repo, "feat", &m0);

    make_stale(&repo, "feat", "extra.txt");
    let feat_ws = repo.assessed("feat", &feat);
    assert!(
        jujutsu::is_workspace_stale(&repo.ctx(), &feat_ws).unwrap() == jujutsu::StaleProbe::Stale,
        "setup: feat is stale"
    );
    assert!(
        jujutsu::snapshot_ws(&repo.ctx(), &feat_ws).is_err(),
        "snapshot of a stale WC must fail"
    );
}

fn ancestor_and_child() -> (TestRepo, PathBuf) {
    let repo = TestRepo::new();
    repo.jj(&["commit", "--message", "base"]);
    let child = repo.tmp().join("child");
    repo.jj(&[
        "workspace",
        "add",
        "--no-colocate",
        "--revision",
        "@",
        child.to_str().unwrap(),
    ]);
    std::fs::write(child.join("work.txt"), "child work").unwrap();
    repo.jj_at(&child, &["commit", "--message", "child work"]);
    (repo, child)
}

#[test]
fn syncing_a_workspace_with_itself_is_already_in_sync() {
    let repo = TestRepo::new();
    let out = repo.ji().args(["sync", "default"]).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("(ji)::sync already in sync"), "{err}");
}

#[test]
fn a_close_whose_source_descends_from_a_dirty_target_refuses_with_guidance() {
    let (repo, child) = ancestor_and_child();
    std::fs::write(repo.root().join("pending.txt"), "ancestor edit").unwrap();
    let close = || {
        repo.ji()
            .current_dir(&child)
            .args(["close", "--method", "merge", "default"])
            .output()
            .unwrap()
    };
    let out = close();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("workspace child") && err.contains("is stale"),
        "{err}"
    );
    assert!(
        err.contains("jj workspace update-stale"),
        "missing repair: {err}"
    );
    assert!(err.contains(child.to_str().unwrap()), "missing path: {err}");
    let message = without_backtrace(&err);
    assert!(
        !message.contains("ancestor") && !message.contains("made it stale"),
        "the refusal must not attribute a cause: {err}"
    );
    assert!(
        repo.jj(&[
            "--ignore-working-copy",
            "workspace",
            "list",
            "--template",
            "name ++ \"\\n\""
        ])
        .lines()
        .any(|name| name == "child")
    );
    assert_eq!(
        repo.jj(&[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "--revision",
            "merges()",
            "--template",
            "commit_id"
        ]),
        "",
        "the refusal must precede the merge"
    );

    // Retrying alone cannot repair the stale descendant.
    let retry = close();
    let err = String::from_utf8_lossy(&retry.stderr);
    assert_eq!(retry.status.code(), Some(1), "{err}");
    assert!(err.contains("jj workspace update-stale"), "{err}");
    assert!(
        !without_backtrace(&err).contains("ancestor"),
        "the refusal must not attribute a cause: {err}"
    );
    repo.jj_at(&child, &["workspace", "update-stale"]);
    let retry = close();
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert!(
        !repo
            .jj(&[
                "--ignore-working-copy",
                "workspace",
                "list",
                "--template",
                "name ++ \"\\n\""
            ])
            .lines()
            .any(|name| name == "child")
    );
}

#[test]
fn the_entry_snapshot_captures_a_descendant_before_its_ancestor() {
    let (repo, child) = ancestor_and_child();
    std::fs::write(repo.root().join("ancestor.txt"), "ancestor pending").unwrap();
    std::fs::write(child.join("descendant.txt"), "descendant pending").unwrap();
    // Source is default, target is child: the descendant is second in the
    // caller's required list. All verification reads ignore the working copy.
    let out = repo.ji().args(["sync", "child"]).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    let shown = repo.env.jj_output(
        &child,
        &[
            "--ignore-working-copy",
            "file",
            "show",
            "--revision",
            "@",
            "descendant.txt",
        ],
    );
    assert!(
        shown.status.success(),
        "pending descendant edit was not captured: {}",
        String::from_utf8_lossy(&shown.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&shown.stdout).trim(),
        "descendant pending"
    );
    assert!(
        err.contains("workspace child") && err.contains("jj workspace update-stale"),
        "{err}"
    );
}

#[test]
fn a_stale_involved_workspace_without_an_established_cause_names_no_ancestor() {
    let (repo, child) = ancestor_and_child();
    make_stale(&repo, "child", "external.txt");
    let before = op_head(&repo);
    let out = repo
        .ji()
        .current_dir(&child)
        .args(["close", "--method", "merge", "default"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("workspace child") && err.contains("is stale"),
        "{err}"
    );
    assert!(
        err.contains("jj workspace update-stale"),
        "missing repair: {err}"
    );
    assert!(err.contains(child.to_str().unwrap()), "missing path: {err}");
    let message = without_backtrace(&err);
    assert!(
        !message.contains("ancestor") && !message.contains("default"),
        "unestablished cause: {err}"
    );
    assert_eq!(
        op_head(&repo),
        before,
        "the refusal must not repair the workspace"
    );
    let refusal = commands::snapshot_workspaces(
        &repo.ctx(),
        &[("child", jujutsu::WorkspaceRoot::Resolved(&child))],
    )
    .unwrap_err();
    assert!(
        refusal
            .downcast_ref::<commands::StaleInvolvedWorkspace>()
            .is_some(),
        "{refusal:#}"
    );
}

/// Regression for the motivating incident: un-snapshotted edits in the
/// target workspace must not end up stranded on an orphaned non-empty
/// `(ji::…)` placeholder head when syncing.
#[test]
fn sync_entry_snapshot_prevents_orphaned_placeholder() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");

    // feat: ahead of default by one real commit.
    let feat = add_ws(&repo, "feat", &m0);
    repo.jj_at(&feat, &["new", "-m", "F1"]);
    std::fs::write(feat.join("feat.txt"), "feat-work").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "F1: feature work"]);

    // default @: an empty ji placeholder (the incident's resting state)…
    repo.jj_at(
        repo.root(),
        &[
            "new",
            &m0,
            "-m",
            "(ji::fast-forward) default@ to feat@deadbeef",
        ],
    );
    // …with a pending on-disk edit that nothing has snapshotted yet.
    std::fs::write(repo.root().join("stray.txt"), "reflow").unwrap();

    // CLI entry path: conditional snapshot, then sync.
    commands::snapshot_workspaces(
        &ctx,
        &[
            ("feat", jujutsu::WorkspaceRoot::Resolved(&feat)),
            ("default", jujutsu::WorkspaceRoot::Resolved(repo.root())),
        ],
    )
    .expect("entry snapshot");
    let outcome = commands::sync::sync(&commands::sync::SyncParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    })
    .expect("sync must succeed");
    match outcome {
        ji::operations::SyncOutcome::Done {
            warnings,
            post_errors,
            merge_id: _,
        } => {
            assert!(warnings.is_empty(), "sync must not warn (got {warnings:?})");
            assert!(
                post_errors.is_empty(),
                "sync must not report post-operation errors (got {post_errors:?})"
            );
        }
        ji::operations::SyncOutcome::AlreadyInSync { .. } => {
            panic!("workspaces were not in sync")
        }
    }

    // The stray edit must be reachable from default@…
    let shown = repo.jj_at(
        repo.root(),
        &["file", "show", "-r", "default@", "stray.txt"],
    );
    assert_eq!(
        shown, "reflow",
        "pending edit must ride along into default@"
    );
    // …and no anonymous non-empty ji-placeholder head may remain.
    assert!(
        !repo.rev_exists(r#"heads(all()) & description(glob:"(ji::*") ~ empty()"#),
        "no orphaned non-empty (ji::…) head may exist after sync"
    );
}

/// `check_freshness`: Unchanged / Equivalent (sync) / Changed / strict-Changed.
#[test]
fn check_freshness_variants() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let feat = add_ws(&repo, "feat", &m0);
    repo.jj_at(&feat, &["new", "-m", "F1"]);
    std::fs::write(feat.join("feat.txt"), "feat-work").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "F1: feature work"]);
    // default @: empty trivial head on M0 (undescribed) so a folded edit
    // flips its effective head.
    repo.jj_at(repo.root(), &["new", &m0]);

    let required: [(&str, jujutsu::WorkspaceRoot<'_>); 2] = [
        ("feat", jujutsu::WorkspaceRoot::Resolved(&feat)),
        ("default", jujutsu::WorkspaceRoot::Resolved(repo.root())),
    ];

    // Unchanged: no activity since detection.
    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    assert!(matches!(
        commands::check_freshness(&ctx, &info, "feat", "default", &required, true, None).unwrap(),
        commands::Freshness::Unchanged
    ));

    // Equivalent (sync flavor): an unrelated third workspace's snapshot moves
    // the op head without touching the plan.
    let side = add_ws(&repo, "side", &m0);
    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    std::fs::write(side.join("side.txt"), "side-edit").unwrap();
    jujutsu::snapshot_ws(&repo.ctx(), &repo.assessed("side", &side)).unwrap();
    match commands::check_freshness(&ctx, &info, "feat", "default", &required, true, None).unwrap()
    {
        commands::Freshness::Equivalent(fresh) => {
            assert!(commands::plan_equivalent(&info, &fresh));
            assert_ne!(
                fresh.op_head, info.op_head,
                "fresh info carries new op head"
            );
        }
        _ => panic!("unrelated movement with identical plan must be Equivalent"),
    }

    // Strict flavor: the same unrelated movement is Changed.
    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    std::fs::write(side.join("side2.txt"), "side-edit-2").unwrap();
    jujutsu::snapshot_ws(&repo.ctx(), &repo.assessed("side", &side)).unwrap();
    assert!(matches!(
        commands::check_freshness(&ctx, &info, "feat", "default", &required, false, None).unwrap(),
        commands::Freshness::Changed
    ));

    // Changed (sync flavor): a pending edit in the TARGET flips its trivial
    // head to non-empty — the gate's own snapshot folds it, the plan differs.
    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    assert!(info.tgt_trivial_id.is_some(), "setup: default @ is trivial");
    std::fs::write(repo.root().join("pending.txt"), "pending").unwrap();
    assert!(matches!(
        commands::check_freshness(&ctx, &info, "feat", "default", &required, true, None).unwrap(),
        commands::Freshness::Changed
    ));

    // Required workspace with a missing path: hard error, no silent skip.
    let ghost = repo.tmp().join("ghost");
    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    assert!(
        commands::check_freshness(
            &ctx,
            &info,
            "feat",
            "default",
            &[("ghost", jujutsu::WorkspaceRoot::Resolved(&ghost))],
            true,
            None,
        )
        .is_err(),
        "missing required path must be an error"
    );
}

/// A distinct syntactically valid operation id, for infos built by hand.
fn op_id(n: u8) -> ji::jujutsu::OpHeadId {
    let hex = format!("{n:x}");
    ji::jujutsu::OpHeadId::parse(&format!("{}{hex}", "0".repeat(128 - hex.len())))
        .expect("a 128-digit lowercase hex id")
}

/// `plan_equivalent`: `op_head` excluded; head/trivial flips detected.
#[test]
fn plan_equivalent_semantics() {
    let base = SyncModeInfo {
        mode: SyncMode::SourceOnly,
        src_effective_head: "s-eff".into(),
        tgt_effective_head: "t-eff".into(),
        src_actual_head: "s-act".into(),
        tgt_actual_head: "t-act".into(),
        src_actual_commit: String::new(),
        tgt_actual_commit: String::new(),
        src_trivial_id: None,
        tgt_trivial_id: Some("t-act".into()),
        src_trivial_ids: Vec::new(),
        tgt_trivial_ids: vec!["t-act".into()],
        lca: "t-eff".into(),
        op_head: op_id(1),
    };

    // op_head differs: still equivalent (it is the trigger, not the plan).
    let mut other = base.clone();
    other.op_head = op_id(2);
    assert!(commands::plan_equivalent(&base, &other));

    // Trivial-id flip (e.g. a description change): not equivalent.
    let mut other = base.clone();
    other.tgt_trivial_id = None;
    assert!(!commands::plan_equivalent(&base, &other));

    // Effective-head flip (placeholder gained content): not equivalent.
    let mut other = base.clone();
    other.tgt_effective_head = "t-act".into();
    assert!(!commands::plan_equivalent(&base, &other));

    // Mode discriminant change: not equivalent.
    let mut other = base.clone();
    other.mode = SyncMode::Diverged;
    assert!(!commands::plan_equivalent(&base, &other));
}

/// `validate_head_info`: lenient (sync) proceeds with fresh lca on equivalent
/// movement and bails on plan change; strict bails on any movement.
#[test]
fn validate_head_info_flavors() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let feat = add_ws(&repo, "feat", &m0);
    repo.jj_at(&feat, &["new", "-m", "F1"]);
    std::fs::write(feat.join("feat.txt"), "feat-work").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "F1: feature work"]);
    let side = add_ws(&repo, "side", &m0);

    // No movement: both flavors pass and return the cached info.
    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    let v =
        commands::validate_head_info(&repo.ctx(), &info, "feat", "default", false, None).unwrap();
    assert_eq!(v.op_head, info.op_head);

    // Unrelated movement: lenient passes with the fresh info (new op head,
    // same lca); strict bails.
    std::fs::write(side.join("side.txt"), "side-edit").unwrap();
    jujutsu::snapshot_ws(&repo.ctx(), &repo.assessed("side", &side)).unwrap();
    let v = commands::validate_head_info(&repo.ctx(), &info, "feat", "default", true, None)
        .expect("lenient must pass on equivalent plan");
    assert_eq!(v.lca, info.lca);
    assert_ne!(v.op_head, info.op_head);
    assert!(
        commands::validate_head_info(&repo.ctx(), &info, "feat", "default", false, None).is_err(),
        "strict must bail on any movement"
    );

    // Plan-changing movement: lenient bails too.
    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    repo.jj_at(&feat, &["new", "-m", "F2"]);
    assert!(
        commands::validate_head_info(&repo.ctx(), &info, "feat", "default", true, None).is_err(),
        "lenient must bail when the plan changed"
    );
}

/// The change ids of `ws`'s chain (`default@..<ws>@`), newest first.
fn chain_ids(repo: &TestRepo, ws: &str) -> Vec<String> {
    let chains = jujutsu::workspace_chains(&repo.ctx()).unwrap();
    let (_, chain) = chains
        .into_iter()
        .find(|(name, _)| name == ws)
        .unwrap_or_else(|| panic!("{ws} is not registered"));
    chain.into_iter().map(|r| r.change_id).collect()
}

/// The set the user confirms comes from `list_workspaces` and the one a close
/// checks it against from `workspace_chains`. They must be the same set, or
/// every abandon would be refused as changed.
#[test]
fn the_frozen_and_live_abandon_sets_agree() {
    #[track_caller]
    fn assert_both(repo: &TestRepo, source: &str, expected: &[String]) {
        let ctx = repo.ctx();
        let ids = |revisions: Vec<jujutsu::RevisionInfo>| -> Vec<String> {
            revisions.into_iter().map(|r| r.change_id).collect()
        };
        let listed = jujutsu::list_workspaces(&ctx).unwrap();
        let frozen = commands::close::abandonable_revisions(
            source,
            listed
                .iter()
                .map(|w| (w.name.as_str(), w.revisions.as_slice())),
        );
        let chains = jujutsu::workspace_chains(&ctx).unwrap();
        let live = commands::close::abandonable_revisions(
            source,
            chains
                .iter()
                .map(|(n, chain)| (n.as_str(), chain.as_slice())),
        );
        assert_eq!(ids(frozen), expected, "{source}: list_workspaces");
        assert_eq!(ids(live), expected, "{source}: workspace_chains");
    }

    // A workspace built on another one: each keeps the other's commits.
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base");
    add_ws(&repo, "parent", "@");
    add_ws(&repo, "kid", "parent@");
    assert_both(&repo, "kid", &[repo.change_id("kid@")]);
    assert_both(&repo, "parent", &[]);

    // Two workspaces on one commit.
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base");
    add_ws(&repo, "one", "@");
    let two = add_ws(&repo, "two", "@");
    repo.jj_at(&two, &["edit", "one@"]);
    assert_both(&repo, "one", &[]);
    assert_both(&repo, "two", &[]);

    // `default` alone.
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base");
    assert_both(&repo, "default", &[]);

    // Two visible commits share a change id, one below each workspace.
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base");
    repo.jj(&["new", "--no-edit", "--message", "shared"]);
    let shared = repo.change_id("@+");
    let commit = |revset: &str| repo.jj_query(repo.root(), revset, "commit_id");
    let op = repo.jj(&[
        "op",
        "log",
        "--no-graph",
        "--limit",
        "1",
        "--template",
        "id.short()",
    ]);
    repo.jj(&["describe", "--message", "C1", &shared]);
    let c1 = commit(&shared);
    repo.jj(&[
        &format!("--at-operation={op}"),
        "describe",
        "--message",
        "C2",
        &shared,
    ]);
    let c2 = commit(&format!("change_id({shared}) ~ {c1}"));
    add_ws(&repo, "s", &c1);
    add_ws(&repo, "o", &c2);
    assert_eq!(
        chain_ids(&repo, "s"),
        [repo.change_id("s@"), shared.clone()]
    );
    assert_eq!(chain_ids(&repo, "o"), [repo.change_id("o@"), shared]);
    assert_both(&repo, "s", &[repo.change_id("s@")]);
}

/// Abandon-set verification: a frozen revisions list that no longer matches
/// The 50-revision safety cap is enforced *before* the workspace is forgotten.
/// Checking it only inside `abandon_revisions` — after the forget — made an
/// over-cap workspace fail every time with the workspace already gone and the
/// revisions still present, which is unrecoverable without `jj workspace add`
/// choreography.
#[test]
fn abandon_cap_is_enforced_before_the_forget() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let feat = add_ws(&repo, "feat", &m0);

    // 51 described, non-empty revisions: over the cap, and none at-risk so the
    // chain-safety check passes and we reach the cap check.
    for i in 0..51 {
        repo.jj_at(&feat, &["new", "-m", &format!("F{i} work")]);
        std::fs::write(feat.join(format!("f{i}.txt")), "x").unwrap();
        repo.jj_at(&feat, &["describe", "-m", &format!("F{i} work")]);
    }

    let live = chain_ids(&repo, "feat");
    assert!(live.len() > 50, "setup: {} revisions, need >50", live.len());
    let revisions: Vec<jujutsu::RevisionInfo> = live
        .iter()
        .map(|id| jujutsu::RevisionInfo {
            change_id: id.clone(),
            description: "described".to_string(),
        })
        .collect();

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: "",
        method: CloseMethod::Abandon,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions: &revisions,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let Err(err) = commands::close::close(&params) else {
        panic!("over-cap abandon must bail");
    };
    assert!(
        format!("{err:#}").contains("safety cap"),
        "unexpected error: {err:#}"
    );

    // The whole point: the workspace survives, registered and on disk.
    assert!(repo.rev_exists("feat@"), "feat must still be registered");
    assert!(feat.exists(), "feat directory must still exist");
    for id in &live {
        assert!(repo.rev_exists(id), "revision {id} must survive");
    }
}

/// the live default-relative chain must bail before anything is destroyed.
#[test]
fn abandon_verifies_live_revision_set() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let feat = add_ws(&repo, "feat", &m0);
    repo.jj_at(&feat, &["new", "-m", "F1"]);
    std::fs::write(feat.join("f1.txt"), "f1").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "F1"]);
    repo.jj_at(&feat, &["new", "-m", "F2"]);
    std::fs::write(feat.join("f2.txt"), "f2").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "F2"]);

    let live = chain_ids(&repo, "feat");
    assert!(live.len() >= 2, "setup: feat has a unique chain");

    // Frozen list deliberately missing one revision (stale capture).
    let stale_revisions: Vec<jujutsu::RevisionInfo> = live[1..]
        .iter()
        .map(|id| jujutsu::RevisionInfo {
            change_id: id.clone(),
            description: String::new(),
        })
        .collect();

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: "",
        method: CloseMethod::Abandon,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions: &stale_revisions,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let Err(err) = commands::close::close(&params) else {
        panic!("stale set must bail");
    };
    assert!(
        format!("{err:#}").contains("source revisions changed"),
        "unexpected error: {err:#}"
    );
    // Nothing was destroyed.
    assert!(repo.rev_exists("feat@"), "feat workspace untouched");

    // Correct frozen list against a NON-default target: the live re-query is
    // default-relative (the producer definition), not LCA-relative, so this
    // must pass and abandon the chain.
    let other = add_ws(&repo, "other", &m0);
    let live = chain_ids(&repo, "feat");
    let revisions: Vec<jujutsu::RevisionInfo> = live
        .iter()
        .map(|id| jujutsu::RevisionInfo {
            change_id: id.clone(),
            description: String::new(),
        })
        .collect();
    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "other",
        target_path: &other,
        target_change_id: "",
        method: CloseMethod::Abandon,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions: &revisions,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    commands::close::close(&params).expect("correct frozen set must pass");
    for id in &live {
        assert!(!repo.rev_exists(id), "revision {id} must be abandoned");
    }
}

/// Dialog-open invariant: the live staleness probe (`is_workspace_stale`)
/// snapshots pending edits, so post-probe list reads see them. Pins the
/// load-bearing behavior `refresh()` depends on (probe before list rebuild).
#[test]
fn staleness_probe_snapshots_pending_edits() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");

    std::fs::write(repo.root().join("pending.txt"), "pending").unwrap();
    let h0 = op_head(&repo);
    assert!(
        jujutsu::is_workspace_stale(&repo.ctx(), &repo.assessed_default()).unwrap()
            == jujutsu::StaleProbe::Fresh,
        "workspace is not jj-stale"
    );
    assert_ne!(
        op_head(&repo),
        h0,
        "live probe must snapshot (op head moves)"
    );
    let shown = repo.jj_at(repo.root(), &["file", "show", "-r", "@", "pending.txt"]);
    assert_eq!(shown, "pending", "edit folded into @ by the probe");
    // The post-probe workspace list reflects the folded edit.
    let wss = jujutsu::list_workspaces(&repo.ctx()).unwrap();
    assert!(
        wss.iter().any(|w| w.name == "default"),
        "default workspace listed"
    );
}

// ---------------------------------------------------------------------------
// Workspace-list transport (LIST_TEMPLATE / parse_workspace_entries)
// ---------------------------------------------------------------------------

#[test]
fn a_damaged_workspace_store_yields_per_workspace_fallback_records() {
    let repo = TestRepo::new();
    add_ws(&repo, "other", &repo.change_id("@"));
    let ctx = repo.ctx();
    let index = ctx.repo_dir().unwrap().join("workspace_store/index");
    assert!(index.is_file(), "damage the existing store, not a new file");
    // Loading only checks existence; lookup decodes protobuf. A truncated
    // varint fails decoding, whereas an empty file means an empty store
    // (jj 0.48.0, `lib/src/simple_workspace_store.rs:91-98,124-130,223-232`).
    std::fs::write(index, [0x80]).unwrap();
    let entries = jujutsu::list_workspace_entries(&ctx).unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["default", "other"]
    );
    for entry in entries {
        assert!(entry.path.as_os_str().is_empty());
        let diagnostic = entry.root_diagnostic.as_deref().unwrap();
        assert_ne!(
            diagnostic,
            jujutsu::NO_RECORDED_ROOT,
            "the store must fail decoding, not become an empty store"
        );
        assert!(diagnostic.contains("could not render"), "{diagnostic}");
        assert!(
            diagnostic.contains(&format!("jj workspace root --name {}", entry.name)),
            "{diagnostic}"
        );
        assert!(
            matches!(
                entry.forget_root_state().unwrap(),
                jujutsu::ForgetRoot::Unrenderable(_)
            ),
            "a rendering failure cannot authorize forget"
        );
    }
}

/// The rich list falls back the same way, and its fallback record still
/// carries the chain: an unrenderable root must not cost a workspace its
/// revisions and bookmarks, which `create_or_switch` searches.
#[test]
fn a_damaged_workspace_store_keeps_each_workspace_chain() {
    let repo = TestRepo::new();
    add_ws(&repo, "other", &repo.change_id("@"));
    repo.jj(&["bookmark", "create", "--revision", "other@", "feat"]);
    let ctx = repo.ctx();
    let other_head = repo.change_id("other@");
    std::fs::write(
        ctx.repo_dir().unwrap().join("workspace_store/index"),
        [0x80],
    )
    .unwrap();
    let listed = jujutsu::list_workspaces(&ctx).unwrap();
    let other = listed.iter().find(|ws| ws.name == "other").unwrap();
    assert!(
        other.path.as_os_str().is_empty(),
        "the root is unrenderable"
    );
    assert_eq!(
        other
            .revisions
            .iter()
            .map(|r| r.change_id.as_str())
            .collect::<Vec<_>>(),
        [other_head.as_str()]
    );
    assert_eq!(other.bookmarks_at_head, [("feat".to_string(), other_head)]);
}

#[test]
fn a_description_cannot_forge_a_workspace_record() {
    let repo = TestRepo::new();
    add_ws(&repo, "other", &repo.change_id("@"));
    let change_id = repo.change_id("@");
    let forged = serde_json::json!({"name": "attacker", "root": "/attacker/path", "change_id": change_id, "description": "forged"});
    let description = format!("quotes: \"\n\x1e\x1f{forged}\n");
    repo.jj(&["describe", "--message", &description]);
    let entries = jujutsu::list_workspace_entries(&repo.ctx()).unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["default", "other"]
    );
    assert_eq!(entries[0].description, description);
    assert_eq!(entries[0].path, repo.root().canonicalize().unwrap());
}

/// A real jj must be the one producing these bytes. The test checks that the
/// template and the parser agree about a root and a description that carry the
/// framing delimiters, which a synthetic string round-trip would not show.
///
/// A trailing space must survive in the recorded path; in-band delimiters in
/// descriptions must not split records. Path control bytes are covered by
/// parser fixtures, without putting them in filesystem names.
#[test]
fn workspace_list_transport_survives_delimiters_and_whitespace() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");

    let odd_dir = "odd dir ";
    let path = repo.tmp().join(odd_dir);
    repo.jj_r(
        repo.root(),
        &[
            "workspace",
            "add",
            &path.to_string_lossy(),
            "--name",
            "odd",
            "--revision",
            &m0,
            "--message",
            "odd start",
        ],
    );
    let description = "desc \u{1f} with \u{1e} delimiters";
    repo.jj_at(&path, &["describe", "--message", description]);

    let entries = jujutsu::list_workspace_entries(&repo.ctx()).expect("workspace list parses");
    let odd = entries
        .iter()
        .find(|e| e.name == "odd")
        .expect("the odd workspace is listed");
    // jj canonicalizes the root it stores, so compare against the canonical
    // form rather than the spelling passed to `workspace add`.
    assert_eq!(
        odd.path,
        path.canonicalize().unwrap(),
        "root must survive the trailing space"
    );
    assert_eq!(odd.root_diagnostic, None);
    assert_eq!(
        odd.change_id,
        repo.jj_query(repo.root(), "odd@", "change_id"),
        "the change id field is not disturbed by the neighbouring root"
    );
    assert_eq!(
        odd.description,
        format!("{description}\n"),
        "the description keeps its delimiters verbatim"
    );
    // And the enriched list carries the same values through its field-by-field
    // rebuild.
    let workspaces = jujutsu::list_workspaces(&repo.ctx()).unwrap();
    let odd = workspaces.iter().find(|w| w.name == "odd").unwrap();
    assert_eq!(odd.path, path.canonicalize().unwrap());
    assert_eq!(odd.root_diagnostic, None);
}

/// Listing preserves the recorded path; the attachment assessment later decides
/// root-level absence or unresolvability. Errors inside a resolvable root still
/// abort instead of qualifying for the uninvolved-root skip.
#[test]
fn workspace_list_reports_a_deleted_root_by_its_recorded_path() {
    let repo = TestRepo::new();
    let gone = add_ws(&repo, "gone", &repo.change_id("@"));
    std::fs::remove_dir_all(&gone).unwrap();
    let entries = jujutsu::list_workspace_entries(&repo.ctx()).unwrap();
    let entry = entries.iter().find(|e| e.name == "gone").unwrap();
    assert_eq!(entry.path, gone);
    assert!(entry.root_diagnostic.is_none());
    assert_eq!(
        entry.root_state().unwrap(),
        jujutsu::WorkspaceRoot::Resolved(&gone)
    );
    let workspaces = jujutsu::list_workspaces(&repo.ctx()).unwrap();
    let entry = workspaces.iter().find(|e| e.name == "gone").unwrap();
    assert_eq!(entry.path, gone);
    assert!(entry.root_diagnostic.is_none());
    assert_eq!(
        entry.root_state().unwrap(),
        jujutsu::WorkspaceRoot::Resolved(&gone)
    );
}

/// `ui.color = "always"` colors output even when stdout is a pipe: jj resolves
/// color from config *before* consulting `stdout.is_terminal()`. Every machine
/// reader therefore passes `--color never` from its command builder. Without
/// it, change ids arrive ANSI-wrapped and jj's root-error envelope stops
/// matching exactly, so a genuine "root unavailable" would read as corrupt
/// transport. The graph pass is the one exception.
#[test]
fn machine_output_survives_ui_color_always() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let gone = add_ws(&repo, "gone", &m0);

    // Hostile config, set once the harness has read what it needs.
    //
    // The *user* layer, not `config set --repo`: it models a user who turned
    // color on without allocating an entry in the machine-global store, and it
    // reaches ji's in-process jj calls because the fixture's environment is
    // threaded through `RepoContext`.
    repo.env.add_config("ui.color = 'always'\n");
    std::fs::remove_dir_all(&gone).unwrap();

    let entries =
        jujutsu::list_workspace_entries(&repo.ctx()).expect("workspace list parses uncoloured");
    let default = entries.iter().find(|e| e.name == "default").unwrap();
    assert_eq!(default.change_id, m0, "change id arrives without ANSI");
    let deleted = entries.iter().find(|e| e.name == "gone").unwrap();
    assert_eq!(deleted.path, gone);
    assert!(deleted.root_diagnostic.is_none());
    assert!(!deleted.path.to_string_lossy().contains('\u{1b}'));

    // The graph keeps its color while the JSON marker carries plain change ids.
    let (graph, heads) = jujutsu::log_graph_with_heads(&repo.ctx(), None).unwrap();
    assert!(graph.contains('\u{1b}'), "graph pass must stay coloured");
    assert!(
        heads.iter().flatten().any(|head| head == &m0),
        "graph markers must yield plain change ids"
    );
}

// ---------------------------------------------------------------------------
// Execution-time freshness + protection phase
// (commands::prepare_execution_freshness)
// ---------------------------------------------------------------------------

/// Edit-survival: a third-party workspace whose `@` descends from the
/// rewrite range and holds a pending un-snapshotted edit gets that edit
/// captured by the broad protection snapshot before the rebase-method
/// transfer rewrites its ancestry — reachable afterwards, not stranded.
#[test]
fn protection_snapshot_preserves_third_party_edits() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    // Diverge default so the rebase has somewhere to go.
    repo.jj_new("D1");
    repo.commit_file("d1.txt", "d1", "D1");

    // obs: third-party workspace branching from feat's head (at-risk: its
    // ancestry is inside the rebase range), with a pending edit.
    let f1 = repo.change_id("feat@");
    let obs = add_ws(&repo, "obs", &f1);
    std::fs::write(obs.join("obs-pending.txt"), "obs-pending").unwrap();

    let params = commands::transfer::TransferParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        method: TransferMethod::Rebase,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let result = commands::transfer::transfer(&params).expect("transfer must succeed");

    // The pending edit was captured into obs@ and survived the rebase.
    let shown = repo.jj_at(
        repo.root(),
        &["file", "show", "-r", "obs@", "obs-pending.txt"],
    );
    assert_eq!(shown, "obs-pending", "third-party edit must survive");
    // obs was predicted stale (descendant of the rebased roots) and resolved.
    assert!(
        result.predicted_stale.iter().any(|n| n == "obs"),
        "obs must be in the predicted-stale set: {:?}",
        result.predicted_stale
    );
    assert!(
        result.stale_warnings.is_empty(),
        "obs staleness must be auto-resolved (got {:?})",
        result.stale_warnings
    );
}

/// jj-stale skip: a stale third-party workspace does not abort the
/// operation; the protection phase skips it and the post-op report tags it
/// as already stale (its edits belong to the update-stale workflow).
#[test]
fn protection_skips_stale_third_party_and_reports() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    let f1 = repo.change_id("feat@");
    let _obs = add_ws(&repo, "obs", &f1);
    make_stale(&repo, "obs", "stale-maker.txt");

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: "",
        method: CloseMethod::Merge,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions: &[],
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let result = commands::close::close(&params).expect("close must proceed despite stale obs");
    assert!(
        result
            .stale_warnings
            .iter()
            .any(|w| w.contains("obs (was already stale)")),
        "stale obs must be reported as pre-existing: {:?}",
        result.stale_warnings
    );
}

/// `--delete-files` hands back a *retained* directory, and the deletion that
/// eventually happens re-proves it.
///
/// The decision and the `remove_dir_all` are separated by a confirmation prompt
/// on the TUI surface and by the whole result-reporting block on the CLI one,
/// and `jj workspace forget` leaves the directory on disk, so between them the
/// pathname can come to mean a different directory. The capture is taken from
/// the assessed handle *before* the forget, survives it, and refuses once the
/// directory it names is no longer the one close decided on.
#[test]
fn a_pending_removal_refuses_a_directory_replaced_since_close_decided() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: "",
        method: CloseMethod::Merge,
        delete_files: true,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions: &[],
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let result = commands::close::close(&params).expect("merge-close must succeed");

    let pending = result
        .pending_remove_path
        .expect("--delete-files must hand back a directory to remove");
    // Compared as objects, not as strings: the handle carries jj's canonical
    // spelling of the root (`/private/var/…` on macOS) while the fixture holds
    // the `TempDir` one, and `same_object_at` is this module's one identity
    // predicate for exactly that reason.
    assert!(
        pending.same_object_at(&feat).unwrap(),
        "the retained directory is the source workspace's"
    );
    assert_eq!(
        pending.recheck().unwrap(),
        ji::workspace_link::DirRecheck::Same,
        "forgetting the workspace must not disturb the directory the capture names"
    );

    // Replaced at the same pathname, as a re-created workspace or an unrelated
    // directory would be. The user confirmed a deletion of the *old* one.
    std::fs::remove_dir_all(&feat).unwrap();
    std::fs::create_dir(&feat).unwrap();
    std::fs::write(feat.join("theirs.txt"), "theirs").unwrap();

    assert!(
        matches!(
            ji::workspace_link::remove_retained_dir(&pending),
            ji::workspace_link::GuardedRemoval::Refused(_)
        ),
        "a replaced directory must be refused, not recursively deleted"
    );
    assert!(
        feat.join("theirs.txt").exists(),
        "the replacement must survive untouched"
    );
}

/// One detached third-party directory must not abort every sync/close/transfer
/// in the repository: neither ji nor jj can snapshot that workspace, so
/// aborting would protect nothing.
#[test]
fn protection_skips_an_unattached_third_party_and_advises_instead_of_aborting() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, feat) = protection_setup(&repo);
    let orphan = add_ws(&repo, "orphan", &m0);
    // A healthy third party with a pending edit, to prove the skip is narrow:
    // protection still runs for everyone else.
    let bystander = add_ws(&repo, "bystander", &m0);
    std::fs::write(bystander.join("pending.txt"), "unsaved").unwrap();
    break_ws_link(&repo, &orphan, BreakMode::Dangling);

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: "",
        method: CloseMethod::Merge,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions: &[],
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let result = commands::close::close(&params)
        .expect("an unattached third party must not block the operation");

    // Prepending is pinned separately, by `advisories_are_prepended_not_buried`
    // below: this operation happens to produce no warning of its own, so
    // asserting position here would be an artifact rather than a property.
    let advisory = result
        .warnings
        .first()
        .expect("the skip advisory must be reported");
    assert!(
        advisory.contains("orphan") && advisory.contains(DANGLING_POINTER),
        "advisory must name the workspace and its pointer: {advisory}"
    );
    assert!(
        advisory.contains("could NOT capture pending edits"),
        "advisory must not read as \"handled\": {advisory}"
    );
    assert!(
        advisory.contains("jj workspace forget"),
        "advisory must name a repair: {advisory}"
    );

    // The bystander's pending edit was still captured by the protection pass.
    let shown = repo.jj_at(&bystander, &["file", "show", "-r", "@", "pending.txt"]);
    assert_eq!(
        shown, "unsaved",
        "healthy third parties are still protected"
    );
}

/// The same state in a workspace the operation *consumes* is fatal, with the
/// cause and the repair named. Its pending edits are an input, so skipping is
/// never an option there.
#[test]
fn an_unattached_involved_workspace_fails_with_the_cause_and_the_repair() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    let head_before = op_head(&repo);
    break_ws_link(&repo, &feat, BreakMode::Dangling);

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: "",
        method: CloseMethod::Merge,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions: &[],
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let Err(err) = commands::close::close(&params) else {
        panic!("an involved workspace in this state must be fatal");
    };
    let text = format!("{err:#}");
    assert!(
        text.contains("feat") && text.contains("part of this operation"),
        "error must name the workspace and its role: {text}"
    );
    assert!(
        text.contains(DANGLING_POINTER),
        "error must name the pointer to correct: {text}"
    );
    assert!(
        text.contains("jj workspace update-stale") || text.contains("jj workspace forget"),
        "error must name the repair, not just the cause: {text}"
    );
    assert_eq!(op_head(&repo), head_before, "nothing was mutated");
}

/// Advisories go in *front* of the operation's own warnings, so a warning that
/// pending edits were never captured is not buried under routine
/// per-operation noise. Asserted directly, because whether
/// a given fixture also produces its own warnings is incidental.
#[test]
fn advisories_are_prepended_not_buried() {
    let result = commands::types::CloseTransferResult {
        stale_warnings: Vec::new(),
        warnings: vec!["routine operation warning".to_string()],
        post_errors: Vec::new(),
        resolved_operation: commands::types::Operation::MergeClose,
        predicted_stale: Vec::new(),
        pending_remove_path: None,
        closes_current: false,
    };
    let merged = commands::attach_advisories(Ok(result), vec!["skip advisory".to_string()])
        .expect("success is passed through");
    assert_eq!(
        merged.warnings,
        vec![
            "skip advisory".to_string(),
            "routine operation warning".to_string()
        ]
    );

    // And on the enum-shaped outcome, which cannot be reached through a field.
    let outcome = ji::operations::SyncOutcome::AlreadyInSync {
        warnings: vec!["routine".to_string()],
        post_errors: Vec::new(),
    };
    let merged = commands::attach_advisories(Ok(outcome), vec!["advisory".to_string()]).unwrap();
    match merged {
        ji::operations::SyncOutcome::AlreadyInSync { warnings, .. } => {
            assert_eq!(
                warnings,
                vec!["advisory".to_string(), "routine".to_string()]
            );
        }
        ji::operations::SyncOutcome::Done { .. } => panic!("variant must be preserved"),
    }
}

/// The advisory has to survive the operation *failing*, which is when the user
/// most needs it. Skipping is a success path, so there is no error at the point
/// of skipping to decorate, and the TUI drains these commands inside raw mode,
/// so stderr is not available either. The mechanism is therefore error context
/// wrapped around the entire remainder of the command body.
#[test]
fn a_skip_advisory_survives_a_later_failure() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, feat) = protection_setup(&repo);
    let orphan = add_ws(&repo, "orphan", &m0);
    break_ws_link(&repo, &orphan, BreakMode::Dangling);

    // Abandon with a frozen revision set that no longer matches the live one:
    // the phase completes (skipping `orphan`), then the body bails.
    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: "",
        method: CloseMethod::Abandon,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions: &[jujutsu::RevisionInfo {
            change_id: "k".repeat(32),
            description: "not a revision of this workspace".to_string(),
        }],
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let Err(err) = commands::close::close(&params) else {
        panic!("the frozen revision set must be rejected");
    };
    let text = format!("{err:#}");
    assert!(
        text.contains("source revisions changed"),
        "the operation must still fail for its own reason: {text}"
    );
    assert!(
        text.contains("orphan") && text.contains("could NOT capture pending edits"),
        "the skip advisory must survive the failure: {text}"
    );
}

/// A user alias shadowing the keyword the stale prediction's template uses.
/// It used to break the prediction; machine reads now run without the user
/// config layer, so the prediction must be unaffected. The Err path of the
/// prediction stays covered by `close_failure_carries_stale_prediction_advisory`
/// (a divergent change, which no config removes).
fn shadow_stale_prediction_keyword(repo: &TestRepo) {
    repo.env
        .add_config("[template-aliases]\nworking_copies = 'missing_stale_prediction_function()'\n");
}

fn assert_no_stale_prediction_advisory(text: &str) {
    assert!(
        !text.contains("predicting which workspaces the operation will make stale")
            && !text.contains("missing_stale_prediction_function"),
        "a user template alias must not reach the prediction query: {text}"
    );
}

#[test]
fn close_success_is_not_broken_by_a_user_template_alias() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    let revisions = jujutsu::list_workspaces(&ctx)
        .unwrap()
        .into_iter()
        .find(|ws| ws.name == "feat")
        .unwrap()
        .revisions;
    let ids: Vec<_> = revisions.iter().map(|r| r.change_id.clone()).collect();
    shadow_stale_prediction_keyword(&repo);

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: "",
        method: CloseMethod::Abandon,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions: &revisions,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let result =
        commands::close::close(&params).expect("close must succeed under a user template alias");
    assert!(result.post_errors.is_empty(), "{:?}", result.post_errors);
    assert_no_stale_prediction_advisory(&result.warnings.join("\n"));
    assert_eq!(result.predicted_stale, Vec::<String>::new());
    assert_eq!(
        repo.jj(&["workspace", "list", "--template", "name ++ '\n'"]),
        "default",
        "close must actually forget the source"
    );
    for id in ids {
        assert!(!repo.rev_exists(&id), "close must abandon {id}");
    }
}

#[test]
fn close_failure_carries_stale_prediction_advisory() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    let source = repo.change_id("feat@");
    let before = repo.jj(&[
        "op",
        "log",
        "--no-graph",
        "--limit",
        "1",
        "--template",
        "id",
    ]);
    // Concurrent description rewrites leave two visible commits with the same
    // change id. Workspace-symbol queries still work; the bare id used by
    // prediction and then check_chain_safety is ambiguous to jj.
    repo.jj(&["describe", &source, "--message", "one"]);
    repo.jj(&[
        &format!("--at-operation={before}"),
        "describe",
        &source,
        "--message",
        "two",
    ]);
    assert_eq!(repo.rev_count(&format!("change_id({source})")), 2);
    let revisions = jujutsu::list_workspaces(&ctx)
        .unwrap()
        .into_iter()
        .find(|ws| ws.name == "feat")
        .unwrap()
        .revisions;

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: "",
        method: CloseMethod::Abandon,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions: &revisions,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let Err(err) = commands::close::close(&params) else {
        panic!("the divergent change must fail the later chain safety query");
    };
    let advisory = err.to_string();
    assert!(
        advisory.contains("predicting which workspaces the operation will make stale")
            && advisory.contains(&source)
            && advisory.contains("is divergent"),
        "the prediction advisory must survive the later failure: {err:#}"
    );
    let cause = err.source().expect("the operation error must be retained");
    assert!(
        cause.to_string().contains("is divergent")
            && !cause.to_string().contains("predicting which workspaces"),
        "the later chain safety query must fail independently: {err:#}"
    );
    assert!(
        repo.rev_exists("feat@"),
        "refused close must keep the source"
    );
}

#[test]
fn transfer_success_is_not_broken_by_a_user_template_alias() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    repo.jj_new("M1");
    repo.commit_file("target.txt", "target", "M1: target work");
    let target = repo.change_id("default@");
    let source = repo.change_id("feat@");
    shadow_stale_prediction_keyword(&repo);

    let params = commands::transfer::TransferParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        method: TransferMethod::Rebase,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let result = commands::transfer::transfer(&params)
        .expect("the rebase must succeed under a user template alias");
    assert!(result.post_errors.is_empty(), "{:?}", result.post_errors);
    assert_no_stale_prediction_advisory(&result.warnings.join("\n"));
    assert_eq!(result.predicted_stale, Vec::<String>::new());
    assert_eq!(repo.change_id("feat@"), source);
    assert!(
        repo.rev_exists(&format!("{target} & ::feat@")),
        "transfer must actually rebase the source onto the target"
    );
    assert_eq!(
        std::fs::read_to_string(feat.join("target.txt")).unwrap(),
        "target"
    );
}

#[test]
fn transfer_failure_is_its_own_under_a_user_template_alias() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    repo.jj_new("M1");
    repo.commit_file("target.txt", "target", "M1: target work");
    let immutable = repo.change_id("feat@-");
    // Both working-copy commits remain mutable and clean, so protection can
    // finish. Rebase then refuses to rewrite this immutable interior revision.
    repo.env.add_config(&format!(
        "[revset-aliases]\n'immutable_heads()' = '{immutable}'\n"
    ));
    shadow_stale_prediction_keyword(&repo);

    let params = commands::transfer::TransferParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        method: TransferMethod::Rebase,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let Err(err) = commands::transfer::transfer(&params) else {
        panic!("the rebase must refuse to rewrite an immutable revision");
    };
    // No advisory wraps it: the user-config immutable_heads() still reaches the
    // mutation, and the alias does not reach the prediction.
    assert_no_stale_prediction_advisory(&format!("{err:#}"));
    assert!(
        err.to_string().contains("rebase failed"),
        "the rebase is the failure: {err:#}"
    );
    assert!(format!("{err:#}").contains("is immutable"), "{err:#}");
}

/// `AlreadyInSync` runs the shared post-operation tail, so its Finder-metadata
/// guard is restored and the staleness scan runs, and the branch still reports.
#[test]
fn already_in_sync_still_runs_the_tail_and_reports() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    // A second workspace whose effective head is the same revision as
    // default's. `add_ws` *describes* the new working-copy commit, which makes
    // it a real head, so replace it with an empty undescribed tip. That shape
    // makes both effective heads resolve to `m0`.
    let twin = add_ws(&repo, "twin", &m0);
    repo.jj_at(&twin, &["new", &m0]);
    // A third-party workspace that is not this repository's.
    let orphan = add_ws(&repo, "orphan", &m0);
    break_ws_link(&repo, &orphan, BreakMode::Dangling);

    let outcome = commands::sync::sync(&commands::sync::SyncParams {
        ctx: &ctx,
        source_name: "twin",
        source_path: &twin,
        target_name: "default",
        target_path: repo.root(),
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    })
    .expect("an unattached third party must not block sync");
    match outcome {
        ji::operations::SyncOutcome::AlreadyInSync { warnings, .. } => {
            assert!(
                warnings.iter().any(|w| w.contains("orphan")),
                "the already-in-sync branch must still report skips: {warnings:?}"
            );
        }
        ji::operations::SyncOutcome::Done { .. } => {
            panic!("the two workspaces are on the same revision")
        }
    }
}

/// Sync's broad protection: a dirty third-party workspace whose `@` descends
/// from a dirty involved (source) workspace is captured descendant-first —
/// its edit is folded before the source's own snapshot rebases it — and the
/// source's post-gate edit rides into the fast-forwarded target.
#[test]
fn sync_protection_preserves_third_party_edits() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    let f1 = repo.change_id("feat@");
    let obs = add_ws(&repo, "obs", &f1);

    // Both dirty: obs (third-party descendant) and feat (involved source,
    // non-trivial described head — a content fold keeps its change id).
    std::fs::write(obs.join("obs-pending.txt"), "obs-pending").unwrap();
    std::fs::write(feat.join("feat-pending.txt"), "feat-pending").unwrap();

    let outcome = commands::sync::sync(&commands::sync::SyncParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat,
        target_name: "default",
        target_path: repo.root(),
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    })
    .expect("sync must succeed");
    let warnings = match outcome {
        ji::operations::SyncOutcome::Done {
            warnings,
            post_errors,
            merge_id: _,
        } => {
            assert!(
                post_errors.is_empty(),
                "sync must not report post-operation errors (got {post_errors:?})"
            );
            warnings
        }
        ji::operations::SyncOutcome::AlreadyInSync { .. } => {
            panic!("workspaces were not in sync")
        }
    };
    // Only obs-related staleness may be reported (it descends from feat@,
    // whose involved snapshot rebased it after obs was captured).
    assert!(
        warnings.iter().all(|w| w.contains("obs")),
        "unexpected warnings: {warnings:?}"
    );

    // The third-party edit was captured into obs@ before the rebase.
    let shown = repo.jj_at(
        repo.root(),
        &["file", "show", "-r", "obs@", "obs-pending.txt"],
    );
    assert_eq!(shown, "obs-pending", "third-party edit must survive");
    // The source's pending edit rode into the fast-forwarded target.
    let shown = repo.jj_at(
        repo.root(),
        &["file", "show", "-r", "default@", "feat-pending.txt"],
    );
    assert_eq!(shown, "feat-pending", "involved edit must reach the target");
}

/// Required-tier capture + post-snapshot revalidation: a post-gate edit to
/// the sync TARGET is folded by the phase's required snapshot; the fold
/// flips the target's trivial placeholder head, the re-detected plan is no
/// longer equivalent, and the operation aborts — with the edit safely
/// captured (the `ssuouwov` class, now for sync).
#[test]
fn sync_required_snapshot_captures_post_gate_edit_and_aborts() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (m0, feat) = protection_setup(&repo);
    // default @: empty trivial placeholder on M0 (undescribed).
    repo.jj_at(repo.root(), &["new", &m0]);
    let tgt_id_before = repo.change_id("default@");

    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    assert!(info.tgt_trivial_id.is_some(), "setup: default @ is trivial");

    // Post-gate edit to the target, un-snapshotted at detection time.
    std::fs::write(repo.root().join("post-gate.txt"), "post-gate").unwrap();

    let err = commands::sync::sync_with_info(
        &commands::sync::SyncParams {
            ctx: &ctx,
            source_name: "feat",
            source_path: &feat,
            target_name: "default",
            target_path: repo.root(),
            workspace_path_template: "",
            repo_name: "repo",
            author: None,
            preserve_finder_xattrs: false,
        },
        &info,
    )
    .expect_err("flipped target head must abort");
    assert!(
        format!("{err:#}").contains("repo changed"),
        "unexpected error: {err:#}"
    );
    // The edit was captured (folded into default@), not stranded…
    let shown = repo.jj_at(repo.root(), &["file", "show", "-r", "@", "post-gate.txt"]);
    assert_eq!(shown, "post-gate", "edit must be folded into default@");
    // …and nothing executed: default@ is still the same change.
    assert_eq!(
        repo.change_id("default@"),
        tgt_id_before,
        "no sync structure may have been created"
    );
}

/// Involved path check: executable params carrying a stale (relocated)
/// workspace path abort decisively — never a silent rebind to the new
/// location, never execution against the old directory.
#[test]
fn sync_aborts_on_relocated_involved_path() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat_old) = protection_setup(&repo);
    let f1 = repo.change_id("feat@");

    // Relocate: forget feat, re-add under the same name at a new path.
    repo.jj_r(repo.root(), &["workspace", "forget", "feat"]);
    let feat_new = repo.tmp().join("feat-relocated");
    repo.jj_r(
        repo.root(),
        &[
            "workspace",
            "add",
            &feat_new.to_string_lossy(),
            "--name",
            "feat",
            "--revision",
            &f1,
            "-m",
            "feat re-added",
        ],
    );
    let tgt_id_before = repo.change_id("default@");

    // Fresh info (validate_head_info passes) but params hold the old path.
    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    let err = commands::sync::sync_with_info(
        &commands::sync::SyncParams {
            ctx: &ctx,
            source_name: "feat",
            source_path: &feat_old,
            target_name: "default",
            target_path: repo.root(),
            workspace_path_template: "",
            repo_name: "repo",
            author: None,
            preserve_finder_xattrs: false,
        },
        &info,
    )
    .expect_err("stale involved path must abort");
    assert!(
        format!("{err:#}").contains("repo changed"),
        "unexpected error: {err:#}"
    );
    assert_eq!(
        repo.change_id("default@"),
        tgt_id_before,
        "nothing may have executed"
    );
}

// ---------------------------------------------------------------------------
// Bookmark planning (#8): one ordered plan, produced once
// ---------------------------------------------------------------------------

use ji::commands::types::Operation;
use ji::commands::{
    BookmarkAction as PlannedAction, BookmarkDestination, BookmarkIdentity, BookmarkPlan, ChangeId,
    ResolvedOperation, WorkspaceBookmarkIdentity, plan_bookmarks,
};

/// `{{ bookmark }}` makes each workspace's derived singular bookmark name its
/// own name, which is what the surrounding tests already assume.
const BOOKMARK_TEMPLATE: &str = "{{ bookmark }}";

/// Add a workspace with an explicit working-copy description. `add_ws`'s
/// two-word message is deliberately non-trivial; a single word is trivial, so
/// the effective-head walk skips past it.
fn add_ws_with_message(repo: &TestRepo, name: &str, dir: &str, rev: &str, msg: &str) -> PathBuf {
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
            msg,
        ],
    );
    path
}

fn create_bookmark(repo: &TestRepo, name: &str, rev: &str) {
    repo.jj_r(
        repo.root(),
        &["bookmark", "create", "--revision", rev, "--", name],
    );
}

#[test]
fn bookmark_symbols_keep_apostrophes_on_workspace_creation() {
    check_bookmark_mutations("'qa'", "qa", true);
}

#[test]
fn bookmark_symbols_keep_apostrophes_on_creation_at_a_revision() {
    check_bookmark_mutations("'qa'", "qa", false);
}

#[test]
fn bookmark_symbols_keep_non_ascii_letters() {
    check_bookmark_mutations("café", "cafe", false);
}

fn check_bookmark_mutations(name: &str, plain: &str, at_workspace: bool) {
    use ji::mutation_rev::MutationRev;

    let repo = TestRepo::new();
    repo.commit_file("base", "base", "base");
    let base = repo.change_id("@");
    create_bookmark(&repo, plain, "@");
    repo.jj_new("destination");
    let destination = repo.change_id("@");
    repo.jj_new("start");
    let start = repo.change_id("@");
    let ctx = repo.ctx();
    let check = |expected: Option<&str>| {
        assert_eq!(
            jujutsu::bookmark_target(&ctx, plain).unwrap().as_deref(),
            Some(base.as_str())
        );
        assert_eq!(
            jujutsu::bookmark_target(&ctx, name).unwrap().as_deref(),
            expected
        );
    };

    if at_workspace {
        jujutsu::create_bookmark(&ctx, "default", name).unwrap();
    } else {
        jujutsu::create_bookmark_at(&ctx, name, &MutationRev::change(&start).unwrap()).unwrap();
    }
    check(Some(&start));
    jujutsu::bookmark_set_exact(&ctx, name, &MutationRev::change(&destination).unwrap()).unwrap();
    check(Some(&destination));
    jujutsu::bookmark_delete(&ctx, name).unwrap();
    check(None);
}

#[test]
fn bookmark_symbols_do_not_retarget_the_plain_namesake() {
    let repo = TestRepo::new();
    repo.commit_file("base", "base", "base");
    let base = repo.change_id("@");
    create_bookmark(&repo, "qa", "@");
    create_bookmark(&repo, r#""'qa'""#, "@");
    repo.jj_new("destination");
    let destination = repo.change_id("@");
    let revision = ji::mutation_rev::MutationRev::change(&destination).unwrap();
    jujutsu::bookmark_set_exact(&repo.ctx(), "'qa'", &revision).unwrap();
    assert_eq!(repo.change_ids("bookmarks(qa)"), [base]);
    assert_eq!(repo.change_ids(r#"bookmarks(exact:"'qa'")"#), [destination]);
}

fn plan_for(
    repo: &TestRepo,
    operation: ResolvedOperation,
    src: &str,
    tgt: &str,
) -> anyhow::Result<BookmarkPlan> {
    let info = commands::detect_sync_mode(&repo.ctx(), src, tgt).expect("detect sync mode");
    plan_bookmarks(
        &repo.ctx(),
        operation,
        &info,
        src,
        tgt,
        BOOKMARK_TEMPLATE,
        "repo",
    )
}

fn existing(id: &str) -> PlannedAction {
    PlannedAction::Set(BookmarkDestination::Existing(ChangeId::new(id).unwrap()))
}

fn new_merge() -> PlannedAction {
    PlannedAction::Set(BookmarkDestination::NewMerge)
}

/// The plan's ordered `(bookmark name, action)` pairs.
fn planned(plan: &BookmarkPlan) -> Vec<(String, PlannedAction)> {
    plan.mutations
        .iter()
        .map(|m| (m.name.clone(), m.action.clone()))
        .collect()
}

fn present(workspace: &str, name: &str) -> WorkspaceBookmarkIdentity {
    WorkspaceBookmarkIdentity {
        workspace: workspace.into(),
        identity: BookmarkIdentity::Present {
            derived: name.into(),
            actual: name.into(),
        },
    }
}

/// Source has a two-revision chain of its own, target has its own work: the
/// diverged state in which every method is meaningful, and the only one where
/// a squash root exists.
struct DivergedRepo {
    repo: TestRepo,
    /// Root of the source's unique chain — the revision a squash collapses
    /// into and the one whose change id survives it.
    squash_root: String,
    src_eff: String,
    tgt_eff: String,
}

fn diverged_repo() -> DivergedRepo {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");

    let feat = add_ws_with_message(&repo, "feat", "feat", &base, "feat start");
    std::fs::write(feat.join("c1.txt"), "c1").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "source c1"]);
    let squash_root = repo.change_id("feat@");
    repo.jj_at(&feat, &["new", "-m", "source c2"]);
    std::fs::write(feat.join("c2.txt"), "c2").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "source c2"]);
    let src_eff = repo.change_id("feat@");

    repo.jj_new("target work");
    repo.commit_file("t.txt", "t", "target work");
    let tgt_eff = repo.change_id("@");

    create_bookmark(&repo, "feat", &src_eff);
    create_bookmark(&repo, "default", &tgt_eff);

    DivergedRepo {
        repo,
        squash_root,
        src_eff,
        tgt_eff,
    }
}

#[test]
fn plan_bookmarks_matches_the_destination_matrix() {
    let d = diverged_repo();
    let (s, t, r) = (
        existing(&d.src_eff),
        existing(&d.tgt_eff),
        existing(&d.squash_root),
    );
    assert!(matches!(
        commands::detect_sync_mode(&d.repo.ctx(), "feat", "default")
            .expect("detect sync mode")
            .mode,
        SyncMode::Diverged
    ));

    // (operation, source destination, target destination) — the matrix in
    // `plan_bookmark_actions`' doc comment, asserted row by row.
    let cases: Vec<(ResolvedOperation, PlannedAction, PlannedAction)> = vec![
        (ResolvedOperation::Sync, new_merge(), new_merge()),
        (
            ResolvedOperation::Concrete(Operation::FastForwardTarget),
            s.clone(),
            s.clone(),
        ),
        (
            ResolvedOperation::Concrete(Operation::FastForwardSource),
            t.clone(),
            t.clone(),
        ),
        (
            ResolvedOperation::Concrete(Operation::Merge),
            new_merge(),
            new_merge(),
        ),
        (
            ResolvedOperation::Concrete(Operation::MergeAbandonOld),
            new_merge(),
            new_merge(),
        ),
        (
            ResolvedOperation::Concrete(Operation::Squash),
            new_merge(),
            new_merge(),
        ),
        (ResolvedOperation::Concrete(Operation::Rebase), s.clone(), t),
        (
            ResolvedOperation::Concrete(Operation::MergeClose),
            s.clone(),
            new_merge(),
        ),
        (
            ResolvedOperation::Concrete(Operation::SquashClose),
            r,
            new_merge(),
        ),
        (
            ResolvedOperation::Concrete(Operation::FastForwardTargetClose),
            s.clone(),
            s,
        ),
    ];

    for (operation, want_src, want_tgt) in cases {
        let plan = plan_for(&d.repo, operation, "feat", "default")
            .unwrap_or_else(|e| panic!("planning {operation:?} should succeed: {e:#}"));
        assert_eq!(
            planned(&plan),
            vec![
                ("feat".to_string(), want_src),
                ("default".to_string(), want_tgt),
            ],
            "destination matrix row for {operation:?}"
        );
        assert_eq!(
            plan.fingerprint.identities,
            vec![present("feat", "feat"), present("default", "default")],
            "both sides are consulted for {operation:?}"
        );
    }
}

#[test]
fn plan_bookmarks_keeps_both_intentions_when_the_target_already_sits_there() {
    let d = diverged_repo();
    // `default` was created on the target's effective head, so its target
    // intention is already satisfied. Pre-eliding it would leave the bookmark
    // on the source head the *first* intention puts it on.
    let plan = plan_for(
        &d.repo,
        ResolvedOperation::Concrete(Operation::Rebase),
        "feat",
        "default",
    )
    .expect("planning should succeed");
    assert_eq!(
        planned(&plan),
        vec![
            ("feat".to_string(), existing(&d.src_eff)),
            ("default".to_string(), existing(&d.tgt_eff)),
        ]
    );
    assert_eq!(d.repo.change_id("default"), d.tgt_eff);
}

#[test]
fn plan_bookmarks_keeps_both_intentions_when_two_workspaces_share_one_bookmark() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");

    // `a-b` derives the name `a-b`, which falls back to the slash alias
    // `a/b`; `a/b` matches it exactly. Two derived names, one bookmark.
    let dash = add_ws_with_message(&repo, "a-b", "a-b", &base, "dash start");
    std::fs::write(dash.join("d.txt"), "d").unwrap();
    repo.jj_at(&dash, &["describe", "-m", "dash work"]);
    let dash_eff = repo.change_id("\"a-b\"@");

    let slash = add_ws_with_message(&repo, "a/b", "a_b", &base, "slash start");
    std::fs::write(slash.join("s.txt"), "s").unwrap();
    repo.jj_at(&slash, &["describe", "-m", "slash work"]);
    let slash_eff = repo.change_id("\"a/b\"@");

    create_bookmark(&repo, "a/b", &base);

    let plan = plan_for(
        &repo,
        ResolvedOperation::Concrete(Operation::Rebase),
        "a-b",
        "a/b",
    )
    .expect("planning should succeed");
    assert_eq!(
        planned(&plan),
        vec![
            ("a/b".to_string(), existing(&dash_eff)),
            ("a/b".to_string(), existing(&slash_eff)),
        ],
        "source intention first, then target, on the same bookmark"
    );
    assert_eq!(
        plan.fingerprint.identities,
        vec![
            WorkspaceBookmarkIdentity {
                workspace: "a-b".into(),
                identity: BookmarkIdentity::Present {
                    derived: "a-b".into(),
                    actual: "a/b".into(),
                },
            },
            present("a/b", "a/b"),
        ]
    );
}

#[test]
fn plan_bookmarks_plans_nothing_when_the_workspaces_are_in_sync() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    // A single-word description is trivial, so the effective-head walk skips
    // the fresh workspace commit and lands on `base` — where default already is.
    add_ws_with_message(&repo, "feat", "feat", &base, "ws");
    create_bookmark(&repo, "feat", &base);
    create_bookmark(&repo, "default", &base);

    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    assert!(
        matches!(info.mode, SyncMode::InSync),
        "setup must be InSync"
    );

    let plan = plan_for(&repo, ResolvedOperation::Sync, "feat", "default")
        .expect("planning should succeed");
    assert!(plan.mutations.is_empty(), "in-sync leaves both bookmarks");
    assert!(
        plan.fingerprint.identities.is_empty(),
        "a side with no intention is never resolved"
    );
    assert_eq!(plan.fingerprint.destinations, Vec::<ChangeId>::new());
}

#[test]
fn plan_bookmarks_deduplicates_destinations_but_not_intentions() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let feat = add_ws_with_message(&repo, "feat", "feat", &base, "feat start");
    std::fs::write(feat.join("f.txt"), "f").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "feature work"]);
    let src_eff = repo.change_id("feat@");
    create_bookmark(&repo, "feat", &src_eff);
    create_bookmark(&repo, "default", &base);

    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    assert!(matches!(info.mode, SyncMode::SourceOnly));

    let plan = plan_for(&repo, ResolvedOperation::Sync, "feat", "default")
        .expect("planning should succeed");
    assert_eq!(
        planned(&plan),
        vec![
            ("feat".to_string(), existing(&src_eff)),
            ("default".to_string(), existing(&src_eff)),
        ],
        "two intentions onto one revision, both retained"
    );
    assert_eq!(
        plan.fingerprint.destinations,
        vec![ChangeId::new(&src_eff).unwrap()],
        "the fingerprint's destination set is deduplicated"
    );
}

#[test]
fn plan_bookmarks_plans_no_mutation_for_a_workspace_without_a_bookmark() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let feat = add_ws_with_message(&repo, "feat", "feat", &base, "feat start");
    std::fs::write(feat.join("f.txt"), "f").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "feature work"]);
    let src_eff = repo.change_id("feat@");
    create_bookmark(&repo, "feat", &src_eff);
    // No `default` bookmark: ji never creates a singular bookmark, so the
    // target intention is a planned no-op rather than a mutation.

    let plan = plan_for(&repo, ResolvedOperation::Sync, "feat", "default")
        .expect("an absent bookmark is not a planning failure");
    assert_eq!(
        planned(&plan),
        vec![("feat".to_string(), existing(&src_eff))]
    );
    assert_eq!(
        plan.fingerprint.identities,
        vec![
            present("feat", "feat"),
            WorkspaceBookmarkIdentity {
                workspace: "default".into(),
                identity: BookmarkIdentity::Absent {
                    derived: "default".into(),
                },
            },
        ],
        "absence is fingerprinted, not silently dropped"
    );
}

#[test]
fn plan_bookmarks_reports_no_derivable_name_apart_from_absence() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let feat = add_ws_with_message(&repo, "feat", "feat", &base, "feat start");
    std::fs::write(feat.join("f.txt"), "f").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "feature work"]);

    // A `workspace-path` template without `{{ bookmark }}` derives no name at
    // all — a different fact from "the derived name matches no bookmark".
    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    let plan = plan_bookmarks(
        &repo.ctx(),
        ResolvedOperation::Sync,
        &info,
        "feat",
        "default",
        "{{ repo }}-ws",
        "repo",
    )
    .expect("planning should succeed");
    assert_eq!(plan.mutations, Vec::<BookmarkMutation>::new());
    assert_eq!(
        plan.fingerprint.identities,
        vec![
            WorkspaceBookmarkIdentity {
                workspace: "feat".into(),
                identity: BookmarkIdentity::Underivable,
            },
            WorkspaceBookmarkIdentity {
                workspace: "default".into(),
                identity: BookmarkIdentity::Underivable,
            },
        ]
    );
}

#[test]
fn plan_bookmarks_surfaces_an_ambiguous_resolver_error() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let feat = add_ws_with_message(&repo, "feat-x-y", "feat-x-y", &base, "feat start");
    std::fs::write(feat.join("f.txt"), "f").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "feature work"]);
    repo.jj_new("second");
    repo.commit_file("b.txt", "b", "second");
    let second = repo.change_id("@");
    // Both sanitize to `feat-x-y` and neither is exact.
    create_bookmark(&repo, "feat/x-y", &base);
    create_bookmark(&repo, "feat-x/y", &second);

    let err = plan_for(
        &repo,
        ResolvedOperation::Concrete(Operation::Detach),
        "feat-x-y",
        "default",
    )
    .expect_err("an ambiguous alias must fail planning, not read as absence");
    let msg = format!("{err:#}");
    assert!(msg.contains("ambiguous"), "unexpected error: {msg}");
}

#[test]
fn plan_bookmarks_refuses_a_forced_squash_with_no_unique_chain() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    add_ws_with_message(&repo, "feat", "feat", &base, "ws");
    create_bookmark(&repo, "feat", &base);
    create_bookmark(&repo, "default", &base);

    // A concrete method can be forced in any sync state. In InSync the source
    // effective head *is* the LCA, so `lca..src_eff` is empty and the squash
    // root would resolve to the empty string.
    for op in [Operation::SquashClose, Operation::Squash] {
        let err = plan_for(&repo, ResolvedOperation::Concrete(op), "feat", "default")
            .expect_err("a squash with nothing to squash must fail planning");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("no revisions of its own"),
            "unexpected error for {op:?}: {msg}"
        );
    }
}

/// With another workspace on the bottom of the chain, the squash collapses into
/// the lowest commit that workspace does not use, and the bookmark follows.
#[test]
fn plan_bookmarks_puts_a_squash_closed_bookmark_on_the_sources_own_root() {
    let d = diverged_repo();
    let feat = d.repo.tmp().join("feat");
    d.repo.jj_at(&feat, &["new", "-m", "source c3"]);
    std::fs::write(feat.join("c3.txt"), "c3").unwrap();
    d.repo.jj_at(&feat, &["status"]);
    common::add_ws(&d.repo, "sub", &d.squash_root);

    let plan = plan_for(
        &d.repo,
        ResolvedOperation::Concrete(Operation::SquashClose),
        "feat",
        "default",
    )
    .expect("planning should succeed");
    assert_eq!(
        planned(&plan),
        vec![
            ("feat".to_string(), existing(&d.src_eff)),
            ("default".to_string(), new_merge()),
        ]
    );
}

#[test]
fn plan_bookmarks_freezes_the_pre_forget_source_head_for_detach() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let feat = add_ws_with_message(&repo, "feat", "feat", &base, "feat start");
    std::fs::write(feat.join("f.txt"), "f").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "feature work"]);
    let src_eff = repo.change_id("feat@");
    create_bookmark(&repo, "feat", &base);
    create_bookmark(&repo, "default", &base);

    // Detach consumes no sync state, so it is reachable with an Error-mode
    // info; the source head is cached independently and must survive that.
    let info = commands::detect_sync_mode(&repo.ctx(), "feat", "ghost").expect("detect sync mode");
    assert!(
        matches!(info.mode, SyncMode::Error(_)),
        "setup must be Error"
    );

    let plan = plan_bookmarks(
        &repo.ctx(),
        ResolvedOperation::Concrete(Operation::Detach),
        &info,
        "feat",
        "ghost",
        BOOKMARK_TEMPLATE,
        "repo",
    )
    .expect("detach planning must survive an Error-mode sync state");
    assert_eq!(
        planned(&plan),
        vec![("feat".to_string(), existing(&src_eff))],
        "the source lands on its pre-forget effective head; the target is untouched"
    );
    assert_eq!(
        plan.fingerprint.identities,
        vec![present("feat", "feat")],
        "the untouched target is never resolved"
    );
}

#[test]
fn plan_bookmarks_deletes_the_source_bookmark_on_abandon() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    add_ws_with_message(&repo, "feat", "feat", &base, "feat start");
    create_bookmark(&repo, "feat", &base);
    create_bookmark(&repo, "default", &base);

    let info = commands::detect_sync_mode(&repo.ctx(), "feat", "ghost").expect("detect sync mode");
    let plan = plan_bookmarks(
        &repo.ctx(),
        ResolvedOperation::Concrete(Operation::Abandon),
        &info,
        "feat",
        "ghost",
        BOOKMARK_TEMPLATE,
        "repo",
    )
    .expect("abandon planning must survive an Error-mode sync state");
    assert_eq!(
        planned(&plan),
        vec![("feat".to_string(), PlannedAction::Delete)]
    );
    assert!(
        plan.fingerprint.destinations.is_empty(),
        "a deletion has no destination to fingerprint"
    );
}

#[test]
fn plan_bookmarks_rejects_an_unresolved_adaptive_operation() {
    let d = diverged_repo();
    for op in [Operation::AdaptiveClose, Operation::AdaptiveMerge] {
        let err = plan_for(&d.repo, ResolvedOperation::Concrete(op), "feat", "default")
            .expect_err("adaptive must be resolved before planning");
        assert!(
            format!("{err:#}").contains("adaptive"),
            "unexpected error: {err:#}"
        );
    }
}

#[test]
fn plan_bookmarks_refuses_a_destination_that_has_become_divergent() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let feat = add_ws_with_message(&repo, "feat", "feat", &base, "feat start");
    std::fs::write(feat.join("f.txt"), "f").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "feature work"]);
    let src_eff = repo.change_id("feat@");
    create_bookmark(&repo, "feat", &base);

    // Two concurrent rewrites of one change: jj auto-merges the operations and
    // leaves two visible commits sharing `src_eff`.
    let op = repo.jj_r(
        repo.root(),
        &[
            "op",
            "log",
            "--no-graph",
            "-T",
            "id.short()",
            "--limit",
            "1",
        ],
    );
    repo.jj_r(repo.root(), &["describe", "-r", &src_eff, "-m", "one"]);
    let at_op = format!("--at-operation={op}");
    repo.jj_r(
        repo.root(),
        &[&at_op, "describe", "-r", &src_eff, "-m", "two"],
    );
    assert_eq!(
        repo.change_ids(&format!("change_id({src_eff})")).len(),
        2,
        "setup must produce a divergent change"
    );

    let info = commands::detect_sync_mode(&repo.ctx(), "feat", "ghost").expect("detect sync mode");
    let err = plan_bookmarks(
        &repo.ctx(),
        ResolvedOperation::Concrete(Operation::Detach),
        &info,
        "feat",
        "ghost",
        BOOKMARK_TEMPLATE,
        "repo",
    )
    .expect_err("a divergent destination cannot receive a bookmark");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("does not name exactly one visible commit"),
        "unexpected error: {msg}"
    );
}

// ---------------------------------------------------------------------------
// Bookmark planning: execution consumes the plan
// ---------------------------------------------------------------------------

use ji::commands::{
    BookmarkMutation, BookmarkPlanFingerprint, WorkspaceBookmarkIdentity as WsIdentity,
    apply_bookmark_plan,
};

/// Assemble a plan by hand, so a placement rule can be tested without staging
/// the operation that would produce it.
fn hand_plan(mutations: Vec<BookmarkMutation>, identities: Vec<WsIdentity>) -> BookmarkPlan {
    let mut destinations: Vec<ChangeId> = mutations
        .iter()
        .filter_map(|m| match &m.action {
            PlannedAction::Set(BookmarkDestination::Existing(id)) => Some(id.clone()),
            _ => None,
        })
        .collect();
    destinations.sort();
    destinations.dedup();
    BookmarkPlan {
        operation: ResolvedOperation::Concrete(Operation::Rebase),
        mutations,
        fingerprint: BookmarkPlanFingerprint {
            identities,
            destinations,
        },
        squash: None,
        detach_head: None,
    }
}

fn mutation(name: &str, action: PlannedAction) -> BookmarkMutation {
    BookmarkMutation {
        name: name.into(),
        action,
    }
}

#[test]
fn close_squash_places_the_source_bookmark_on_the_surviving_root() {
    let d = diverged_repo();
    let repo = &d.repo;
    let ctx = repo.ctx();
    let feat_path = repo.tmp().join("feat");

    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat_path,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: &d.tgt_eff,
        method: CloseMethod::Squash,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: vec![],
        revisions: &[],
        workspace_path_template: BOOKMARK_TEMPLATE,
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let result = commands::close::close(&params).expect("squash close should succeed");
    assert!(result.post_errors.is_empty(), "{:?}", result.post_errors);

    // The squash collapses the chain into its root and preserves that
    // revision's change id, so the source's bookmark survives on it. The old
    // effective head no longer exists to place on.
    assert_eq!(
        repo.change_id("feat"),
        d.squash_root,
        "the source bookmark lands on the surviving squash root"
    );
    // The target lands on the merge the close created.
    assert_eq!(
        repo.change_ids(&format!("{} & merges()", repo.change_id("default")))
            .len(),
        1
    );
    // Why the destination is the root and not the effective head: the squash
    // consumed the pre-squash head, so the revision the old post-operation
    // recomputation aimed at cannot be placed on at all.
    let gone = ji::mutation_rev::MutationRev::change(&d.src_eff).unwrap();
    ji::jujutsu::bookmark_set_exact(&d.repo.ctx(), "feat", &gone)
        .expect_err("the pre-squash effective head is gone");
}

#[test]
fn transfer_rebase_places_each_bookmark_on_its_own_planned_head() {
    let d = diverged_repo();
    let repo = &d.repo;
    let ctx = repo.ctx();
    let feat_path = repo.tmp().join("feat");

    let params = commands::transfer::TransferParams {
        ctx: &ctx,
        source_name: "feat",
        source_path: &feat_path,
        target_name: "default",
        target_path: repo.root(),
        method: TransferMethod::Rebase,
        workspace_path_template: BOOKMARK_TEMPLATE,
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    };
    let result = commands::transfer::transfer(&params).expect("rebase should succeed");
    assert!(result.post_errors.is_empty(), "{:?}", result.post_errors);

    // Change ids survive the rebase, so both bookmarks stay on the revisions
    // the plan named — the source's rebased head and the target's own head.
    assert_eq!(repo.change_id("feat"), d.src_eff);
    assert_eq!(repo.change_id("default"), d.tgt_eff);
}

#[test]
fn apply_bookmark_plan_lands_the_last_intention_when_two_share_a_bookmark() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    repo.jj_new("second");
    repo.commit_file("b.txt", "b", "second revision");
    let second = repo.change_id("@");
    create_bookmark(&repo, "shared", &base);

    // The ordering policy in the plain: source intention first, then target.
    // The target's is the one that survives.
    let plan = hand_plan(
        vec![
            mutation("shared", existing(&base)),
            mutation("shared", existing(&second)),
        ],
        vec![],
    );
    let result = apply_bookmark_plan(&repo.ctx(), &plan, None, "feat", vec![]);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(repo.change_id("shared"), second);
}

#[test]
fn apply_bookmark_plan_does_not_recreate_a_vanished_bookmark() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");

    let plan = hand_plan(vec![mutation("gone", existing(&base))], vec![]);
    let result = apply_bookmark_plan(&repo.ctx(), &plan, None, "feat", vec![]);
    assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
    let msg = result.errors[0].display_block();
    assert!(
        msg.contains("no longer exists"),
        "a vanished bookmark is reported, not recreated: {msg}"
    );
    assert!(!repo.rev_exists("bookmarks(exact:\"gone\")"));
}

#[test]
fn apply_bookmark_plan_fails_a_new_merge_destination_with_no_merge() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    create_bookmark(&repo, "feat", &base);

    let plan = hand_plan(vec![mutation("feat", new_merge())], vec![]);
    let result = apply_bookmark_plan(&repo.ctx(), &plan, None, "feat", vec![]);
    assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
    assert!(
        result.errors[0].display_block().contains("created none"),
        "{:?}",
        result.errors
    );
    assert_eq!(repo.change_id("feat"), base, "the bookmark must not move");
}

#[test]
fn apply_bookmark_plan_treats_deleting_an_absent_bookmark_as_done() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");

    let plan = hand_plan(vec![mutation("gone", PlannedAction::Delete)], vec![]);
    let result = apply_bookmark_plan(&repo.ctx(), &plan, None, "feat", vec![]);
    assert!(
        result.errors.is_empty(),
        "deletion is idempotent: {:?}",
        result.errors
    );
}

#[test]
fn apply_bookmark_plan_filters_only_the_source_bookmark_from_the_manual_list() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    create_bookmark(&repo, "feat", &base);
    create_bookmark(&repo, "default", &base);

    // The manual list is source-oriented, so a name that is the *target's*
    // singular bookmark stays in it: it can legitimately also be a
    // user-selected manual bookmark, and dropping it would discard that action.
    let plan = hand_plan(
        vec![
            mutation("feat", existing(&base)),
            mutation("default", existing(&base)),
        ],
        vec![present("feat", "feat"), present("default", "default")],
    );
    let result = apply_bookmark_plan(
        &repo.ctx(),
        &plan,
        None,
        "feat",
        vec!["feat".into(), "default".into(), "other".into()],
    );
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(
        result.remaining,
        vec!["default".to_string(), "other".into()]
    );
}

// ---------------------------------------------------------------------------
// Bookmark planning (#8): the freshness gates re-prove the frozen plan
// ---------------------------------------------------------------------------

/// A source workspace with real work, both singular bookmarks present, and the
/// sync state `SourceOnly`. Returns the repo and the sync info captured before
/// anything else moves.
fn guard_repo() -> (TestRepo, SyncModeInfo) {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let feat = add_ws_with_message(&repo, "feat", "feat", &base, "feat start");
    std::fs::write(feat.join("f.txt"), "f").unwrap();
    repo.jj_at(&feat, &["describe", "-m", "feature work"]);
    let src_eff = repo.change_id("feat@");
    create_bookmark(&repo, "feat", &src_eff);
    create_bookmark(&repo, "default", &base);
    let info =
        commands::detect_sync_mode(&repo.ctx(), "feat", "default").expect("detect sync mode");
    assert!(matches!(info.mode, SyncMode::SourceOnly));
    (repo, info)
}

#[test]
fn the_freshness_gate_refuses_when_a_planned_bookmark_has_been_retargeted() {
    let (repo, info) = guard_repo();
    let ctx = repo.ctx();
    let feat_path = repo.tmp().join("feat");
    let plan = plan_bookmarks(
        &repo.ctx(),
        ResolvedOperation::Sync,
        &info,
        "feat",
        "default",
        BOOKMARK_TEMPLATE,
        "repo",
    )
    .expect("planning should succeed");

    // Delete the target's singular bookmark. This moves the op head but leaves
    // every head, trivial id and lca identical, so `plan_equivalent` still
    // holds — which is exactly the gap the fingerprint exists to close.
    repo.jj_r(repo.root(), &["bookmark", "delete", "--", "default"]);

    let required: Vec<(&str, jujutsu::WorkspaceRoot<'_>)> = vec![
        (
            "feat",
            jujutsu::WorkspaceRoot::Resolved(feat_path.as_path()),
        ),
        ("default", jujutsu::WorkspaceRoot::Resolved(repo.root())),
    ];
    // Without the guard the lenient gate accepts the movement...
    assert!(
        matches!(
            commands::check_freshness(&ctx, &info, "feat", "default", &required, true, None,)
                .unwrap(),
            commands::Freshness::Equivalent(_)
        ),
        "head equivalence alone cannot see a bookmark change"
    );
    // ...and with it, the frozen plan is refused.
    let guard = commands::PlanGuard {
        plan: &plan,
        workspace_path_template: BOOKMARK_TEMPLATE,
        repo_name: "repo",
    };
    assert!(
        matches!(
            commands::check_freshness(
                &ctx,
                &info,
                "feat",
                "default",
                &required,
                true,
                Some(guard),
            )
            .unwrap(),
            commands::Freshness::Changed
        ),
        "a retargeted singular bookmark must refuse the frozen plan"
    );
}

#[test]
fn the_freshness_gate_refuses_when_a_planned_bookmark_moves_to_another_name() {
    let (repo, info) = guard_repo();
    let ctx = repo.ctx();
    let feat_path = repo.tmp().join("feat");
    let plan = plan_bookmarks(
        &repo.ctx(),
        ResolvedOperation::Sync,
        &info,
        "feat",
        "default",
        BOOKMARK_TEMPLATE,
        "repo",
    )
    .expect("planning should succeed");

    // `feat` resolved exactly at planning time. Replacing it with a slash alias
    // keeps a bookmark resolvable for the same derived name, but a *different*
    // one — the executor must not place on a bookmark planning never chose.
    repo.jj_r(repo.root(), &["bookmark", "delete", "--", "feat"]);
    create_bookmark(&repo, "fe/at", &repo.change_id("feat@"));

    let guard = commands::PlanGuard {
        plan: &plan,
        workspace_path_template: BOOKMARK_TEMPLATE,
        repo_name: "repo",
    };
    let required: Vec<(&str, jujutsu::WorkspaceRoot<'_>)> = vec![
        (
            "feat",
            jujutsu::WorkspaceRoot::Resolved(feat_path.as_path()),
        ),
        ("default", jujutsu::WorkspaceRoot::Resolved(repo.root())),
    ];
    assert!(
        matches!(
            commands::check_freshness(
                &ctx,
                &info,
                "feat",
                "default",
                &required,
                true,
                Some(guard),
            )
            .unwrap(),
            commands::Freshness::Changed
        ),
        "a differently-resolved singular bookmark must refuse the frozen plan"
    );
}

#[test]
fn the_freshness_gate_refuses_a_destination_that_has_become_divergent() {
    let (repo, info) = guard_repo();
    let ctx = repo.ctx();
    let feat_path = repo.tmp().join("feat");
    let plan = plan_bookmarks(
        &repo.ctx(),
        ResolvedOperation::Sync,
        &info,
        "feat",
        "default",
        BOOKMARK_TEMPLATE,
        "repo",
    )
    .expect("planning should succeed");
    let dest = info.src_effective_head.clone();

    // Two concurrent rewrites of the destination leave two visible commits
    // sharing its change id.
    let op = repo.jj_r(
        repo.root(),
        &[
            "op",
            "log",
            "--no-graph",
            "-T",
            "id.short()",
            "--limit",
            "1",
        ],
    );
    repo.jj_r(repo.root(), &["describe", "-r", &dest, "-m", "one"]);
    let at_op = format!("--at-operation={op}");
    repo.jj_r(repo.root(), &[&at_op, "describe", "-r", &dest, "-m", "two"]);
    assert_eq!(repo.change_ids(&format!("change_id({dest})")).len(), 2);

    let guard = commands::PlanGuard {
        plan: &plan,
        workspace_path_template: BOOKMARK_TEMPLATE,
        repo_name: "repo",
    };
    let required: Vec<(&str, jujutsu::WorkspaceRoot<'_>)> = vec![
        (
            "feat",
            jujutsu::WorkspaceRoot::Resolved(feat_path.as_path()),
        ),
        ("default", jujutsu::WorkspaceRoot::Resolved(repo.root())),
    ];
    // Two mechanisms refuse here and both are wanted: sync-state detection
    // cannot resolve a divergent change id as a revset symbol, and the guard
    // rejects the destination outright. The gate must refuse either way.
    assert!(
        matches!(
            commands::check_freshness(
                &ctx,
                &info,
                "feat",
                "default",
                &required,
                true,
                Some(guard),
            )
            .unwrap(),
            commands::Freshness::Changed
        ),
        "a divergent destination must refuse the frozen plan"
    );
}

// ---------------------------------------------------------------------------
// Creation preflight (#4): predictable failures refused before any mutation
// ---------------------------------------------------------------------------

use ji::commands::create::{CreateParams, NameHolder, preflight, resolve_workspace_root};
use ji::config::Config;

/// The plan an approved repository hands to creation.
///
/// Built through the real gate — approve every configured template, then let
/// `gate` prove the batch — so the tests exercise the same construction path
/// production does. Leaked because `CreateParams` borrows it and the helpers
/// below build params inline; a few bytes per test process is not worth
/// threading an owner through every call site.
fn approved_plan(config: &Config) -> &'static ji::approvals::ApprovedHookPlan {
    use ji::approvals::{Approvals, Gate, configured_hooks, gate};
    let mut store = Approvals::default();
    store.approve(
        "test-identity",
        configured_hooks(config).into_iter().map(|c| c.template),
    );
    let plan = match gate(config, "test-identity", &store) {
        Gate::Approved(plan) => plan,
        Gate::NeedsApproval { .. } => unreachable!("everything configured was just approved"),
    };
    Box::leak(Box::new(plan))
}

fn create_params<'a>(
    ctx: &'a ji::workspace_link::RepoContext,
    cfg: &'a Config,
    entry: &'a Path,
    ws_path: &'a Path,
    bookmark: &'a str,
) -> CreateParams<'a> {
    CreateParams {
        ctx,
        config: cfg,
        repo_name: "repo",
        bookmark,
        revision: "@",
        entry_ws_root: entry,
        source_ws_root: entry,
        ws_path,
        msg: "",
        hooks: approved_plan(cfg),
        quiet: false,
        source_expect: None,
        contained_in: None,
    }
}

#[test]
fn resolve_workspace_root_normalizes_a_subdirectory_to_its_workspace() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let feat = add_ws(&repo, "feat", &base);
    let nested = feat.join("a").join("b");
    std::fs::create_dir_all(&nested).unwrap();

    // The nearest registered workspace in the canonical ancestry wins, so a
    // directory inside `feat` resolves to that workspace by identity.
    let ctx = repo.ctx();
    let root = resolve_workspace_root(&ctx, &nested).expect("should resolve");
    assert_eq!(
        root.root,
        feat.canonicalize().unwrap(),
        "a subdirectory must normalize to its own workspace root"
    );
    let root = resolve_workspace_root(&ctx, repo.root()).expect("should resolve");
    assert_eq!(root.root, repo.root().canonicalize().unwrap());
}

fn copy_workspace_directory(source: &Path, destination: &Path) {
    std::fs::create_dir(destination).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            copy_workspace_directory(&entry.path(), &target);
        } else {
            assert!(
                kind.is_file(),
                "fixture contains only files and directories"
            );
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn resolve_workspace_root_refuses_when_a_pathless_registration_may_be_nearer() {
    let repo = TestRepo::new();
    let nested = repo.root().join("nested");
    repo.jj(&[
        "workspace",
        "add",
        "--revision",
        "@-",
        "--name",
        "nested",
        nested.to_str().unwrap(),
    ]);
    let ctx = repo.ctx();
    let before_remove = op_head(&repo);
    let saved = repo.tmp().join("saved-nested");
    copy_workspace_directory(&nested, &saved);
    repo.jj(&["workspace", "remove", "nested"]);
    assert!(!nested.exists(), "jj remove must delete the workspace root");
    repo.jj(&["op", "restore", before_remove.single().unwrap().as_str()]);
    std::fs::rename(saved, &nested).unwrap();

    // Restoring the operation restores the registration, not the store's path.
    // The live nested workspace can therefore hide behind a pathless entry.
    let entries = jujutsu::list_workspace_entries(&ctx).unwrap();
    let entry = entries.iter().find(|entry| entry.name == "nested").unwrap();
    assert!(matches!(
        entry.root_state().unwrap(),
        jujutsu::WorkspaceRoot::Unavailable(diagnostic)
            if diagnostic == jujutsu::NO_RECORDED_ROOT
    ));
    let dir = nested.join("subdir");
    std::fs::create_dir(&dir).unwrap();
    let outside = repo.tmp().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let before = op_head(&repo);
    // With an outer match or no identified match at all, the pathless
    // registration may be the container, so neither case permits a guess.
    for candidate in [&dir, &outside] {
        let error = format!("{:#}", resolve_workspace_root(&ctx, candidate).unwrap_err());
        assert!(
            error.contains("cannot establish the nearest workspace"),
            "{error}"
        );
        assert!(error.contains("workspace 'nested'"), "{error}");
        assert!(error.contains(jujutsu::NO_RECORDED_ROOT), "{error}");
    }

    let dest = repo.tmp().join("created");
    let output = repo
        .ji()
        .current_dir(&dir)
        .args(["new", "created", "--path", dest.to_str().unwrap()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("cannot establish the nearest workspace"),
        "{text}"
    );
    assert!(text.contains("workspace 'nested'"), "{text}");
    assert!(text.contains(jujutsu::NO_RECORDED_ROOT), "{text}");
    assert!(!dest.exists(), "refusal must precede workspace creation");
    assert_eq!(
        op_head(&repo),
        before,
        "refusal must precede any workspace snapshot or addition"
    );
}

#[test]
fn resolve_workspace_root_refuses_when_a_relocated_workspace_may_be_nearer() {
    let repo = TestRepo::new();
    let recorded = repo.root().join("nested");
    repo.jj(&[
        "workspace",
        "add",
        "--revision",
        "@-",
        "--name",
        "nested",
        recorded.to_str().unwrap(),
    ]);
    let ctx = repo.ctx();
    let relocated = repo.root().join("nested2");
    std::fs::rename(&recorded, &relocated).unwrap();
    let dir = relocated.join("subdir");
    std::fs::create_dir(&dir).unwrap();
    assert_eq!(
        PathBuf::from(repo.jj_at(&dir, &["workspace", "root", "--ignore-working-copy"])),
        relocated,
        "moving at equal depth preserves the relative repository pointer"
    );
    let entries = jujutsu::list_workspace_entries(&ctx).unwrap();
    let entry = entries.iter().find(|entry| entry.name == "nested").unwrap();
    assert_eq!(entry.path, recorded);
    assert!(!recorded.exists());

    let outside = repo.tmp().join("outside");
    std::fs::create_dir(&outside).unwrap();
    for candidate in [&dir, &outside] {
        let error = format!("{:#}", resolve_workspace_root(&ctx, candidate).unwrap_err());
        assert!(
            error.contains("cannot establish the nearest workspace"),
            "{error}"
        );
        assert!(error.contains("workspace 'nested'"), "{error}");
        assert!(error.contains("absent"), "{error}");
        assert!(
            error.contains(&ji::approvals::render_path(&recorded)),
            "{error}"
        );
    }
}

#[test]
fn resolve_workspace_root_refuses_when_a_recreated_path_hides_a_relocated_workspace() {
    let repo = TestRepo::new();
    let recorded = repo.root().join("nested");
    repo.jj(&[
        "workspace",
        "add",
        "--revision",
        "@-",
        "--name",
        "nested",
        recorded.to_str().unwrap(),
    ]);
    let ctx = repo.ctx();
    let relocated = repo.root().join("nested2");
    std::fs::rename(&recorded, &relocated).unwrap();
    std::fs::create_dir(&recorded).unwrap();
    let dir = relocated.join("subdir");
    std::fs::create_dir(&dir).unwrap();
    assert_eq!(
        PathBuf::from(repo.jj_at(&dir, &["workspace", "root", "--ignore-working-copy"])),
        relocated,
        "the relocated workspace still loads at the same directory depth"
    );

    // Every recorded path identifies a directory, but the replacement is not
    // the workspace that jj discovers from inside the relocated directory.
    let entries = jujutsu::list_workspace_entries(&ctx).unwrap();
    let registered = ctx.registered_roots(entries.iter().map(|entry| entry.path.as_path()));
    assert_eq!(registered.identified.len(), entries.len());
    assert_eq!(
        registered.unresolvable,
        [] as [ji::workspace_link::UnresolvableRoot; 0]
    );
    assert!(!recorded.join(".jj").exists());
    std::fs::write(repo.root().join("pending-outer.txt"), "outer edits").unwrap();
    std::fs::write(relocated.join("pending-nested.txt"), "nested edits").unwrap();
    let before = op_head(&repo);
    let dest = repo.tmp().join("created");
    let output = repo
        .ji()
        .current_dir(&dir)
        .args(["new", "created", "--path", dest.to_str().unwrap()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains(&format!(
            "nearest workspace directory containing {}",
            ji::approvals::render_path(&dir)
        )),
        "{text}"
    );
    assert!(
        text.contains(&ji::approvals::render_path(&relocated)),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "is not the matched registered root {}",
            ji::approvals::render_path(repo.root())
        )),
        "{text}"
    );
    assert!(!text.contains("lack identified roots"), "{text}");
    assert!(!dest.exists(), "refusal must precede workspace creation");
    assert_eq!(
        op_head(&repo),
        before,
        "refusal must precede snapshotting either workspace or adding one"
    );
}

#[test]
fn resolve_workspace_root_proves_the_container_despite_an_absent_registration() {
    let repo = TestRepo::new();
    let gone = add_ws(&repo, "gone", &repo.change_id("@"));
    std::fs::remove_dir_all(gone).unwrap();
    let dir = repo.root().join("subdir");
    std::fs::create_dir(&dir).unwrap();
    let resolved = resolve_workspace_root(&repo.ctx(), &dir).unwrap();
    assert_eq!(resolved.root, repo.root());
    assert!(resolved.advisories.is_empty(), "{resolved:?}");

    let dest = repo.tmp().join("created");
    let output = repo
        .ji()
        .current_dir(&dir)
        .args(["new", "created", "--path", dest.to_str().unwrap()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}");
    assert!(dest.join(".jj").is_dir());
    assert!(!text.contains("workspace 'gone'"), "{text}");
}

fn unresolvable_registered_root(repo: &TestRepo) -> PathBuf {
    let root = add_ws(repo, "unresolvable", &repo.change_id("@"));
    let partner = repo.tmp().join("root-loop-partner");
    std::fs::remove_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(&partner, &root).unwrap();
    std::os::unix::fs::symlink(&root, &partner).unwrap();
    root
}

fn assert_root_advisory_once(text: &str, root: &std::path::Path) {
    assert_eq!(
        text.matches("skipping workspace 'unresolvable'").count(),
        1,
        "{text}"
    );
    assert!(text.contains(&ji::approvals::render_path(root)), "{text}");
    assert!(text.contains("Too many levels of symbolic links"), "{text}");
}

fn new_with_unresolvable_root(subdirectory: bool) {
    let repo = TestRepo::new();
    let root = unresolvable_registered_root(&repo);
    let cwd = if subdirectory {
        repo.root().join("a/b")
    } else {
        repo.root().to_path_buf()
    };
    std::fs::create_dir_all(&cwd).unwrap();
    let dest = repo.tmp().join("created");
    let output = repo
        .ji()
        .current_dir(&cwd)
        .args(["new", "created", "--path", dest.to_str().unwrap()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}");
    assert!(dest.join(".jj").is_dir());
    assert_root_advisory_once(&text, &root);
}

#[test]
fn ji_new_from_a_workspace_root_skips_an_unrelated_unresolvable_root() {
    new_with_unresolvable_root(false);
}

#[test]
fn ji_new_from_a_subdirectory_skips_it_when_the_anchor_proves_the_container() {
    new_with_unresolvable_root(true);
}

#[test]
fn a_skipped_root_advisory_survives_a_failed_creation() {
    for scenario in ["preflight", "hook", "success"] {
        let repo = TestRepo::new();
        repo.commit_file("base.txt", "base", "base");
        let root = unresolvable_registered_root(&repo);
        if scenario == "preflight" {
            repo.jj(&["bookmark", "create", "created"]);
        } else if scenario == "hook" {
            std::fs::create_dir_all(repo.root().join(".config")).unwrap();
            std::fs::write(
                repo.root().join(".config/ji.toml"),
                "[pre-start]\nfail = 'exit 7'\n",
            )
            .unwrap();
            let approved = repo
                .ji()
                .args(["config", "approvals", "add", "--configured", "--yes"])
                .output()
                .unwrap();
            assert!(
                approved.status.success(),
                "{}",
                String::from_utf8_lossy(&approved.stderr)
            );
        }
        let dest = repo.tmp().join("created");
        let output = repo
            .ji()
            .args(["new", "created", "--path", dest.to_str().unwrap()])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stderr);
        assert_root_advisory_once(&text, &root);
        assert_eq!(
            output.status.success(),
            scenario == "success",
            "{scenario}: {text}"
        );
        if scenario == "preflight" {
            assert!(
                text.contains("bookmark") && text.contains("already exists"),
                "{text}"
            );
        } else if scenario == "hook" {
            assert!(text.contains("pre-start hook"), "{text}");
        }
    }
}

#[test]
fn resolve_workspace_root_resolves_a_healthy_non_anchor_workspace() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let healthy = add_ws(&repo, "healthy", &repo.change_id("@"));
    let nested = healthy.join("a/b");
    std::fs::create_dir_all(&nested).unwrap();
    let unresolvable = unresolvable_registered_root(&repo);
    let resolved = resolve_workspace_root(&ctx, &nested).unwrap();
    assert_eq!(resolved.root, healthy);
    assert_root_advisory_once(&resolved.advisories.join("\n"), &unresolvable);
}

#[test]
fn resolve_workspace_root_refuses_when_the_walk_cannot_decide() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let dir = repo.root().join("middle/child");
    std::fs::create_dir_all(&dir).unwrap();
    let marker = repo.root().join("middle/.jj");
    let partner = repo.tmp().join("marker-loop");
    std::os::unix::fs::symlink(&partner, &marker).unwrap();
    std::os::unix::fs::symlink(&marker, &partner).unwrap();
    let root = unresolvable_registered_root(&repo);
    let err = resolve_workspace_root(&ctx, &dir).unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains("cannot establish the nearest workspace"),
        "{text}"
    );
    assert!(text.contains(&ji::approvals::render_path(&root)), "{text}");
}

#[test]
fn resolve_workspace_root_refuses_when_a_nearer_workspace_has_an_unresolvable_spelling() {
    let repo = TestRepo::new();
    let dir = repo.root().join("invocation");
    std::fs::create_dir(&dir).unwrap();
    let ctx = repo.ctx();
    let discovered =
        ji::workspace_link::RepoContext::discover_from_with_env(repo.root(), repo.jj_env())
            .unwrap();
    let retained = ji::workspace_link::RetainedDir::capture(&dir).unwrap();
    let recorded = repo.root().join("nested");
    repo.jj(&[
        "workspace",
        "add",
        "--revision",
        "@-",
        recorded.to_str().unwrap(),
        "--name",
        "nested",
    ]);
    let moved = repo.root().join("relocated");
    std::fs::rename(&recorded, &moved).unwrap();
    let candidate = moved.join("invocation");
    std::fs::rename(&dir, &candidate).unwrap();
    std::os::unix::fs::symlink(&candidate, &dir).unwrap();
    let partner = repo.tmp().join("nested-loop");
    std::os::unix::fs::symlink(&partner, &recorded).unwrap();
    std::os::unix::fs::symlink(&recorded, &partner).unwrap();
    assert!(retained.same_object_at(&dir).unwrap());
    for context in [&ctx, &discovered] {
        context.ensure_current_workspace().unwrap();
        let err = resolve_workspace_root(context, &dir).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("cannot establish the nearest workspace"),
            "{text}"
        );
        assert!(
            text.contains(&ji::approvals::render_path(&recorded)),
            "{text}"
        );
    }
}

fn renamed_parent_workspace(repo: &TestRepo) -> (PathBuf, PathBuf) {
    let parent = repo.tmp().join("w side");
    std::fs::create_dir(&parent).unwrap();
    let recorded = parent.join("ws");
    repo.jj(&[
        "workspace",
        "add",
        "--revision",
        "@-",
        recorded.to_str().unwrap(),
        "--name",
        "ws",
    ]);
    let moved_parent = repo.tmp().join("w side 2");
    std::fs::rename(&parent, &moved_parent).unwrap();
    std::os::unix::fs::symlink(&moved_parent, &parent).unwrap();
    let moved = moved_parent.join("ws");
    let entries = jujutsu::list_workspace_entries(&repo.ctx()).unwrap();
    assert_eq!(
        entries.iter().find(|e| e.name == "ws").unwrap().path,
        recorded
    );
    assert_ne!(recorded, moved);
    (recorded, moved)
}

#[test]
fn the_current_workspace_is_found_through_a_symlink_added_after_registration() {
    let repo = TestRepo::with_layout("r/repo");
    let (_, moved) = renamed_parent_workspace(&repo);
    let output = repo.ji().current_dir(&moved).arg("ls").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.lines()
            .any(|line| line.starts_with('@') && line.contains("ws")),
        "{text}"
    );
    let output = repo
        .ji()
        .current_dir(&moved)
        .args(["close", "--method", "detach"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn closing_the_current_workspace_is_recognised_by_identity() {
    for delete in [false, true] {
        let repo = TestRepo::with_layout("r/repo");
        let (_, moved) = renamed_parent_workspace(&repo);
        let directive = repo.tmp().join("directive");
        let mut command = repo.ji();
        command
            .current_dir(&moved)
            .env("JI_DIRECTIVE_FILE", &directive)
            .args(["close", "--method", "detach", "--source", "ws"]);
        if delete {
            command.arg("--delete-files");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = std::fs::read_to_string(&directive)
            .expect("closing the current workspace writes a cd directive");
        assert!(
            text.contains("cd ") && text.contains(repo.root().to_str().unwrap()),
            "{text}"
        );
    }
}

#[test]
fn create_refuses_a_source_that_is_not_this_repositorys_workspace() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let feat = add_ws(&repo, "feat", &base);
    break_ws_link(&repo, &feat, BreakMode::Dangling);

    // A pending edit in the entry workspace: if anything snapshotted, or if the
    // source were progressed, the operation head would move.
    std::fs::write(repo.root().join("pending.txt"), "pending").unwrap();
    let before = op_head(&repo);

    let cfg = Config::default();
    let dest = repo.tmp().join("from-broken");
    let mut params = create_params(&ctx, &cfg, repo.root(), &dest, "frombroken");
    params.source_ws_root = &feat;
    let err = commands::create::create(&params).expect_err("a broken source must refuse");
    let text = format!("{err:#}");

    assert!(
        text.contains("part of this creation"),
        "unexpected error: {text}"
    );
    assert!(
        text.contains("names a path that does not exist"),
        "the cause must be named: {text}"
    );
    assert!(text.contains("jj workspace"), "and the repair: {text}");
    assert_eq!(
        op_head(&repo),
        before,
        "nothing may be snapshotted or progressed before the refusal"
    );
    assert!(!dest.exists(), "no destination may be created");
}

#[test]
fn create_refuses_a_broken_entry_workspace_even_with_a_healthy_source() {
    // Creation snapshots the entry workspace as well as the source, so assessing
    // only the source would leave a foreign entry workspace snapshotted whenever
    // the user picked a healthy source from elsewhere.
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let entry = add_ws(&repo, "entry", &base);
    let source = add_ws(&repo, "source", &base);
    break_ws_link(&repo, &entry, BreakMode::Dangling);

    std::fs::write(source.join("pending.txt"), "pending").unwrap();
    let before = op_head(&repo);

    let cfg = Config::default();
    let dest = repo.tmp().join("from-healthy");
    let mut params = create_params(&ctx, &cfg, &entry, &dest, "fromhealthy");
    params.source_ws_root = &source;
    let err = commands::create::create(&params).expect_err("a broken entry must refuse");
    let text = format!("{err:#}");
    assert!(
        text.contains("entry workspace"),
        "the entry workspace must be named: {text}"
    );
    assert_eq!(op_head(&repo), before);
    assert!(!dest.exists());
}

/// The advice is a command to run, so it names the workspace, not its part in
/// the creation.
#[test]
fn a_creation_refusal_names_the_registered_workspace_to_forget() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let [healthy, broken] = ["alpha", "beta"].map(|name| add_ws(&repo, name, &base));
    let unregistered = repo.tmp().join("plain");
    std::fs::create_dir(&unregistered).unwrap();
    break_ws_link(&repo, &broken, BreakMode::Dangling);

    let cfg = Config::default();
    let dest = repo.tmp().join("new");
    for (role, bad, advice) in [
        ("source", &broken, Some("`jj workspace forget beta`")),
        ("entry", &broken, Some("`jj workspace forget beta`")),
        ("source", &unregistered, None),
    ] {
        let mut params = create_params(&ctx, &cfg, &healthy, &dest, "new");
        if role == "source" {
            params.source_ws_root = bad;
        } else {
            params.entry_ws_root = bad;
        }
        let err = commands::create::create(&params).expect_err("a broken workspace must refuse");
        let text = format!("{err:#}");
        assert!(text.contains(&format!("the {role} workspace at")), "{text}");
        match advice {
            Some(advice) => assert!(text.contains(advice), "{role}: {text}"),
            None => assert!(!text.contains("workspace forget"), "{role}: {text}"),
        }
    }
}

#[test]
fn resolve_workspace_root_follows_identity_not_the_spelling_it_was_given() {
    // Containment is decided by walking the candidate's ancestors and comparing
    // directory identity, so a nested directory reached through a symlink still
    // resolves to the workspace that really contains it. The case this exists
    // for is an APFS firmlink, where one object has two canonical spellings and
    // a string-prefix test never matches; no fixture can create one, so the
    // property is pinned here through a symlink and at the identity level by
    // `same_object_compares_the_object_not_the_spelling`.
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    let feat = add_ws(&repo, "feat", &base);
    let nested = feat.join("a").join("b");
    std::fs::create_dir_all(&nested).unwrap();

    let link = repo.tmp().join("feat-link");
    std::os::unix::fs::symlink(&feat, &link).unwrap();
    let root = resolve_workspace_root(&ctx, &link.join("a").join("b")).expect("should resolve");
    assert_eq!(root.root, feat.canonicalize().unwrap());
}

#[test]
fn a_destination_that_appeared_before_the_add_is_never_deleted_by_the_unwind() {
    // The edge case at the destination boundary: ji's *own* safety check
    // rejects the creation because something is at the destination, and the
    // unwind must not then recursively delete that something. Ownership is
    // claimed only once the check on the frozen path has passed, so a check
    // that fails leaves no claim to act on.
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let cfg = Config::default();

    // A directory with the user's data in it, sitting where the workspace would
    // go and reached through a symlink, so the preflight's look at the requested
    // spelling and the frozen destination are different places.
    let real = repo.tmp().join("real");
    let victim = real.join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("theirs.txt"), "do not delete").unwrap();
    let link = repo.tmp().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    // The requested spelling points at a *different* place, so the preflight
    // sees nothing there.
    let elsewhere = repo.tmp().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let requested = elsewhere.join("victim");

    let mut params = create_params(&ctx, &cfg, repo.root(), &requested, "victimbm");
    let frozen = link.join("victim");
    params.ws_path = &frozen;

    let err = commands::create::create(&params).expect_err("an occupied destination must refuse");
    assert!(
        format!("{err:#}").contains("already exists"),
        "unexpected error: {err:#}"
    );
    assert!(
        victim.join("theirs.txt").exists(),
        "the unwind must not delete a directory ji did not create"
    );
}

#[test]
fn create_makes_the_missing_parents_of_a_deep_destination() {
    // Parent creation happens inside the validated boundary, not in
    // `jujutsu::create_workspace`; a deep `--path` must still work.
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let cfg = Config::default();
    let dest = repo.tmp().join("deep").join("nest").join("ws");

    let result = commands::create::create(&create_params(&ctx, &cfg, repo.root(), &dest, "deepbm"))
        .expect("a deep destination must still be creatable");
    assert_eq!(result.workspace_name, "ws");
    assert!(dest.join(".jj").is_dir());
    assert!(repo.tmp().join("deep").join("nest").is_dir());
}

#[test]
fn resolve_workspace_root_walks_the_canonical_ancestry_not_the_spelling() {
    // A symlink out of the repository is the case a lexical walk gets wrong:
    // `<repo>/escape/child` resolves to somewhere else entirely, but its
    // *lexical* ancestors still include `<repo>`, so walking those would answer
    // with a workspace that does not contain the directory at all. That answer
    // selects which workspace gets snapshotted and handed to hooks.
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");

    let outside = repo.tmp().join("outside");
    std::fs::create_dir_all(outside.join("child")).unwrap();
    std::os::unix::fs::symlink(&outside, repo.root().join("escape")).unwrap();

    let err = resolve_workspace_root(&ctx, &repo.root().join("escape").join("child"))
        .expect_err("a directory outside every workspace has no answer");
    assert!(
        format!("{err:#}").contains("not inside any workspace"),
        "unexpected error: {err:#}"
    );

    // And a path that simply is not there has no answer either, rather than
    // silently resolving to a lexical parent that does exist.
    let err = resolve_workspace_root(&ctx, &repo.root().join("absent").join("child"))
        .expect_err("a nonexistent candidate has no answer");
    assert!(
        format!("{err:#}").contains("resolving"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn resolve_workspace_root_aborts_rather_than_guessing_the_directory_it_was_given() {
    // Falling back to the path as given when it cannot be canonicalized would
    // let an unreadable candidate pick which workspace gets snapshotted and
    // handed to hooks. A symlink loop is deterministic on macOS, unlike
    // permission bits.
    //
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");

    let looped = repo.tmp().join("loop-a");
    let sibling = repo.tmp().join("loop-b");
    std::os::unix::fs::symlink(&sibling, &looped).unwrap();
    std::os::unix::fs::symlink(&looped, &sibling).unwrap();

    let err = resolve_workspace_root(&ctx, &looped.join("inner"))
        .expect_err("an unresolvable candidate must abort, not fall back to the path as given");
    assert!(
        format!("{err:#}").contains("Too many levels of symbolic links"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn preflight_refuses_a_taken_workspace_name_before_anything_moves() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    add_ws(&repo, "feat", &base);
    let cfg = Config::default();
    // A second workspace whose destination basename is the taken name.
    let clash = repo.tmp().join("other").join("feat");
    std::fs::create_dir_all(clash.parent().unwrap()).unwrap();

    // Leave a pending edit in the entry workspace: if anything snapshotted, the
    // operation head would move.
    std::fs::write(repo.root().join("pending.txt"), "pending").unwrap();
    let before = op_head(&repo);

    let params = create_params(&ctx, &cfg, repo.root(), &clash, "feat2");
    let err = preflight(&params).expect_err("a taken workspace name must be refused");
    assert!(
        format!("{err:#}").contains("already exists"),
        "unexpected error: {err:#}"
    );
    assert_eq!(
        op_head(&repo),
        before,
        "the preflight must run before any snapshot"
    );
}

#[test]
fn preflight_treats_a_dangling_symlink_as_a_pre_existing_destination() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let cfg = Config::default();
    let dest = repo.tmp().join("feat");
    // `Path::exists()` follows the link and reports false; the entry is
    // nonetheless there, and must never let an unwind claim ji created it.
    std::os::unix::fs::symlink(repo.tmp().join("nowhere"), &dest).unwrap();
    assert!(!dest.exists(), "setup: the link must dangle");

    let params = create_params(&ctx, &cfg, repo.root(), &dest, "feat");
    let err = preflight(&params).expect_err("a dangling symlink is a pre-existing entry");
    assert!(
        format!("{err:#}").contains("already exists"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn preflight_refuses_a_destination_whose_name_jj_cannot_derive() {
    use std::os::unix::ffi::OsStrExt;
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let cfg = Config::default();
    // jj derives the workspace name from the last path component and rejects a
    // non-UTF-8 one — after its command setup may already have snapshotted.
    let dest = repo.tmp().join(std::ffi::OsStr::from_bytes(b"bad\xffname"));

    let params = create_params(&ctx, &cfg, repo.root(), &dest, "feat");
    let err = preflight(&params).expect_err("a non-UTF-8 basename must be refused");
    assert!(
        format!("{err:#}").contains("no usable name"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn preflight_reports_a_taken_bookmark_and_a_clean_destination() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@");
    create_bookmark(&repo, "taken", &base);
    let cfg = Config::default();
    let dest = repo.tmp().join("feat");

    let taken = preflight(&create_params(&ctx, &cfg, repo.root(), &dest, "taken"))
        .expect("a taken bookmark is recorded, not raised");
    assert_eq!(taken.bookmark_taken, Some(NameHolder::Bookmark));
    assert_eq!(taken.attempted_name, "feat");
    assert!(taken.destination_absent_at_preflight);

    let free = preflight(&create_params(&ctx, &cfg, repo.root(), &dest, "free"))
        .expect("a free bookmark preflights cleanly");
    assert_eq!(free.bookmark_taken, None);
    assert!(free.destination_absent_at_preflight);
}

// ---------------------------------------------------------------------------
// Recorded creation transaction and the `ji new` unwind (#4)
// ---------------------------------------------------------------------------

use ji::commands::create_unwind::{self, CreationTransaction, HookOutput, StepOutcome};
use ji::operations::{self, SourceProgress};

fn commit_id(repo: &TestRepo, revset: &str) -> String {
    repo.jj_query(repo.root(), revset, "commit_id")
}

fn ws_names(ctx: &ji::workspace_link::RepoContext) -> Vec<String> {
    jujutsu::list_workspace_entries(ctx)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect()
}

/// Create a workspace the way `ji new` does, and record the same transaction
/// `create()` records — the unwind's whole input.
fn create_and_record(
    repo: &TestRepo,
    name: &str,
    revision: &str,
) -> (PathBuf, CreationTransaction) {
    let dest = repo.tmp().join(name);
    std::fs::create_dir(&dest).unwrap();
    let leaf = ji::workspace_link::RetainedDir::capture(&dest).unwrap();
    let (source_progress, added) = operations::create_workspace(
        &repo.ctx(),
        &repo.assessed_default(),
        &repo.assessed_default(),
        revision,
        &leaf,
        &format!("{name} start"),
        None,
        None,
    );
    added.expect("jj workspace add");
    let txn = CreationTransaction {
        ws_path: dest.clone(),
        source_ws: repo.assessed_default(),
        attempted_name: name.to_string(),
        destination_created: true,
        created_parents: Vec::new(),
        destination: ji::workspace_link::RetainedDir::capture(&dest).ok(),
        source: ji::workspace_link::RetainedDir::capture(repo.root()).ok(),
        workspace_added: true,
        registration: create_unwind::RegistrationEvidence::Uncaptured,
        bookmark_created: None,
        source_progress,
        hook_output: HookOutput::NoneToKeep,
    };
    (dest, txn)
}

#[test]
fn creating_from_a_working_head_records_how_to_put_the_source_back() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let before = commit_id(&repo, "@");

    let (_dest, txn) = create_and_record(&repo, "feat", "@");

    let SourceProgress::Progressed {
        restore_commit,
        step,
    } = &txn.source_progress
    else {
        panic!("a non-trivial head must step the source forward: {txn:?}");
    };
    assert_eq!(
        *restore_commit, before,
        "the restore commit must be the exact revision the source sat on"
    );
    let head = step.as_ref().expect("the step must be captured");
    assert_eq!(head.commit_id, commit_id(&repo, "@"));
    let step = head.change_id.as_str();
    assert_eq!(
        step,
        repo.jj_query(repo.root(), "\"default\"@", "change_id"),
        "the captured id must name the source's new working-copy revision"
    );
    assert_eq!(
        repo.jj_query(repo.root(), step, "description"),
        "(ji::step-forward)",
        "the id must be captured before anything rewrites the step"
    );
}

#[test]
fn creating_from_a_trivial_head_records_no_source_movement() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    // A single-word description is trivial, so the junction is @- and the
    // source is never touched.
    repo.jj_new("wip");
    let before = commit_id(&repo, "@");

    let (_dest, txn) = create_and_record(&repo, "feat", "@");

    assert_eq!(txn.source_progress, SourceProgress::NotProgressed);
    assert_eq!(commit_id(&repo, "@"), before);
}

#[test]
fn the_unwind_forgets_the_workspace_removes_it_and_restores_the_source() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let before = commit_id(&repo, "@");

    let (dest, mut txn) = create_and_record(&repo, "feat", "@");
    jujutsu::create_bookmark(&repo.ctx(), "feat", "feat").unwrap();
    txn.registration = create_unwind::RegistrationEvidence::capture(
        &repo.ctx(),
        "feat",
        txn.destination.as_ref().unwrap(),
    )
    .sealed();
    txn.bookmark_created = Some(txn.registration.bookmark("feat"));
    let SourceProgress::Progressed {
        step: Some(step), ..
    } = txn.source_progress.clone()
    else {
        panic!("setup: the source must have been stepped forward");
    };
    let step = step.change_id;

    let report = create_unwind::run_unwind(&repo.ctx(), &txn);

    assert!(
        !report.had_failure(),
        "unwind reported a failure:\n{report}"
    );
    assert!(!dest.exists(), "the destination ji created must be removed");
    assert!(
        !ws_names(&repo.ctx()).contains(&"feat".to_string()),
        "the workspace registration must be forgotten"
    );
    assert!(
        jujutsu::bookmark_target(&repo.ctx(), "feat")
            .unwrap()
            .is_none(),
        "the bookmark ji created must be deleted"
    );
    assert_eq!(
        commit_id(&repo, "\"default\"@"),
        before,
        "the source must be back on the exact revision it was on"
    );
    assert!(
        !repo.rev_exists(&format!("present({step})")),
        "the step ji created must be abandoned"
    );
}

#[test]
fn the_unwind_keeps_a_step_that_gained_work_after_creation() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");

    let (_dest, txn) = create_and_record(&repo, "feat", "@");
    let SourceProgress::Progressed {
        step: Some(step), ..
    } = txn.source_progress.clone()
    else {
        panic!("setup: the source must have been stepped forward");
    };
    let step = step.change_id;
    // The unwind must notice edits still on disk, even without a jj command.
    std::fs::write(repo.root().join("later.txt"), "written after creation").unwrap();

    let report = create_unwind::run_unwind(&repo.ctx(), &txn);

    assert_eq!(repo.change_id("default@"), step, "{report}");
    assert_eq!(
        std::fs::read_to_string(repo.root().join("later.txt")).unwrap(),
        "written after creation"
    );
    assert!(report.to_string().contains("left it alone"), "{report}");
    assert!(
        repo.rev_exists(&format!("present({step})")),
        "the step must survive: abandoning it would discard the user's work"
    );
    assert_eq!(
        repo.jj_query(repo.root(), &step, r#"if(empty, "empty", "has changes")"#),
        "has changes",
        "the user's file must be in the step, which is why it is kept"
    );
}

#[test]
fn the_unwind_never_removes_a_destination_ji_did_not_create() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let (dest, mut txn) = create_and_record(&repo, "feat", "@");
    // jj reuses a pre-existing empty directory, so a successful add proves
    // nothing about who created it.
    txn.destination_created = false;

    let report = create_unwind::run_unwind(&repo.ctx(), &txn);

    assert!(
        dest.exists(),
        "a destination ji did not create must survive the unwind"
    );
    assert!(
        !ws_names(&repo.ctx()).contains(&"feat".to_string()),
        "the registration is still forgotten"
    );
    let step = report
        .steps
        .iter()
        .find(|s| s.name == "destination")
        .expect("the report must account for the destination");
    assert!(
        matches!(&step.outcome, StepOutcome::Skipped(m) if m.contains("already existed")),
        "the report must say why it was kept: {:?}",
        step.outcome
    );
}

#[test]
fn a_described_workspace_commit_survives_the_no_snapshot_forget() {
    // The corrected residue claim: forget auto-abandons the working-copy
    // commit only when it is discardable (empty *and* undescribed),
    // unreferenced, and a head. `jj workspace add --message …` makes it
    // described, so it stays — the unwind promises only that it fabricates no
    // additional snapshot revision.
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let (_dest, txn) = create_and_record(&repo, "feat", "@");
    let described = repo.jj_query(repo.root(), "\"feat\"@", "change_id");

    create_unwind::run_unwind(&repo.ctx(), &txn);

    assert!(
        repo.rev_exists(&format!("present({described})")),
        "a described workspace commit is not discardable, so forget keeps it"
    );

    // The undescribed counterpart is discardable and does go, which is what
    // makes the distinction the message and nothing else.
    let bare = repo.tmp().join("bare");
    std::fs::create_dir(&bare).unwrap();
    let leaf = ji::workspace_link::RetainedDir::capture(&bare).unwrap();
    let (progress, added) = operations::create_workspace(
        &repo.ctx(),
        &repo.assessed_default(),
        &repo.assessed_default(),
        "\"default\"@",
        &leaf,
        "",
        None,
        None,
    );
    added.unwrap();
    let undescribed = repo.jj_query(repo.root(), "\"bare\"@", "change_id");
    let bare_txn = CreationTransaction {
        destination: ji::workspace_link::RetainedDir::capture(&bare).ok(),
        ws_path: bare,
        source_ws: repo.assessed_default(),
        attempted_name: "bare".to_string(),
        destination_created: true,
        created_parents: Vec::new(),
        source: ji::workspace_link::RetainedDir::capture(repo.root()).ok(),
        workspace_added: true,
        registration: create_unwind::RegistrationEvidence::Uncaptured,
        bookmark_created: None,
        source_progress: progress,
        hook_output: HookOutput::NoneToKeep,
    };
    create_unwind::run_unwind(&repo.ctx(), &bare_txn);
    assert!(
        !repo.rev_exists(&format!("present({undescribed})")),
        "an empty, undescribed, unreferenced head is discardable and is abandoned"
    );
}

#[test]
fn a_failure_after_the_step_still_unwinds_it_through_the_create_path() {
    // `jj metaedit --author` rejects a malformed author, which fails *after*
    // `jj new` has already moved the source — the state the recorded
    // transaction exists for, produced by jj rather than by injection.
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let before = commit_id(&repo, "@");
    let cfg = Config {
        ji_author: Some("notanauthor".to_string()),
        ..Config::default()
    };
    let dest = repo.tmp().join("feat");

    let err = commands::create::create(&create_params(&ctx, &cfg, repo.root(), &dest, "feat"))
        .expect_err("a rejected author must fail creation");
    let rendered = format!("{err:#}");

    assert!(
        rendered.contains("step source workspace forward"),
        "the trigger must be reported: {rendered}"
    );
    assert!(
        rendered.contains("unwound the partial workspace creation"),
        "the unwind must be reported alongside it: {rendered}"
    );
    assert_eq!(
        commit_id(&repo, "\"default\"@"),
        before,
        "the source must be back where it was"
    );
    assert!(!dest.exists(), "no workspace directory may be left behind");
    assert_eq!(
        ws_names(&repo.ctx()),
        vec!["default".to_string()],
        "nothing may be left registered"
    );
    // Re-running is the point of the unwind.
    let cfg = Config::default();
    commands::create::create(&create_params(&ctx, &cfg, repo.root(), &dest, "feat"))
        .expect("creation must be retryable after the unwind");
}

/// A config whose `[pre-start]` runs one shell command, plus optional templates.
fn hook_config(pre_start: &str, templates: &[(&str, &str)]) -> Config {
    let mut cfg = Config {
        pre_start: std::collections::BTreeMap::new(),
        ..Config::default()
    };
    cfg.pre_start
        .insert("check".to_string(), pre_start.to_string());
    for (path, content) in templates {
        cfg.templates
            .insert((*path).to_string(), (*content).to_string());
    }
    cfg
}

#[test]
fn a_pre_start_hook_that_fails_immediately_leaves_no_workspace() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let before = commit_id(&repo, "@");
    let cfg = hook_config("exit 1", &[]);
    let dest = repo.tmp().join("feat");

    let err = commands::create::create(&create_params(&ctx, &cfg, repo.root(), &dest, "feat"))
        .expect_err("a failing pre-start hook must fail creation on the CLI");
    let rendered = format!("{err:#}");

    assert!(
        rendered.contains("pre-start hook"),
        "the trigger must be named: {rendered}"
    );
    assert!(
        !dest.exists(),
        "the destination must be removed: {rendered}"
    );
    assert_eq!(
        ws_names(&repo.ctx()),
        vec!["default".to_string()],
        "the registration must be forgotten"
    );
    assert_eq!(
        commit_id(&repo, "\"default\"@"),
        before,
        "the source must be restored"
    );

    // The acceptance criterion: running it again just works.
    let cfg = Config::default();
    commands::create::create(&create_params(&ctx, &cfg, repo.root(), &dest, "feat"))
        .expect("creation must be retryable once the hook is fixed");
}

#[test]
fn a_pre_start_hook_that_wrote_before_failing_keeps_its_output() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let before = commit_id(&repo, "@");
    let cfg = hook_config("echo output > hook-note.txt; exit 1", &[]);
    let dest = repo.tmp().join("feat");

    let err = commands::create::create(&create_params(&ctx, &cfg, repo.root(), &dest, "feat"))
        .expect_err("a failing pre-start hook must fail creation on the CLI");
    let rendered = format!("{err:#}");

    assert!(
        dest.join("hook-note.txt").exists(),
        "what the hook wrote must survive: {rendered}"
    );
    assert!(
        rendered.contains("a pre-start hook changed it before failing"),
        "the report must say why the destination was kept: {rendered}"
    );
    assert_eq!(
        ws_names(&repo.ctx()),
        vec!["default".to_string()],
        "the registration is still forgotten"
    );
    assert_eq!(
        commit_id(&repo, "\"default\"@"),
        before,
        "the source is still restored"
    );
}

#[test]
fn a_pre_start_hook_that_only_changes_a_mode_still_loses_the_destination() {
    // The documented blind spot of the limited inventory, asserted in the
    // direction the contract actually specifies: no mode is recorded, so this
    // reads as "left nothing behind" and the destination goes.
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let cfg = hook_config(
        "chmod +x script.sh; exit 1",
        &[("script.sh", "#!/bin/sh\n")],
    );
    let dest = repo.tmp().join("feat");

    commands::create::create(&create_params(&ctx, &cfg, repo.root(), &dest, "feat"))
        .expect_err("the hook still fails creation");

    assert!(
        !dest.exists(),
        "a mode-only change is not detected, so the destination is removed"
    );
}

#[test]
fn the_tui_keeps_the_workspace_when_a_pre_start_hook_fails() {
    // The TUI unwinds only through `jj workspace add`; past that it keeps the
    // workspace and reports the failure.
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let cfg = hook_config("exit 1", &[]);
    let dest = repo.tmp().join("feat");
    let mut params = create_params(&ctx, &cfg, repo.root(), &dest, "feat");
    params.quiet = true;

    let result = commands::create::create(&params).expect("the TUI keeps the workspace");

    assert!(dest.exists(), "the workspace directory must remain");
    assert!(
        ws_names(&repo.ctx()).contains(&"feat".to_string()),
        "the workspace must stay registered"
    );
    assert!(
        result.warnings.iter().any(|w| w.contains("pre-start")),
        "the failure must be reported rather than swallowed: {:?}",
        result.warnings
    );
}

#[test]
fn a_bookmark_failure_unwinds_on_the_cli_and_is_only_reported_in_the_tui() {
    let repo = TestRepo::new();
    let recorder = repo.env.jj_recorder();
    let ctx = ji::workspace_link::RepoContext::discover_from_with_env(
        repo.root(),
        jujutsu::JjEnv::exact(recorder.env_map().clone(), repo.env.tmp_dir().to_path_buf()),
    )
    .unwrap();
    repo.commit_file("base.txt", "base", "base revision");
    let before = commit_id(&repo, "@");
    let cfg = Config::default();
    let dest = repo.tmp().join("feat");

    // ji refuses whitespace before the add, keeping a mistyped name retryable.
    let early = commands::create::create(&create_params(
        &ctx,
        &cfg,
        repo.root(),
        &repo.tmp().join("early"),
        "bad name",
    ))
    .expect_err("whitespace is refused before the add");
    assert!(
        format!("{early:#}").contains("jj can parse"),
        "unexpected error: {early:#}"
    );
    assert!(
        !repo.tmp().join("early").exists(),
        "nothing may be created before that refusal"
    );

    // Both surfaces reach the bookmark command after a successful add.
    recorder.respond_times(
        &["bookmark", "create"],
        0,
        2,
        1,
        "",
        "Error: fixture bookmark failure\n",
    );
    let err = commands::create::create(&create_params(&ctx, &cfg, repo.root(), &dest, "feat"))
        .expect_err("bookmark creation fails after the add");
    let rendered = format!("{err:#}");
    assert!(
        rendered.contains("create bookmark") && rendered.contains("fixture bookmark failure"),
        "the trigger must be named: {rendered}"
    );
    // The destination is **kept**. A dispatched mutation that errored means ji
    // cannot tell what it did, so the registration is no longer provably this
    // attempt's, and `jj workspace forget` takes only a name. Forgetting anyway
    // is the hole the fingerprint exists to close, so the workspace stays and
    // the report says why. Names ji *can* screen before dispatch (empty,
    // whitespace, control characters) still fail early and stay fully
    // retryable, as the case above pins.
    assert!(
        dest.exists(),
        "an unproved registration is not forgotten by name"
    );
    assert!(
        rendered.contains("workspace 'feat' is still registered at ")
            && rendered.contains("the bookmark creation failed part-way"),
        "and the user is told exactly why: {rendered}"
    );
    assert_eq!(
        commit_id(&repo, "\"default\"@"),
        before,
        "the source is still restored"
    );

    // Its own destination: the CLI run above leaves its workspace
    // registered, so reusing that name would collide in the preflight.
    let tui_dest = repo.tmp().join("feat2");
    let mut params = create_params(&ctx, &cfg, repo.root(), &tui_dest, "feat2");
    params.quiet = true;
    let result = commands::create::create(&params).expect("the TUI keeps the workspace");
    assert!(tui_dest.exists(), "the TUI keeps the workspace");
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("fixture bookmark failure")),
        "the bookmark failure must be reported, not swallowed: {:?}",
        result.warnings
    );
}

#[test]
fn a_template_failure_unwinds_on_the_cli_and_is_only_reported_in_the_tui() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    repo.commit_file("base.txt", "base", "base revision");
    let mut cfg = Config::default();
    // A key that would write outside the workspace: refused by ji, after the
    // workspace has already been created.
    cfg.templates
        .insert("../escape.txt".to_string(), "no".to_string());
    let dest = repo.tmp().join("feat");

    let err = commands::create::create(&create_params(&ctx, &cfg, repo.root(), &dest, "feat"))
        .expect_err("an escaping template key must fail creation on the CLI");
    let rendered = format!("{err:#}");
    assert!(
        rendered.contains("write templates"),
        "the trigger must be named: {rendered}"
    );
    assert!(!dest.exists(), "the CLI unwinds: {rendered}");

    let mut params = create_params(&ctx, &cfg, repo.root(), &dest, "feat");
    params.quiet = true;
    let result = commands::create::create(&params).expect("the TUI keeps the workspace");
    assert!(dest.exists(), "the TUI keeps the workspace");
    assert!(
        result.warnings.iter().any(|w| w.contains("escape.txt")),
        "the template failure must be reported: {:?}",
        result.warnings
    );
}

/// A description differing from ji's own only in trailing blank lines must not
/// read back as ji's own.
///
/// `step_abandon_decision` compares descriptions for exact equality before
/// abandoning a revision, and `revision_facts` is where that comparison's input
/// is produced. Trimming *every* trailing newline would turn
/// `"(ji::step-forward)\n\n"` into `"(ji::step-forward)"`, indistinguishable
/// from the untouched original. Exactly one trailing newline is jj's own
/// `complete_newline` normalization and is the only one stripped.
///
/// `jj describe --stdin` is the route that reaches this: `--message` normalizes
/// the extra newline away, `--stdin` preserves it.
#[test]
fn revision_facts_keeps_a_description_apart_from_its_blank_line_variant() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "base");
    repo.jj_new("(ji::step-forward)");

    let change_id = repo.jj_query(repo.root(), "@", "change_id");
    let plain = ji::jujutsu::revision_facts(&repo.ctx(), &change_id)
        .expect("reading revision facts")
        .expect("the revision is visible");
    assert_eq!(
        plain.description, "(ji::step-forward)",
        "jj's own trailing newline is normalization, not content"
    );

    describe_raw(&repo, "(ji::step-forward)\n\n");

    let redescribed = ji::jujutsu::revision_facts(&repo.ctx(), &change_id)
        .expect("reading revision facts")
        .expect("the revision is visible");
    assert_ne!(
        redescribed.description, plain.description,
        "a blank line the user added must survive to the abandon predicate"
    );
    assert_eq!(redescribed.description, "(ji::step-forward)\n");
}

fn describe_raw(repo: &TestRepo, description: &str) {
    let input = repo.tmp().join("description.txt");
    std::fs::write(&input, description).unwrap();
    let out = repo
        .env
        .jj_cmd(repo.root(), &["describe", "--stdin", "--quiet"])
        .stdin_file(&input)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ls_description_columns_show_escaped_first_lines_and_empty_placeholder() {
    let repo = TestRepo::new();
    describe_raw(&repo, "title\x1e\x1f\\path\n\nbody\n");
    let scratch = repo.tmp().join("scratch");
    repo.jj(&[
        "workspace",
        "add",
        "--revision",
        "@-",
        scratch.to_str().unwrap(),
        "--name",
        "scratch",
    ]);

    let output = repo.ji().arg("ls").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let rows: Vec<_> = stdout.lines().collect();
    assert_eq!(rows.len(), 2, "one line per workspace: {stdout:?}");
    assert!(
        stdout.chars().all(|c| c == '\n' || !c.is_control()),
        "only row-separating newlines may be raw controls: {stdout:?}"
    );
    let described = rows
        .iter()
        .find(|row| row.split_whitespace().nth(1) == Some("default"))
        .unwrap();
    assert!(
        described.ends_with(r"title\u{1e}\u{1f}\\path"),
        "only the escaped first line belongs in the column: {described:?}"
    );
    let undescribed = rows
        .iter()
        .find(|row| row.split_whitespace().nth(1) == Some("scratch"))
        .unwrap();
    assert!(
        undescribed.ends_with("(no description)"),
        "an undescribed workspace needs the placeholder: {undescribed:?}"
    );
}

#[test]
fn revision_facts_keeps_workspace_names_with_spaces() {
    let repo = TestRepo::new();
    add_ws(&repo, "a b", "@");
    let id = repo.change_id(r#""a b"@"#);
    let facts = jujutsu::revision_facts(&repo.ctx(), &id).unwrap().unwrap();
    assert_eq!(facts.working_copies, ["a b"]);
}

#[test]
fn workspaces_in_descendants_keeps_workspace_names_with_spaces() {
    let repo = TestRepo::new();
    add_ws(&repo, "a b", "@");
    assert_eq!(
        jujutsu::workspaces_in_descendants(&repo.ctx(), r#""a b"@"#).unwrap(),
        ["a b"]
    );
}

#[test]
fn revision_facts_zero_records_is_none() {
    let repo = TestRepo::new();
    assert!(
        jujutsu::revision_facts(&repo.ctx(), &"k".repeat(32))
            .unwrap()
            .is_none()
    );
}

#[test]
fn graph_default_template_is_cached_per_session_and_at_operation_still_works() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base");
    let base = repo.change_id("@");
    repo.env
        .add_config("templates.log = '\"SESSION \" ++ description'\n");
    let ctx = repo.ctx();
    let old_op = jujutsu::require_single_op_head(&ctx).unwrap();
    let cloned = ctx.clone();
    let (first, _) = jujutsu::log_graph_with_heads(&ctx, None).unwrap();
    assert!(first.contains("SESSION"));
    repo.env
        .add_config("templates.log = '\"CHANGED \" ++ description'\n");
    repo.jj_new("newer");
    let head = repo.change_id("@");
    let (current, heads) = jujutsu::log_graph_with_heads(&cloned, None).unwrap();
    assert!(current.contains("SESSION"));
    assert!(!current.contains("CHANGED"));
    assert!(heads.iter().flatten().any(|id| id == &head));
    let (old, heads) = jujutsu::log_graph_at_operation(&ctx, &old_op, None).unwrap();
    assert!(old.contains("SESSION"));
    assert!(!old.contains("newer"));
    assert!(heads.iter().flatten().any(|id| id == &base));
    assert!(!heads.iter().flatten().any(|id| id == &head));
    assert!(!old.contains("ji_change_id"));
}

fn assert_empty_graph_template(ji_config: Option<&str>, jj_config: &str) {
    let repo = TestRepo::new();
    repo.jj(&["describe", "--message", "base"]);
    repo.jj_new("head");
    let expected_ids = [repo.change_id("@"), repo.change_id("@-")];
    repo.env.add_config(
        "revsets.log = '@ | @-'\ntemplates.log_node = '\"{\"'\nui.log-word-wrap = false\n",
    );
    repo.env.add_config(jj_config);
    if let Some(doc) = ji_config {
        std::fs::create_dir(repo.root().join(".config")).unwrap();
        std::fs::write(repo.root().join(".config/ji.toml"), doc).unwrap();
    }
    let ctx = repo.ctx();
    let config = ji::config::load_config(&ctx).unwrap();
    let (graph, heads) =
        jujutsu::log_graph_with_heads(&ctx, config.log_template.as_deref()).unwrap();

    let expected = repo
        .env
        .jj_cmd(
            repo.root(),
            &[
                "--color",
                "always",
                "--ignore-working-copy",
                "log",
                "--template",
                "",
            ],
        )
        .output()
        .unwrap();
    assert!(
        expected.status.success(),
        "{}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let expected = String::from_utf8(expected.stdout).unwrap();
    // jj pads the node prefix before a nonempty template. Removing the marker
    // leaves invisible trailing spaces, so compare the visible line contents.
    assert_eq!(
        graph.lines().map(str::trim_end).collect::<Vec<_>>(),
        expected.lines().map(str::trim_end).collect::<Vec<_>>()
    );
    assert!(
        !graph.contains(r#"{"ji_"#),
        "transport marker reached the display"
    );
    assert_eq!(graph.lines().count(), heads.len());
    let mut nodes = 0;
    let mut current = None;
    for (line, head) in graph.lines().zip(&heads) {
        if line.contains('{') {
            current = Some(expected_ids[nodes].as_str());
            nodes += 1;
        }
        assert_eq!(head.as_deref(), current, "line: {line:?}");
    }
    assert_eq!(nodes, 2, "the empty template must still render both nodes");
}

#[test]
fn graph_empty_ji_log_template_preserves_nodes_and_mapping() {
    for blank in ["", " \t\n"] {
        let doc = format!("log-template = {}\n", serde_json::to_string(blank).unwrap());
        assert_empty_graph_template(Some(&doc), "");
    }
}

#[test]
fn graph_empty_jj_log_template_preserves_nodes_and_mapping() {
    for blank in ["", " \t\n"] {
        let doc = format!(
            "templates.log = {}\n",
            serde_json::to_string(blank).unwrap()
        );
        assert_empty_graph_template(None, &doc);
    }
}

#[test]
fn chain_safety_keeps_the_whitespace_only_description_predicate() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base");
    let id = repo.change_id("@");
    for (description, at_risk) in [("word", false), (" \t\n", true)] {
        describe_raw(&repo, description);
        assert_eq!(
            ji::jj_utils::check_chain_safety(&repo.ctx(), &[&id], None).unwrap(),
            if at_risk { vec![id.clone()] } else { vec![] }
        );
        assert_eq!(
            jujutsu::revision_descriptions(&repo.ctx(), &id).unwrap(),
            [(id.clone(), description.trim_end().to_string())]
        );
    }
}

#[test]
fn revision_descriptions_cannot_be_forged_with_a_real_change_id() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base");
    let base = repo.change_id("@");
    repo.jj_new("head");
    let head = repo.change_id("@");
    let description = format!("real work\x1e{base}\x1fforged heading");
    describe_raw(&repo, &description);
    assert_eq!(
        jujutsu::revision_descriptions(&repo.ctx(), "@ | @-").unwrap(),
        [(head, description), (base, "base".into())]
    );
}

#[test]
fn revision_facts_preserves_local_remote_and_tag_references() {
    let repo = TestRepo::colocated();
    repo.commit_file("base.txt", "base", "base");
    let base = repo.change_id("@");
    repo.jj(&["bookmark", "create", "local", "moved"]);
    repo.jj_new("next");
    let remote = TestRepo::new();
    remote.jj(&[
        "git",
        "remote",
        "add",
        "origin",
        repo.root().to_str().unwrap(),
    ]);
    remote.jj(&["git", "fetch"]);
    remote.jj(&["bookmark", "track", "local@origin", "moved@origin"]);
    remote.jj(&["new", "local@origin", "--message", "next"]);
    remote.jj(&["bookmark", "set", "moved", "--revision", "@"]);
    remote.jj(&["tag", "set", "tagged", "--revision", &base]);
    let expected = remote.jj_query(remote.root(), &base, r#"bookmarks ++ " " ++ tags"#);
    assert!(expected.contains("local"));
    assert!(expected.contains("moved@origin"));
    assert!(expected.contains("tagged"));
    let facts = jujutsu::revision_facts(&remote.ctx(), &base)
        .unwrap()
        .unwrap();
    assert_eq!(facts.refs, expected.split_whitespace().collect::<Vec<_>>());
}

/// JSON transport preserves delimiters as content for the abandon predicate.
#[test]
fn revision_facts_preserves_a_description_carrying_the_record_delimiter() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "base");
    repo.jj_new("(ji::step-forward)");
    let change_id = repo.change_id("@");
    describe_raw(&repo, "(ji::step-forward)\n\x1e\n");
    let facts = jujutsu::revision_facts(&repo.ctx(), &change_id)
        .unwrap()
        .unwrap();
    assert_eq!(facts.description, "(ji::step-forward)\n\x1e");
}

// ---------------------------------------------------------------------------
// Hook variables: what is emitted vs what is declared
// ---------------------------------------------------------------------------

/// `hooks::PATH_VARS`/`HOOK_VARS` and the keys `jujutsu::path_vars`/`hook_vars`
/// actually insert are two independent lists of the same names; this pins them
/// together.
///
/// Nothing else observes the emitters: `hooks::validate_template` checks a
/// template's *names against the static list*, and
/// `hook_vars_superset_of_path_vars` compares the two statics to each other, so
/// a rename on the emitting side (`vars.insert("repo".into(), …)` becoming
/// `"ctx"`) would pass both. Because `hooks::expand` leaves an unknown
/// `{{ … }}` literal rather than erroring, ji's own default
/// `workspace-path` of `"../{{ repo }}.{{ bookmark }}"` would then create a
/// directory named `{{ repo }}.feat`.
///
/// Set equality in both directions: a missing key is a
/// variable the docs promise and expansion drops, and an extra key is one
/// expansion substitutes while `validate_template` warns it is unknown.
#[test]
fn the_emitted_hook_variables_are_exactly_the_declared_ones() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "base");
    let ctx = repo.ctx();

    let path = jujutsu::path_vars(&ctx, "feat/x", "myrepo");
    let path_keys: Vec<&str> = path.keys().map(String::as_str).collect();
    let mut declared_path: Vec<&str> = ji::hooks::PATH_VARS.to_vec();
    declared_path.sort_unstable();
    assert_eq!(
        path_keys, declared_path,
        "path_vars must emit exactly the variables PATH_VARS declares"
    );

    let hook = jujutsu::hook_vars(&ctx, repo.root(), "default", "feat/x", "myrepo")
        .expect("hook_vars against a live repository");
    let hook_keys: Vec<&str> = hook.keys().map(String::as_str).collect();
    let mut declared_hook: Vec<&str> = ji::hooks::HOOK_VARS.to_vec();
    declared_hook.sort_unstable();
    assert_eq!(
        hook_keys, declared_hook,
        "hook_vars must emit exactly the variables HOOK_VARS declares"
    );

    // The user-visible half: ji's own default `workspace-path` must expand to a
    // real path, not to a directory literally named `{{ repo }}.feat-x`.
    let expanded = ji::hooks::expand(&Config::default().workspace_path, &path);
    assert!(
        !expanded.contains("{{"),
        "the default workspace-path template left a placeholder unexpanded: {expanded}"
    );
    assert!(
        expanded.ends_with("myrepo.feat-x"),
        "expected the repo and sanitized bookmark in the expansion, got: {expanded}"
    );
}

/// The disk walk must neither descend a symlink nor count one.
///
/// The walk classifies entries with `symlink_metadata`. `is_dir()` and
/// `is_file()` both follow symlinks, so an untracked link could make this
/// workspace-only walk descend outside the workspace or report a file that is
/// not in it. A symlink is neither a directory nor a file here, matching how
/// the tracked half treats mode-120000 entries.
///
/// The link targets sit outside the workspace, so descending shows up as
/// foreign paths in `disk_only` rather than as a subtler miscount.
#[test]
fn the_stale_disk_walk_neither_descends_nor_counts_a_symlink() {
    let repo = TestRepo::new();
    repo.commit_file("tracked.txt", "content", "base");

    let outside = repo.root().parent().unwrap().join("outside");
    std::fs::create_dir_all(outside.join("nested")).unwrap();
    std::fs::write(outside.join("nested").join("secret.txt"), "not ours").unwrap();
    std::fs::write(outside.join("loose.txt"), "also not ours").unwrap();

    // An untracked *file* really is reported, so the assertions below are about
    // symlinks specifically and not about the walk finding nothing at all.
    std::fs::write(repo.root().join("untracked.txt"), "mine").unwrap();
    std::os::unix::fs::symlink(outside.join("nested"), repo.root().join("dirlink")).unwrap();
    std::os::unix::fs::symlink(outside.join("loose.txt"), repo.root().join("filelink")).unwrap();

    let diff = jujutsu::stale_workspace_diff(&repo.ctx(), &repo.assessed_default()).unwrap();

    assert!(
        diff.disk_only.contains(&"untracked.txt".to_string()),
        "the control: an ordinary untracked file is still reported: {:?}",
        diff.disk_only
    );
    assert!(
        !diff.disk_only.iter().any(|p| p.contains("secret.txt")),
        "descending a symlinked directory would report a file outside the workspace: {:?}",
        diff.disk_only
    );
    assert!(
        !diff.disk_only.contains(&"filelink".to_string()),
        "a symlink is not a file of this workspace and must not be counted: {:?}",
        diff.disk_only
    );
    assert!(
        !diff.disk_only.contains(&"dirlink".to_string()),
        "nor counted as one when it points at a directory: {:?}",
        diff.disk_only
    );
}

/// Operation-log delimiters in hostile bytes, end to end, through the field a
/// real jj can be made to carry them in: `attributes`, which records the
/// creating command's whole argv. A user who types a control byte into a
/// commit message puts one there verbatim. Interpolated raw, a `\x1e` would
/// forge a record boundary and a `\x1f` split one, and the forged record's
/// "id" would be whatever text preceded the delimiter, handed to
/// `jj op restore` unvalidated.
///
/// Not the operation *description*: jj writes those itself and escapes every
/// ASCII control character in the symbols it interpolates, so no known `jj`
/// command puts raw delimiters there. `json()` on that field is defense in
/// depth.
///
/// The assertion is a count: ji must see exactly the operations jj reports, no
/// more (nothing manufactured) and no fewer (nothing split away and dropped).
#[test]
fn an_operation_argv_holding_delimiters_neither_splits_nor_forges_a_record() {
    let repo = TestRepo::new();

    // Both delimiters, each followed by a plausible forged record: the shape
    // that would manufacture a record under a raw template.
    let hostile = format!(
        "hostile{}{}{}{}",
        '\u{1f}',
        "z".repeat(32),
        '\u{1e}',
        "forged\u{1f}true"
    );
    repo.jj(&["describe", "--message", &hostile]);

    let ops = jujutsu::op_log(&repo.ctx(), 200).expect("the log parses");

    // jj's own count, asked for with a template that cannot itself be split.
    let counted = repo
        .jj(&[
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "--limit",
            "200",
            "--template",
            r#""x\n""#,
        ])
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count();
    assert_eq!(
        ops.len(),
        counted,
        "ji must see exactly the operations jj reports — a forged record adds one, \
         a split record loses one"
    );

    // Every id ji would hand to `jj op restore` is one jj recognizes. A
    // synthesized id is not, and `OpHeadId` is what makes that checkable at all.
    let known: Vec<String> = repo
        .jj(&[
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "--limit",
            "200",
            "--template",
            r#"id ++ "\n""#,
        ])
        .lines()
        .map(str::to_string)
        .filter(|l| !l.is_empty())
        .collect();
    for op in &ops {
        assert!(
            known.contains(&op.id.to_string()),
            "{} is not an operation this repository has: {known:?}",
            op.id
        );
    }

    // And the hostile bytes really did reach ji, rather than the count above
    // being achieved by jj discarding them. They arrive in `attributes`, which
    // is why that field is parsed even though nothing renders it: jj records
    // the creating command's whole argv there, so a control byte the user typed
    // into a commit message is a control byte in an operation-log field.
    assert!(
        ops.iter().any(|op| op.attributes.contains(&hostile)),
        "the operation's attributes must carry the whole argv, delimiters \
         included: {:?}",
        ops.iter().map(|o| &o.attributes).collect::<Vec<_>>()
    );
}

fn rebase_transfer_params<'a>(
    ctx: &'a ji::workspace_link::RepoContext,
    repo: &'a TestRepo,
    feat: &'a std::path::Path,
) -> commands::transfer::TransferParams<'a> {
    commands::transfer::TransferParams {
        ctx,
        source_name: "feat",
        source_path: feat,
        target_name: "default",
        target_path: repo.root(),
        method: TransferMethod::Rebase,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: false,
    }
}

/// A user alias redefining `roots()` must not change which revisions a rebase
/// moves: the computed source set is resolved by an isolated read first.
#[test]
fn a_redefined_roots_alias_cannot_retarget_a_transfer_rebase() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    repo.jj_new("M1");
    repo.commit_file("target.txt", "target", "M1: target work");
    let target = repo.change_id("default@");
    repo.env
        .add_config("[revset-aliases]\n'roots(x)' = 'none()'\n");
    commands::transfer::transfer(&rebase_transfer_params(&ctx, &repo, &feat))
        .expect("the rebase must succeed");
    assert!(
        repo.rev_exists(&format!("{target} & ::feat@")),
        "the source chain must land on the target"
    );
}

/// A bookmark named like a change id could capture a bare-id operand, so an
/// operation refuses before its first mutation.
#[test]
fn an_id_shaped_bookmark_refuses_before_any_mutation() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    repo.jj_new("M1");
    repo.commit_file("target.txt", "target", "M1: target work");
    let target = repo.change_id("default@");
    let shaped = "k".repeat(32);
    repo.jj(&["bookmark", "create", "--revision", "@-", &shaped]);
    let Err(err) = commands::transfer::transfer(&rebase_transfer_params(&ctx, &repo, &feat)) else {
        panic!("an id-shaped bookmark must refuse the transfer");
    };
    assert!(format!("{err:#}").contains(&shaped), "{err:#}");
    assert!(
        !repo.rev_exists(&format!("{target} & ::feat@")),
        "nothing may be rebased"
    );
}

// ---------------------------------------------------------------------------
// Repo/workspace config layers: the guard for what read isolation cannot drop
// ---------------------------------------------------------------------------

fn seed_repo_layer(repo: &TestRepo, doc: &str) {
    let repo_dir = repo.ctx().repo_dir().unwrap().to_path_buf();
    repo.env
        .seed_secure_config(&repo_dir, ji_test_support::SecureScope::Repo, doc);
}

fn ji_ls(repo: &TestRepo) -> std::process::Output {
    repo.ji()
        .arg("ls")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run ji ls")
}

/// The seeding helper writes the entry jj itself loads: the alias applies, and
/// jj repairs nothing (the store keeps exactly the seeded entry).
#[test]
fn the_seeded_entry_is_the_one_jj_loads() {
    let repo = TestRepo::new();
    seed_repo_layer(&repo, "[template-aliases]\nempty = \"false\"\n");
    let rendered = repo.jj(&[
        "log",
        "--no-graph",
        "--revision",
        "@",
        "--template",
        r#"json({"bare" => empty, "method" => self.empty()})"#,
    ]);
    assert_eq!(rendered, r#"{"bare":false,"method":true}"#);
    repo.env.assert_isolated_store_unallocated();
}

#[test]
fn a_repo_layer_alias_shadowing_empty_refuses_with_the_file_named() {
    let repo = TestRepo::new();
    seed_repo_layer(&repo, "[template-aliases]\nempty = \"false\"\n");
    let err = ji::config_layers::refuse_shadowing_aliases(&repo.ctx())
        .expect_err("a shadowing repo-layer alias must refuse");
    let text = format!("{err:#}");
    assert!(
        text.contains("template-aliases.empty redefines `empty`, which ji relies on")
            && text.contains("/jj/repos/")
            && text.contains("config.toml"),
        "{text}"
    );
    let out = ji_ls(&repo);
    assert!(!out.status.success(), "ji must refuse at anchor");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("redefines `empty`"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_repo_layer_trunk_alias_is_allowed() {
    let repo = TestRepo::new();
    seed_repo_layer(&repo, "[revset-aliases]\n\"trunk()\" = \"root()\"\n");
    ji::config_layers::refuse_shadowing_aliases(&repo.ctx()).expect("trunk() is not ji's");
    let out = ji_ls(&repo);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// jj loads `config.toml` even without the entry's metadata (it regenerates
/// the metadata), so the guard must not depend on it.
#[test]
fn a_store_entry_without_metadata_is_still_scanned() {
    let repo = TestRepo::new();
    seed_repo_layer(&repo, "[revset-aliases]\n\"heads(x)\" = \"none()\"\n");
    let entries: Vec<_> = std::fs::read_dir(repo.env.home().join(".config/jj/repos"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    std::fs::remove_file(entries[0].join("metadata.binpb")).unwrap();
    let err = ji::config_layers::refuse_shadowing_aliases(&repo.ctx())
        .expect_err("the alias still loads");
    assert!(format!("{err:#}").contains("redefines `heads`"), "{err:#}");
}

/// With no `config-id`, jj migrates a legacy in-repo `config.toml`, so the
/// guard reads that too.
#[test]
fn a_legacy_repo_config_is_scanned() {
    let repo = TestRepo::new();
    let repo_dir = repo.ctx().repo_dir().unwrap().to_path_buf();
    std::fs::write(
        repo_dir.join("config.toml"),
        "[template-aliases]\ndescription = \"'x'\"\n",
    )
    .unwrap();
    let err = ji::config_layers::refuse_shadowing_aliases(&repo.ctx())
        .expect_err("a legacy alias must refuse");
    assert!(
        format!("{err:#}").contains("redefines `description`"),
        "{err:#}"
    );
}

/// A secondary workspace's own layer is read by the operation that involves
/// it, before anything moves.
#[test]
fn a_workspace_layer_alias_refuses_an_operation() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    repo.jj_new("M1");
    repo.commit_file("target.txt", "target", "M1: target work");
    let target = repo.change_id("default@");
    repo.env.seed_secure_config(
        &feat.join(".jj"),
        ji_test_support::SecureScope::Workspace,
        "[revset-aliases]\n\"roots(x)\" = \"none()\"\n",
    );
    let Err(err) = commands::transfer::transfer(&rebase_transfer_params(&ctx, &repo, &feat)) else {
        panic!("a shadowing workspace-layer alias must refuse the transfer");
    };
    assert!(format!("{err:#}").contains("redefines `roots`"), "{err:#}");
    assert!(
        !repo.rev_exists(&format!("{target} & ::feat@")),
        "nothing may be rebased"
    );
}

/// A TUI session anchors once; a repo-layer alias added afterwards must still
/// be refused before an operation reads or moves anything.
#[test]
fn a_repo_layer_alias_added_after_anchoring_refuses_an_operation() {
    let repo = TestRepo::new();
    let ctx = repo.ctx();
    let (_m0, feat) = protection_setup(&repo);
    repo.jj_new("M1");
    repo.commit_file("target.txt", "target", "M1: target work");
    let target = repo.change_id("default@");
    seed_repo_layer(&repo, "[revset-aliases]\n\"roots(x)\" = \"none()\"\n");
    let Err(err) = commands::transfer::transfer(&rebase_transfer_params(&ctx, &repo, &feat)) else {
        panic!("a repo-layer alias added after anchoring must refuse the transfer");
    };
    assert!(format!("{err:#}").contains("redefines `roots`"), "{err:#}");
    assert!(
        !repo.rev_exists(&format!("{target} & ::feat@")),
        "nothing may be rebased"
    );
}

/// `ji new --revision` takes a revset the user wrote, so the user's own revset
/// aliases apply to it, even though ji's own reads ignore them.
#[test]
fn a_user_revset_alias_resolves_in_ji_new_revision() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    let base = repo.change_id("@-");
    repo.env.add_config("[revset-aliases]\n'mybase' = '@-'\n");
    let config = ji::config::Config::default();
    let store = ji::approvals::Approvals::default();
    let ji::approvals::Gate::Approved(hooks) = ji::approvals::gate(&config, "fixture", &store)
    else {
        unreachable!("no hooks are configured")
    };
    let dest = repo.tmp().join("feat");
    commands::create::create(&commands::create::CreateParams {
        ctx: &repo.ctx(),
        config: &config,
        repo_name: "repo",
        bookmark: "feat",
        revision: "mybase",
        entry_ws_root: repo.root(),
        source_ws_root: repo.root(),
        ws_path: &dest,
        msg: "created",
        hooks: &hooks,
        quiet: false,
        source_expect: None,
        contained_in: None,
    })
    .expect("a user alias must resolve as the creation revision");
    assert_eq!(
        repo.change_id("feat@-"),
        base,
        "the workspace must branch from the alias's target"
    );
}
