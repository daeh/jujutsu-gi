//! Integration tests for `jj_utils` functions.
//!
//! These tests call ji's Rust functions against real jj repos in temp
//! directories. They require `jj` and `git` to be installed.

use std::path::PathBuf;

use ji::jj_utils;

mod common;
use common::TestRepo;

/// Add a linked workspace and return its path. Specific to this binary, so it
/// stays here rather than in the shared harness.
fn add_workspace(repo: &TestRepo, name: &str, revision: &str) -> PathBuf {
    let ws_path = repo.tmp().join(name);
    repo.jj(&[
        "workspace",
        "add",
        &ws_path.to_string_lossy(),
        "--revision",
        revision,
        "-m",
        &format!("{name}: start"),
    ]);
    ws_path
}

// ---------------------------------------------------------------------------
// is_head
// ---------------------------------------------------------------------------

#[test]
fn is_head_true_for_head() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");

    assert!(
        jj_utils::is_head(&repo.ctx(), "@").unwrap(),
        "@ with no children should be a head"
    );
}

#[test]
fn is_head_false_for_interior() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let first = repo.change_id("@");
    repo.jj_new("second");
    repo.commit_file("b.txt", "b", "second commit");

    assert!(
        !jj_utils::is_head(&repo.ctx(), &first).unwrap(),
        "revision with children should not be a head"
    );
}

#[test]
fn is_head_true_for_multiple_heads() {
    // Two branches from the same parent — both should be heads.
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let base = repo.change_id("@");

    repo.jj_new("branch-a");
    let branch_a = repo.change_id("@");

    repo.jj_at(repo.root(), &["new", &base, "-m", "branch-b"]);
    let branch_b = repo.change_id("@");

    assert!(jj_utils::is_head(&repo.ctx(), &branch_a).unwrap());
    assert!(jj_utils::is_head(&repo.ctx(), &branch_b).unwrap());
    assert!(
        !jj_utils::is_head(&repo.ctx(), &base).unwrap(),
        "base with two children should not be a head"
    );
}

// ---------------------------------------------------------------------------
// is_trivial_head
// ---------------------------------------------------------------------------

#[test]
fn is_trivial_head_empty_wip() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    repo.jj_new("wip");

    // @ is empty with a single-word description — trivial
    assert!(
        jj_utils::is_trivial_head(&repo.ctx(), "@").unwrap(),
        "empty revision with single-word description should be trivial"
    );
}

#[test]
fn is_trivial_head_empty_no_description() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    repo.jj_new("");

    assert!(
        jj_utils::is_trivial_head(&repo.ctx(), "@").unwrap(),
        "empty revision with no description should be trivial"
    );
}

#[test]
fn is_trivial_head_false_with_content() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    repo.jj_new("work in progress");
    std::fs::write(repo.root().join("b.txt"), "b").unwrap();

    assert!(
        !jj_utils::is_trivial_head(&repo.ctx(), "@").unwrap(),
        "non-empty revision should not be trivial"
    );
}

#[test]
fn is_trivial_head_false_for_interior() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let first = repo.change_id("@");
    repo.jj_new("second");

    assert!(
        !jj_utils::is_trivial_head(&repo.ctx(), &first).unwrap(),
        "interior revision should not be a trivial head"
    );
}

#[test]
fn is_trivial_head_ji_marker() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    repo.jj_new("(ji::step-forward)");

    assert!(
        jj_utils::is_trivial_head(&repo.ctx(), "@").unwrap(),
        "empty revision with ji:: marker should be trivial"
    );
}

#[test]
fn is_trivial_head_false_multiword_description() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    repo.jj_new("important feature work");

    // Empty but with a meaningful multi-word description — not trivial
    assert!(
        !jj_utils::is_trivial_head(&repo.ctx(), "@").unwrap(),
        "empty revision with meaningful multi-word description should not be trivial"
    );
}

// ---------------------------------------------------------------------------
// check_trivial_head
// ---------------------------------------------------------------------------

#[test]
fn check_trivial_head_returns_change_id() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    repo.jj_new("wip");
    let expected_id = repo.change_id("@");

    let result = jj_utils::check_trivial_head(&repo.ctx(), "@").unwrap();
    assert_eq!(
        result,
        Some(expected_id),
        "should return the change_id of the trivial head"
    );
}

#[test]
fn check_trivial_head_none_for_non_trivial() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    repo.jj_new("real work here");
    std::fs::write(repo.root().join("b.txt"), "b").unwrap();

    let result = jj_utils::check_trivial_head(&repo.ctx(), "@").unwrap();
    assert_eq!(result, None, "should return None for non-trivial revision");
}

#[test]
fn check_trivial_head_none_for_interior() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let first = repo.change_id("@");
    repo.jj_new("second");

    let result = jj_utils::check_trivial_head(&repo.ctx(), &first).unwrap();
    assert_eq!(result, None, "should return None for interior revision");
}

// ---------------------------------------------------------------------------
// find_effective_head
// ---------------------------------------------------------------------------

#[test]
fn find_effective_head_skips_trivial_wip() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let ws_path = add_workspace(&repo, "feature", "@");

    // Create a real commit, then a trivial WIP on top
    repo.jj_at(&ws_path, &["new", "-m", "real work"]);
    std::fs::write(ws_path.join("f.txt"), "f").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "real work"]);
    let real_id = repo.change_id("feature@");

    repo.jj_at(&ws_path, &["new", "-m", "wip"]);
    // feature@ is now the empty "wip" revision

    let effective = jj_utils::find_effective_head(&repo.ctx(), "feature").unwrap();
    assert_eq!(
        effective, real_id,
        "effective head should skip the trivial WIP and return the real work"
    );
}

#[test]
fn find_effective_head_returns_at_when_not_trivial() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let ws_path = add_workspace(&repo, "feature", "@");

    repo.jj_at(&ws_path, &["new", "-m", "real work"]);
    std::fs::write(ws_path.join("f.txt"), "f").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "real work"]);
    let expected = repo.change_id("feature@");

    let effective = jj_utils::find_effective_head(&repo.ctx(), "feature").unwrap();
    assert_eq!(
        effective, expected,
        "effective head should be @ when it's not trivial"
    );
}

/// The two effective-head algorithms disagreed when `@` was an *interior*
/// revision that was empty and trivially described: the gated one returned `@`
/// as-is, the ungated content-walk walked past it. Now there is one algorithm,
/// so planning and bookmark placement cannot land on different revisions.
#[test]
fn effective_head_of_interior_trivial_at_is_at_itself() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let ws_path = add_workspace(&repo, "feature", "@");

    repo.jj_at(&ws_path, &["new", "-m", "real work"]);
    std::fs::write(ws_path.join("f.txt"), "f").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "real work"]);

    // An empty, trivially described revision …
    repo.jj_at(&ws_path, &["new", "-m", "wip"]);
    let interior = repo.change_id("feature@");
    // … given a child, so it is no longer a graph head, then move back onto it.
    repo.jj_at(&ws_path, &["new", "-m", "child work"]);
    std::fs::write(ws_path.join("c.txt"), "c").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "child work"]);
    repo.jj_at(&ws_path, &["edit", &interior]);

    assert_eq!(
        repo.change_id("feature@"),
        interior,
        "setup: feature@ is the interior trivial revision"
    );

    let effective = jj_utils::find_effective_head(&repo.ctx(), "feature").unwrap();
    assert_eq!(
        effective, interior,
        "an interior @ is returned as-is: the graph-head gate gets no chance to walk"
    );

    // And the two entry points now agree by construction.
    let info = jj_utils::resolve_workspace_head_info(&repo.ctx(), "feature").unwrap();
    assert_eq!(info.effective_head, effective);
    assert_eq!(info.actual_head, interior);
    assert!(
        info.trivial_id.is_none(),
        "an interior revision is not a trivial *head*"
    );
}

/// The other disagreement was at `MAX_TRIVIAL_WALK`: the walks started one
/// revision apart, so they stopped one apart. Pin where the single walk lands
/// on a chain longer than the limit.
#[test]
fn effective_head_stops_at_the_trivial_walk_depth_limit() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let ws_path = add_workspace(&repo, "feature", "@");

    repo.jj_at(&ws_path, &["new", "-m", "real work"]);
    std::fs::write(ws_path.join("f.txt"), "f").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "real work"]);
    let real_id = repo.change_id("feature@");

    // 15 stacked trivial revisions — well past the 10-step limit.
    let mut trivials = Vec::new();
    for _ in 0..15 {
        repo.jj_at(&ws_path, &["new", "-m", "wip"]);
        trivials.push(repo.change_id("feature@"));
    }

    let effective = jj_utils::find_effective_head(&repo.ctx(), "feature").unwrap();
    assert_ne!(
        effective, real_id,
        "the content-bearing revision is beyond the limit, so it is not reached"
    );
    assert!(
        trivials.contains(&effective),
        "the walk stops on one of the trivial revisions it examined, not somewhere else"
    );

    // Whatever it is, both entry points name it.
    let info = jj_utils::resolve_workspace_head_info(&repo.ctx(), "feature").unwrap();
    assert_eq!(info.effective_head, effective);
}

// ---------------------------------------------------------------------------
// step_head
// ---------------------------------------------------------------------------

#[test]
fn step_head_creates_trivial_wip() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let ws_path = add_workspace(&repo, "feature", "@");

    repo.jj_at(&ws_path, &["new", "-m", "real work"]);
    std::fs::write(ws_path.join("f.txt"), "f").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "real work"]);
    let before = repo.change_id("feature@");

    let feature = repo.assessed("feature", &ws_path);
    let new_head = jj_utils::step_head(&repo.ctx(), &feature, None, None).unwrap();
    assert_ne!(new_head, before, "step_head should create a new revision");

    // The new head should be trivial
    assert!(
        jj_utils::is_trivial_head(&repo.ctx(), &new_head).unwrap(),
        "newly created step head should be trivial"
    );
}

#[test]
fn step_head_noop_when_already_trivial() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let ws_path = add_workspace(&repo, "feature", "@");

    repo.jj_at(&ws_path, &["new", "-m", "wip"]);
    let before = repo.change_id("feature@");

    let feature = repo.assessed("feature", &ws_path);
    let result = jj_utils::step_head(&repo.ctx(), &feature, None, None).unwrap();
    assert_eq!(
        result, before,
        "step_head should be a no-op when already trivial"
    );
}

// ---------------------------------------------------------------------------
// make_desc
// ---------------------------------------------------------------------------

#[test]
fn make_desc_without_detail() {
    let desc = jj_utils::make_desc(jj_utils::Op::Step, None);
    assert_eq!(desc, "(ji::step-forward)");
}

#[test]
fn make_desc_with_detail() {
    let desc = jj_utils::make_desc(jj_utils::Op::FastForward, Some("default@ to feature@abc"));
    assert_eq!(desc, "(ji::fast-forward) default@ to feature@abc");
}

#[test]
fn make_desc_merge() {
    let desc = jj_utils::make_desc(jj_utils::Op::Merge, Some("a into b"));
    assert_eq!(desc, "(ji::merge) a into b");
}

#[test]
fn make_desc_empty_detail_same_as_none() {
    let a = jj_utils::make_desc(jj_utils::Op::Step, None);
    let b = jj_utils::make_desc(jj_utils::Op::Step, Some(""));
    assert_eq!(a, b);
}

// ---------------------------------------------------------------------------
// make_head
// ---------------------------------------------------------------------------

#[test]
fn make_head_creates_revision_on_parent() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "initial");
    let ws_path = add_workspace(&repo, "feature", "@");

    repo.jj_at(&ws_path, &["new", "-m", "work"]);
    std::fs::write(ws_path.join("f.txt"), "f").unwrap();
    repo.jj_at(&ws_path, &["describe", "-m", "work"]);
    let work_id = repo.change_id("feature@");

    let feature = repo.assessed("feature", &ws_path);
    let new_id = jj_utils::make_head(
        &repo.ctx(),
        &feature,
        Some(&ji::mutation_rev::MutationRev::change(&work_id).unwrap()),
        &[(
            "feature",
            &repo.jj_query(repo.root(), "feature@", "commit_id"),
        )],
        jj_utils::Op::FastForward,
        Some("test"),
        None,
    )
    .unwrap();

    assert_ne!(new_id, work_id);
    // The new revision's parent should be work_id
    let parent = repo.change_id(&format!("{new_id}-"));
    assert_eq!(
        parent, work_id,
        "new head should be on top of the specified parent"
    );
}

// ---------------------------------------------------------------------------
// Singular-bookmark resolution — the five-clause contract
// ---------------------------------------------------------------------------

#[test]
fn resolve_singular_bookmark_finds_an_exact_match() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "base");
    let base = repo.change_id("@");
    repo.jj_at(
        repo.root(),
        &["bookmark", "create", "feat", "--revision", "@"],
    );

    let found = ji::jujutsu::resolve_singular_bookmark(&repo.ctx(), "feat")
        .expect("resolution should succeed")
        .expect("bookmark should be found");
    assert_eq!(found.name, "feat");
    assert_eq!(found.change_id, base);
}

#[test]
fn resolve_singular_bookmark_reports_absence_as_ok_none() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "base");

    let found = ji::jujutsu::resolve_singular_bookmark(&repo.ctx(), "nope")
        .expect("absence is not an error");
    assert!(
        found.is_none(),
        "an absent bookmark is Ok(None), not an error"
    );
}

#[test]
fn resolve_singular_bookmark_recovers_a_sanitized_slash_alias() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "base");
    let base = repo.change_id("@");
    // The workspace directory would have been named `feat-x`; the bookmark is `feat/x`.
    repo.jj_at(
        repo.root(),
        &["bookmark", "create", "feat/x", "--revision", "@"],
    );

    let found = ji::jujutsu::resolve_singular_bookmark(&repo.ctx(), "feat-x")
        .expect("resolution should succeed")
        .expect("the slash alias should be recovered");
    assert_eq!(found.name, "feat/x");
    assert_eq!(found.change_id, base);
}

#[test]
fn resolve_singular_bookmark_errors_on_an_exact_match_plus_a_slash_alias() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "base");
    let base = repo.change_id("@");
    repo.jj_new("second");
    repo.commit_file("b.txt", "b", "second");
    let second = repo.change_id("@");

    // Either could be the bookmark the workspace was created with, so the exact
    // name does not win.
    repo.jj_at(
        repo.root(),
        &["bookmark", "create", "feat-x", "--revision", &base],
    );
    repo.jj_at(
        repo.root(),
        &["bookmark", "create", "feat/x", "--revision", &second],
    );

    let err = ji::jujutsu::resolve_singular_bookmark(&repo.ctx(), "feat-x")
        .expect_err("an exact match plus an alias must be an error");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("ambiguous") && msg.contains("feat-x") && msg.contains("feat/x"),
        "error should name both bookmarks, got: {msg}"
    );
}

#[test]
fn resolve_singular_bookmark_errors_on_an_ambiguous_fallback() {
    let repo = TestRepo::new();
    repo.commit_file("a.txt", "a", "base");
    let base = repo.change_id("@");
    repo.jj_new("second");
    repo.commit_file("b.txt", "b", "second");
    let second = repo.change_id("@");

    // Both sanitize to `feat-x-y`, and neither is an exact match. Picking one
    // by timestamp — as `latest()` used to — would silently choose a bookmark.
    repo.jj_at(
        repo.root(),
        &["bookmark", "create", "feat/x-y", "--revision", &base],
    );
    repo.jj_at(
        repo.root(),
        &["bookmark", "create", "feat-x/y", "--revision", &second],
    );

    let err = ji::jujutsu::resolve_singular_bookmark(&repo.ctx(), "feat-x-y")
        .expect_err("two aliases sanitizing to one name must be an error");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("ambiguous"),
        "error should name the ambiguity, got: {msg}"
    );
}
