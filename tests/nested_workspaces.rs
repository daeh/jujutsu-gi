//! `ji new` from inside a workspace: which commit it starts from, and which
//! bookmark names it refuses. `ji close --method abandon`, `--method squash`,
//! and the cleanup after close, sync, and transfer: which commits they leave
//! alone. `ji close --delete-files`: which directories it refuses to delete.
//! `ji new --nested`: where the workspace goes, what is printed, and what keeps
//! the enclosing workspace from seeing it.

mod common;

use common::{HookRepo, TestRepo, op_head, real_git, without_backtrace};
use ji_test_support::JjRecorder;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Run `ji` in `cwd` with null stdin and no directive file.
fn ji(repo: &TestRepo, cwd: &Path, args: &[&str]) -> Output {
    ji_with(repo, cwd, args, None)
}

/// Run `ji` in `cwd` with null stdin, writing any `cd` to `directive`.
fn ji_with(repo: &TestRepo, cwd: &Path, args: &[&str], directive: Option<&Path>) -> Output {
    let mut cmd = common::ji_in(&repo.env, cwd);
    if let Some(path) = directive {
        cmd.env("JI_DIRECTIVE_FILE", path);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run ji")
}

/// `o`, asserted to have succeeded.
#[track_caller]
fn ok(o: Output) -> Output {
    assert!(
        o.status.success(),
        "ji failed:\n{}",
        String::from_utf8_lossy(&o.stderr)
    );
    o
}

/// The error message of `o`, asserted to have failed.
#[track_caller]
fn refused(o: &Output) -> String {
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "ji succeeded:\n{stderr}");
    without_backtrace(&stderr).to_string()
}

/// `ji new <bookmark> --path <env>/<dir> <extra…>` in `cwd`.
fn new_at(repo: &TestRepo, cwd: &Path, bookmark: &str, dir: &str, extra: &[&str]) -> Output {
    let path = repo.tmp().join(dir);
    let mut args = vec!["new", bookmark, "--path", path.to_str().unwrap()];
    args.extend_from_slice(extra);
    ji(repo, cwd, &args)
}

/// `default` on an empty child of "base"; `parent` holding described "PARENT WORK".
fn with_parent(repo: &TestRepo) -> PathBuf {
    with_parent_added(repo, &[])
}

/// [`with_parent`], with `flags` passed to the `jj workspace add` of `parent`.
fn with_parent_added(repo: &TestRepo, flags: &[&str]) -> PathBuf {
    repo.commit_file("base.txt", "base\n", "base");
    let parent = repo.tmp().join("parent");
    let mut args = vec!["workspace", "add", "--revision", "@"];
    args.extend_from_slice(flags);
    args.push(parent.to_str().unwrap());
    repo.jj(&args);
    repo.jj(&["new"]);
    std::fs::write(parent.join("parent.txt"), "parent\n").unwrap();
    repo.jj_at(&parent, &["describe", "--message", "PARENT WORK"]);
    parent
}

/// Succeeds only if jj answers and reports no such revision. `rev_exists` is false on any jj error.
#[track_caller]
fn assert_gone(repo: &TestRepo, change_id: &str) {
    assert_eq!(
        repo.change_ids(&format!("present({change_id})")),
        Vec::<String>::new(),
        "{change_id} is still visible"
    );
}

/// Run Git in the repository's Git directory, as a user or another tool would.
fn git(repo: &TestRepo, args: &[&str]) -> String {
    let git_dir = repo.jj(&["--ignore-working-copy", "git", "root"]);
    let mut full = vec!["--git-dir", &git_dir];
    full.extend_from_slice(args);
    let out = repo
        .env
        .audited_utility(&real_git(&repo.env), repo.tmp(), &full)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Point the Git ref `name` at the commit of `revset`, without telling jj.
fn set_git_ref(repo: &TestRepo, name: &str, revset: &str) {
    let commit = repo.jj(&[
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "--revision",
        revset,
        "--template",
        "commit_id",
    ]);
    git(repo, &["update-ref", name, &commit]);
}

fn assert_no_workspace(repo: &TestRepo, name: &str) {
    let names = repo.jj(&[
        "--ignore-working-copy",
        "workspace",
        "list",
        "--template",
        r#"name ++ "\n""#,
    ]);
    assert!(!names.lines().any(|n| n == name), "{names}");
    assert!(!repo.tmp().join(name).exists());
}

// ---------------------------------------------------------------------------
// The starting commit
// ---------------------------------------------------------------------------

#[test]
fn new_from_a_secondary_workspace_starts_at_its_own_revision() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    ok(new_at(&repo, &parent, "kid", "kid", &[]));
    assert_eq!(repo.descriptions("kid@-"), ["PARENT WORK"]);
}

#[test]
fn a_relative_revision_is_relative_to_the_current_workspace() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    let parent = common::add_ws(&repo, "parent", "@");
    repo.jj(&["new"]);
    std::fs::write(parent.join("p0.txt"), "p0\n").unwrap();
    repo.jj_at(&parent, &["describe", "--message", "P0"]);
    repo.jj_at(&parent, &["new", "--message", "P1"]);
    std::fs::write(parent.join("p1.txt"), "p1\n").unwrap();
    repo.jj_at(&parent, &["status"]);
    assert_eq!(repo.descriptions("parent@-"), ["P0"]);
    assert_eq!(repo.descriptions("default@-"), ["base"]);

    ok(new_at(&repo, &parent, "kid", "kid", &["--revision", "@-"]));
    assert_eq!(repo.descriptions("kid@-"), ["P0"]);
}

#[test]
fn new_from_a_subdirectory_of_a_secondary_workspace_uses_that_workspace() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let sub = parent.join("a/b");
    std::fs::create_dir_all(&sub).unwrap();
    ok(new_at(&repo, &sub, "kid", "kid", &[]));
    assert_eq!(repo.descriptions("kid@-"), ["PARENT WORK"]);
}

#[test]
fn new_from_default_still_starts_at_default() {
    let repo = TestRepo::new();
    with_parent(&repo);
    repo.commit_file("default.txt", "default\n", "DEFAULT WORK");
    let work = repo.change_id("default@");
    ok(new_at(&repo, repo.root(), "kid", "kid", &[]));
    assert_eq!(repo.change_ids("kid@-"), [work]);
}

/// The revision is resolved inside the current workspace, so that workspace's
/// own config layer is checked before anything is snapshotted.
#[test]
fn new_refuses_a_shadowing_alias_in_the_current_workspaces_layer() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    repo.env.seed_secure_config(
        &parent.join(".jj"),
        ji_test_support::SecureScope::Workspace,
        "[template-aliases]\nchange_id = \"'z'\"\n",
    );
    std::fs::write(parent.join("unsaved.txt"), "unsaved\n").unwrap();
    let before = op_head(&repo);
    let text = refused(&new_at(&repo, &parent, "kid", "kid", &[]));
    assert!(text.contains("change_id"), "{text}");
    assert_eq!(op_head(&repo), before, "nothing was snapshotted");
    assert_no_workspace(&repo, "kid");
}

#[test]
fn new_works_with_unsaved_edits_in_default_when_the_source_descends_from_it() {
    let repo = TestRepo::colocated();
    repo.commit_file("base.txt", "base\n", "base");
    let parent = common::add_ws(&repo, "parent", "@");
    std::fs::write(parent.join("saved.txt"), "saved\n").unwrap();
    repo.jj_at(&parent, &["describe", "--message", "PARENT WORK"]);

    std::fs::write(repo.root().join("base.txt"), "base\nunsaved in default\n").unwrap();
    std::fs::write(parent.join("unsaved.txt"), "unsaved in parent\n").unwrap();
    ok(new_at(&repo, &parent, "kid", "kid", &[]));

    assert_eq!(repo.descriptions("kid@-"), ["PARENT WORK"]);
    assert_eq!(repo.descriptions("kid@--"), ["base"]);
    let show =
        |revision: &str, file: &str| repo.jj(&["file", "show", "--revision", revision, file]);
    assert_eq!(show("default@", "base.txt"), "base\nunsaved in default");
    assert_eq!(show("kid@-", "unsaved.txt"), "unsaved in parent");
    assert_eq!(
        std::fs::read_to_string(repo.root().join("base.txt")).unwrap(),
        "base\nunsaved in default\n"
    );
    assert_eq!(
        std::fs::read_to_string(parent.join("unsaved.txt")).unwrap(),
        "unsaved in parent\n"
    );
}

/// The ordinary live import still rebases the source and checks it out.
#[test]
fn new_works_after_a_git_branch_moves_back() {
    let repo = TestRepo::colocated();
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj_new("dropped");
    repo.commit_file("dropped.txt", "dropped\n", "dropped");
    repo.jj(&["bookmark", "create", "moving", "--revision", "@"]);
    repo.jj_new("independent");
    repo.commit_file("mine.txt", "mine\n", "independent");
    let dropped = repo.change_id("moving");
    set_git_ref(&repo, "refs/heads/moving", "moving-");

    ok(new_at(&repo, repo.root(), "kid", "kid", &[]));

    assert_gone(&repo, &dropped);
    assert_eq!(repo.descriptions("moving"), ["base"]);
    assert_eq!(repo.descriptions("kid@-"), ["independent"]);
    assert_eq!(repo.descriptions("kid@--"), ["base"]);
    assert_eq!(
        repo.jj(&["file", "show", "--revision", "kid@-", "mine.txt"]),
        "mine"
    );
    assert!(repo.root().join("mine.txt").is_file());
    assert!(!repo.root().join("dropped.txt").exists());
}

// ---------------------------------------------------------------------------
// Bookmark names
// ---------------------------------------------------------------------------

/// `ji new` in `parent` refuses over the ref named `shaped`, before any jj
/// operation: no new workspace, and the source is not stepped.
#[track_caller]
fn assert_id_name_refused(repo: &TestRepo, parent: &Path, shaped: &str, case: &str) {
    let source = repo.jj(&[
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "--revision",
        "parent@",
        "--template",
        "commit_id",
    ]);
    let before = op_head(repo);
    let text = refused(&new_at(repo, parent, "kid", "kid", &[]));
    assert!(
        text.contains("named like a revision id") && text.contains(shaped),
        "{case}: {text}"
    );
    assert_eq!(op_head(repo), before, "{case}: no operation ran");
    assert_no_workspace(repo, "kid");
    let after = repo.jj(&[
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "--revision",
        "parent@",
        "--template",
        "commit_id",
    ]);
    assert_eq!(after, source, "{case}: the source stays");
}

#[test]
fn new_refuses_while_a_bookmark_is_named_like_a_change_id() {
    let shaped = "k".repeat(32);
    let branch = format!("refs/heads/{shaped}");

    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    repo.jj(&["bookmark", "create", "--revision", "@-", &shaped]);
    assert_id_name_refused(&repo, &parent, &shaped, "a jj bookmark");

    // The name exists only as a Git branch jj has not imported yet, in every
    // mix of colocated and other workspaces.
    for (case, repo, flags) in [
        ("both colocated", TestRepo::colocated(), &[][..]),
        (
            "only `default` colocated",
            TestRepo::colocated(),
            &["--no-colocate"][..],
        ),
        (
            "only the secondary colocated",
            TestRepo::new(),
            &["--colocate"][..],
        ),
    ] {
        let parent = with_parent_added(&repo, flags);
        assert_eq!(
            [repo.root(), &parent].map(|root| root.join(".git").exists()),
            [
                case != "only the secondary colocated",
                case != "only `default` colocated"
            ],
            "{case}: setup"
        );
        set_git_ref(&repo, &branch, "default@-");
        assert_id_name_refused(&repo, &parent, &shaped, case);
    }

    // Only a remote branch, which an import turns into a local bookmark.
    let repo = TestRepo::colocated();
    repo.env
        .add_config("[remotes.origin]\nauto-track-bookmarks = \"*\"\n");
    let parent = with_parent(&repo);
    repo.jj(&[
        "git",
        "remote",
        "add",
        "origin",
        "https://example.invalid/r",
    ]);
    set_git_ref(&repo, &format!("refs/remotes/origin/{shaped}"), "default@-");
    assert_id_name_refused(&repo, &parent, &shaped, "a remote branch");
    // The premise: a live command does import it as a local bookmark.
    repo.jj(&["status"]);
    let names = repo.jj(&["bookmark", "list", "--template", r#"name ++ "\n""#]);
    assert!(names.lines().any(|name| name == shaped), "{names}");
}

#[test]
fn new_refuses_a_bookmark_that_shares_a_workspace_name_with_another() {
    for (first, second) in [("feat/x", "feat-x"), ("feat-x", "feat/x")] {
        for pending in [false, true] {
            let case = format!("{first} then {second}, pending: {pending}");
            let repo = TestRepo::colocated();
            let parent = with_parent(&repo);
            if pending {
                set_git_ref(&repo, &format!("refs/heads/{first}"), "default@-");
            } else {
                ok(new_at(&repo, &parent, first, "one", &[]));
            }
            let before = op_head(&repo);
            let text = refused(&new_at(&repo, &parent, second, "two", &[]));
            let other = if pending {
                format!("Git branch '{first}', which jj has not imported yet")
            } else {
                format!("existing bookmark '{first}'")
            };
            assert!(
                text.contains(&format!(
                    "bookmark '{second}' would share the workspace name 'feat-x' with the \
                     {other}; choose another name"
                )),
                "{case}: {text}"
            );
            assert_eq!(op_head(&repo), before, "{case}: no operation ran");
            assert_no_workspace(&repo, "two");
        }
    }
}

#[test]
fn new_refuses_a_bookmark_that_is_a_pending_git_branch() {
    let repo = TestRepo::colocated();
    let parent = with_parent(&repo);
    set_git_ref(&repo, "refs/heads/feat", "default@-");
    let before = op_head(&repo);
    let text = refused(&new_at(&repo, &parent, "feat", "kid", &[]));
    assert!(
        text.contains("Git branch 'feat' already exists, and jj has not imported it yet"),
        "{text}"
    );
    assert_eq!(op_head(&repo), before, "no operation ran");
    assert_no_workspace(&repo, "kid");
}

/// Git has moved the branch of a bookmark jj does have, so the user can find
/// it as a bookmark.
#[test]
fn a_bookmark_whose_git_branch_moved_is_reported_as_a_bookmark() {
    let repo = TestRepo::colocated();
    let parent = with_parent(&repo);
    repo.jj(&["bookmark", "create", "--revision", "default@-", "feat-x"]);
    set_git_ref(&repo, "refs/heads/feat-x", "parent@");
    let text = refused(&new_at(&repo, &parent, "feat-x", "kid", &[]));
    assert!(text.contains("bookmark 'feat-x' already exists"), "{text}");
    let text = refused(&new_at(&repo, &parent, "feat/x", "kid", &[]));
    assert!(text.contains("existing bookmark 'feat-x'"), "{text}");
}

/// The commit was made by Git alone, so jj has no record of it to compare.
#[test]
fn new_refuses_a_pending_git_branch_at_a_commit_jj_has_never_seen() {
    let repo = TestRepo::colocated();
    let parent = with_parent(&repo);
    let tree = git(&repo, &["hash-object", "-t", "tree", "-w", "/dev/null"]);
    let commit = git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit-tree",
            "-m",
            "made by Git",
            &tree,
        ],
    );
    git(&repo, &["update-ref", "refs/heads/feat", &commit]);
    let known = repo.jj(&[
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "--revision",
        &format!("present(commit_id({commit}))"),
        "--template",
        "commit_id",
    ]);
    assert_eq!(known, "", "setup: jj has not seen the commit");

    let before = op_head(&repo);
    let text = refused(&new_at(&repo, &parent, "feat", "kid", &[]));
    assert!(text.contains("Git branch 'feat' already exists"), "{text}");
    assert_eq!(op_head(&repo), before, "no operation ran");
    assert_no_workspace(&repo, "kid");
}

/// jj has seen the exported branch and the bookmark's deletion, so an import
/// would not bring the bookmark back: the leftover Git branch blocks nothing.
/// One that Git has moved since would come back, so it still counts.
#[test]
fn a_deleted_bookmarks_exported_git_branch_does_not_block_its_name() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    repo.jj(&[
        "bookmark",
        "create",
        "--revision",
        "default@-",
        "feat/x",
        "gone",
    ]);
    repo.jj(&["git", "export"]);
    repo.jj(&["bookmark", "delete", "feat/x", "gone"]);
    let branches = git(
        &repo,
        &["for-each-ref", "--format=%(refname)", "refs/heads"],
    );
    assert_eq!(branches, "refs/heads/feat/x\nrefs/heads/gone");

    ok(new_at(&repo, &parent, "gone", "one", &[]));
    ok(new_at(&repo, &parent, "feat-x", "two", &[]));
    repo.jj(&["bookmark", "delete", "feat-x"]);

    set_git_ref(&repo, "refs/heads/feat/x", "default@");
    let text = refused(&new_at(&repo, &parent, "feat/x", "three", &[]));
    assert!(
        text.contains("Git branch 'feat/x' already exists"),
        "{text}"
    );
    let text = refused(&new_at(&repo, &parent, "feat-x", "three", &[]));
    assert!(text.contains("the Git branch 'feat/x'"), "{text}");
    // The premise: an import restores the moved branch and only that one.
    repo.jj(&["git", "import"]);
    assert_eq!(repo.change_ids("bookmarks(exact:\"feat/x\")").len(), 1);
}

#[test]
fn new_refuses_a_deleted_bookmark_still_tracked_at_a_remote() {
    let repo = TestRepo::new();
    repo.commit_file("base", "base", "base");
    repo.jj(&[
        "git",
        "remote",
        "add",
        "origin",
        "https://example.invalid/r",
    ]);
    set_git_ref(&repo, "refs/remotes/origin/feat", "@");
    repo.jj(&["git", "import"]);
    repo.jj(&["bookmark", "track", "feat@origin"]);
    repo.jj(&["bookmark", "delete", "feat"]);
    assert_eq!(repo.rev_count("tracked_remote_bookmarks(feat)"), 1);
    let before = op_head(&repo);
    std::fs::write(repo.root().join("pending"), "work").unwrap();
    let error = nested_refused(&new_nested(&repo, repo.root(), "feat", &[]));
    assert_mentions(&error, &["jj bookmark set", "jj bookmark untrack feat"]);
    assert_eq!(op_head(&repo), before);
    assert_no_workspace(&repo, "main.feat");
    assert!(!repo.root().join(".ji").exists());
}

#[test]
fn new_recovers_a_slash_in_a_bookmark_with_braces_literally() {
    let repo = TestRepo::new();
    repo.commit_file("base", "base", "base");
    repo.jj(&["bookmark", "create", r#""feat/{a,b}""#]);
    let text = nested_refused(&new_nested(&repo, repo.root(), "feat-{a,b}", &[]));
    assert_mentions(&text, &["would share", "feat/{a,b}"]);
    assert_no_workspace(&repo, "main.feat-{a,b}");
}

#[test]
fn new_reads_the_change_id_of_the_requested_revision_despite_a_user_alias() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let expected = repo.change_id("parent@");
    let other = repo.change_id("default@-");
    repo.env
        .add_config(&format!("[template-aliases]\nchange_id = \"'{other}'\"\n"));
    nested(&repo, &parent, "feat", &[]);
    assert_eq!(
        repo.jj_query(repo.root(), "main.feat@-", "self.change_id()"),
        expected
    );
}

/// jj keeps a remote branch it has seen and does not track apart from local
/// bookmarks, wherever the remote moves it, so it can never capture an id.
#[test]
fn a_known_untracked_remote_branch_named_like_an_id_blocks_nothing() {
    let repo = TestRepo::colocated();
    let parent = with_parent(&repo);
    let shaped = "a".repeat(40);
    let remote = format!("refs/remotes/origin/{shaped}");
    repo.jj(&[
        "git",
        "remote",
        "add",
        "origin",
        "https://example.invalid/r",
    ]);
    set_git_ref(&repo, &remote, "default@-");
    repo.jj(&["status"]);
    assert_eq!(repo.change_ids("untracked_remote_bookmarks()").len(), 1);

    ok(new_at(&repo, &parent, "kid", "kid", &[]));
    ok(ji(&repo, repo.root(), &["sync", "parent"]));

    set_git_ref(&repo, &remote, "parent@-");
    ok(new_at(&repo, &parent, "kid2", "kid2", &[]));
}

#[test]
fn new_refuses_a_bookmark_name_shaped_like_an_id() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let before = op_head(&repo);
    for name in ["k".repeat(32), "a".repeat(40), "0".repeat(64)] {
        let text = refused(&new_at(&repo, &parent, &name, "kid", &[]));
        assert!(
            text.contains(&format!("bookmark name '{name}'"))
                && text.contains("change or commit id"),
            "{text}"
        );
    }
    assert_eq!(op_head(&repo), before, "no operation ran");
    assert_no_workspace(&repo, "kid");
}

/// The refusal names what it found, and the command it gives for each kind,
/// run as written, clears it.
#[test]
fn the_id_name_refusal_gives_a_remedy_that_works_for_each_kind() {
    let shaped = "a".repeat(40);
    for (kind, create) in [
        ("bookmark", None),
        ("tag", None),
        ("Git branch", Some(format!("refs/heads/{shaped}"))),
        ("Git tag", Some(format!("refs/tags/{shaped}"))),
        (
            "remote branch",
            Some(format!("refs/remotes/origin/{shaped}")),
        ),
    ] {
        for repo in [TestRepo::colocated(), TestRepo::new()] {
            let parent = with_parent(&repo);
            repo.env
                .add_config("[remotes.origin]\nauto-track-bookmarks = \"*\"\n");
            repo.jj(&[
                "git",
                "remote",
                "add",
                "origin",
                "https://example.invalid/r",
            ]);
            match (&create, kind) {
                (Some(name), _) => set_git_ref(&repo, name, "default@-"),
                (None, "tag") => {
                    repo.jj(&["tag", "set", "--revision", "default@-", &shaped]);
                }
                (None, _) => {
                    repo.jj(&["bookmark", "create", "--revision", "default@-", &shaped]);
                }
            }
            let text = refused(&new_at(&repo, &parent, "kid", "kid", &[]));
            assert!(
                text.contains("named like a revision id")
                    && text.contains(&format!("{kind} '{shaped}'")),
                "{kind}: {text}"
            );
            let command = text
                .split('`')
                .nth(1)
                .unwrap_or_else(|| panic!("{kind}: no command in {text}"))
                .replace("<new-name>", "renamed");
            let out = repo
                .env
                .audited_utility(Path::new("/bin/sh"), repo.root(), &["-c", &command])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{kind}: {command}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            ok(new_at(&repo, &parent, "kid", "kid", &[]));
        }
    }
}

#[test]
fn a_tag_or_remote_branch_does_not_block_a_similar_bookmark_name() {
    for name in ["refs/tags/release-1", "refs/remotes/origin/release-1"] {
        let repo = TestRepo::colocated();
        let parent = with_parent(&repo);
        repo.jj(&[
            "git",
            "remote",
            "add",
            "origin",
            "https://example.invalid/r",
        ]);
        set_git_ref(&repo, name, "default@-");
        ok(new_at(&repo, &parent, "release/1", "kid", &[]));
        assert_eq!(
            repo.change_ids("bookmarks(exact:\"release/1\")"),
            repo.change_ids("kid@"),
            "{name}"
        );
    }
}

#[test]
fn close_refuses_when_two_bookmarks_match_the_workspace() {
    let repo = TestRepo::new();
    with_parent(&repo);
    ok(ji(&repo, repo.root(), &["new", "feat/x"]));
    let ws = "main.feat-x";
    assert!(repo.registered_workspaces(repo.root()).contains(&ws.into()));
    repo.jj(&["bookmark", "create", "feat-x", "--revision", "parent@"]);
    let targets = || {
        ["feat/x", "feat-x"].map(|name| repo.change_ids(&format!("bookmarks(exact:\"{name}\")")))
    };
    let before = targets();
    assert!(before.iter().all(|ids| ids.len() == 1), "{before:?}");

    let text = refused(&ji(
        &repo,
        repo.root(),
        &["close", "--source", ws, "--method", "abandon"],
    ));
    assert!(text.contains("ambiguous"), "{text}");
    assert!(repo.registered_workspaces(repo.root()).contains(&ws.into()));
    assert_eq!(targets(), before);
}

// ---------------------------------------------------------------------------
// Protection snapshots with only `default` colocated
// ---------------------------------------------------------------------------

/// Entry snapshots move the bookmarks without exporting them. The protection
/// snapshot in `default` then has Git refs to export even though its tree is clean.
fn mixed_colocation() -> TestRepo {
    let repo = TestRepo::colocated();
    repo.env.add_config("[git]\ncolocate = false\n");
    with_kid_bookmark_config(&repo);
    repo.commit_file("base.txt", "base\n", "base");
    for name in ["kid", "other"] {
        let path = common::add_ws(&repo, name, "@");
        assert!(!path.join(".git").exists());
        repo.jj(&[
            "bookmark",
            "create",
            name,
            "--revision",
            &format!("{name}@"),
        ]);
        std::fs::write(path.join(format!("{name}.txt")), name).unwrap();
    }
    repo
}

fn assert_both_edits(repo: &TestRepo, workspace: &str) {
    for name in ["kid", "other"] {
        let file = repo.tmp().join(workspace).join(format!("{name}.txt"));
        assert_eq!(std::fs::read_to_string(file).unwrap(), name);
    }
}

#[test]
fn a_workspace_is_not_moved_into_itself() {
    for command in ["close", "transfer"] {
        let repo = TestRepo::new();
        let (kid, _, _) = with_kid(&repo);
        let before = op_head(&repo);
        std::fs::write(kid.join("pending"), "work").unwrap();
        let args = [command, "kid", "--source", "kid", "--method", "merge"];
        let text = refused(&ji(&repo, repo.root(), &args));
        assert_mentions(&text, &["source", "target", "same workspace"]);
        assert_eq!(op_head(&repo), before);
        assert!(is_registered(&repo, "kid"));
    }
}

#[test]
fn a_close_that_uses_no_target_accepts_the_source_as_one() {
    for method in ["detach", "abandon"] {
        let repo = TestRepo::new();
        with_kid(&repo);
        ok(ji(
            &repo,
            repo.root(),
            &["close", "kid", "--source", "kid", "--method", method],
        ));
        assert!(!is_registered(&repo, "kid"));
    }
}

#[test]
fn operations_refuse_an_exchanged_target_before_snapshotting() {
    for command in ["close", "transfer", "sync"] {
        let repo = TestRepo::new();
        with_kid(&repo);
        let [a, b] = ["one", "two"].map(|name| common::add_ws(&repo, name, "default@-"));
        let aside = repo.tmp().join("aside");
        std::fs::rename(&a, &aside).unwrap();
        std::fs::rename(&b, &a).unwrap();
        std::fs::rename(&aside, &b).unwrap();
        let before = op_head(&repo);
        std::fs::write(a.join("pending"), "work").unwrap();
        let mut args = vec![command, "one", "--source", "kid"];
        if command != "sync" {
            args.extend(["--method", "merge"]);
        }
        let text = refused(&ji(&repo, repo.root(), &args));
        assert_mentions(&text, &["workspace two, not one"]);
        assert_eq!(op_head(&repo), before);
    }
}

#[test]
fn mixed_colocation_sync_keeps_both_edits() {
    let repo = mixed_colocation();
    ok(ji(
        &repo,
        repo.root(),
        &["sync", "--source", "kid", "other"],
    ));
    assert_both_edits(&repo, "kid");
    assert_both_edits(&repo, "other");
}

#[test]
fn mixed_colocation_transfer_keeps_both_edits() {
    let repo = mixed_colocation();
    ok(ji(
        &repo,
        repo.root(),
        &["transfer", "--source", "kid", "other", "--method", "merge"],
    ));
    assert_both_edits(&repo, "kid");
    assert_both_edits(&repo, "other");
}

const MERGE_AND_DELETE: &[&str] = &[
    "close",
    "--source",
    "kid",
    "other",
    "--method",
    "merge",
    "--delete-files",
];

#[test]
fn mixed_colocation_close_keeps_both_edits_in_the_target() {
    let repo = mixed_colocation();
    ok(ji(&repo, repo.root(), MERGE_AND_DELETE));
    assert_no_workspace(&repo, "kid");
    assert_both_edits(&repo, "other");
}

#[test]
fn mixed_colocation_abandon_keeps_the_other_workspaces_edit() {
    let repo = mixed_colocation();
    ok(abandon(&repo, "kid", &[]));
    assert!(!is_registered(&repo, "kid"));
    assert_eq!(
        repo.jj(&["file", "show", "--revision", "other@", "other.txt"]),
        "other"
    );
}

#[test]
fn mixed_colocation_close_refuses_a_git_import_during_protection() {
    let repo = mixed_colocation();
    repo.jj(&["bookmark", "create", "outside"]);
    repo.jj_new("unrelated");

    // Skip the two entry snapshots. The next snapshot is in `default`, after
    // close has validated its plan. Move a branch unrelated to either workspace.
    let recorder = repo.env.jj_recorder();
    recorder.pause_before(&["util", "snapshot"], 2);
    let out = run_while(&repo, &recorder, MERGE_AND_DELETE, || {
        set_git_ref(&repo, "refs/heads/outside", "default@");
    });

    let error = refused(&out);
    assert!(error.contains("repo changed, please retry"), "{error}");
    let ops = ji::jujutsu::op_log(&repo.ctx(), 1).unwrap();
    assert_eq!(ops[0].description, "import git refs");
    assert_eq!(
        recorder.calls_with(&["workspace", "forget"]),
        Vec::<Vec<String>>::new()
    );
    assert!(is_registered(&repo, "kid"));
    assert!(is_registered(&repo, "other"));
}

// ---------------------------------------------------------------------------
// `ji close --method abandon`
// ---------------------------------------------------------------------------

/// `ji close --source <source> --method abandon <extra…>`, run from `default`.
fn abandon(repo: &TestRepo, source: &str, extra: &[&str]) -> Output {
    let mut args = vec!["close", "--source", source, "--method", "abandon"];
    args.extend_from_slice(extra);
    ji(repo, repo.root(), &args)
}

/// Workspace `kid`, built on `default@-`, with described commits "K1" and
/// "K2" of its own. Returns its path and their change ids; "K2" is `kid@`.
fn with_kid(repo: &TestRepo) -> (PathBuf, String, String) {
    repo.commit_file("base.txt", "base\n", "base");
    let kid = common::add_ws(repo, "kid", "@");
    repo.jj(&["new"]);
    std::fs::write(kid.join("k1.txt"), "k1\n").unwrap();
    repo.jj_at(&kid, &["describe", "--message", "K1"]);
    repo.jj_at(&kid, &["new", "--message", "K2"]);
    std::fs::write(kid.join("k2.txt"), "k2\n").unwrap();
    repo.jj_at(&kid, &["status"]);
    let (k1, k2) = (repo.change_id("kid@-"), repo.change_id("kid@"));
    (kid, k1, k2)
}

fn is_registered(repo: &TestRepo, name: &str) -> bool {
    repo.registered_workspaces(repo.root())
        .contains(&name.to_string())
}

/// [`close_kid_while`] with `--method abandon`.
fn abandon_kid_while(
    repo: &TestRepo,
    recorder: &JjRecorder,
    needle: &[&str],
    meanwhile: impl FnOnce(),
) -> Output {
    close_kid_while(repo, recorder, &["--method", "abandon"], needle, meanwhile)
}

/// `ji close --source kid <extra…>` through `recorder`, holding the next jj call
/// that contains `needle` while `meanwhile` runs.
fn close_kid_while(
    repo: &TestRepo,
    recorder: &JjRecorder,
    extra: &[&str],
    needle: &[&str],
    meanwhile: impl FnOnce(),
) -> Output {
    recorder.pause_before(needle, 0);
    let mut args = vec!["close", "--source", "kid"];
    args.extend_from_slice(extra);
    run_while(repo, recorder, &args, meanwhile)
}

/// `ji <args…>` through `recorder`, running `meanwhile` once a jj call is held
/// at the pause already armed.
fn run_while(
    repo: &TestRepo,
    recorder: &JjRecorder,
    args: &[&str],
    meanwhile: impl FnOnce(),
) -> Output {
    let child = repo
        .ji()
        .envs(recorder.env_map())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ji");
    recorder.wait_paused();
    meanwhile();
    recorder.release();
    child.wait_with_output().expect("wait for ji")
}

/// Revset for the first query Abandon runs after forgetting `with_kid`'s workspace.
fn after_forget(k1: &str, k2: &str) -> String {
    format!("present({k2}) | present({k1})")
}

#[test]
fn abandoning_an_unused_workspace_keeps_its_parents_work() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let parent_work = repo.change_id("parent@");
    ok(new_at(&repo, &parent, "kid", "kid", &[]));
    let kid = repo.tmp().join("kid");
    let kid_change = repo.change_id("kid@");
    assert_eq!(repo.change_ids("kid@-"), std::slice::from_ref(&parent_work));

    ok(abandon(&repo, "kid", &["--delete-files"]));

    assert!(repo.rev_exists(&parent_work));
    assert!(parent.join("parent.txt").exists());
    assert_gone(&repo, &kid_change);
    assert!(!kid.exists());
    assert!(!is_registered(&repo, "kid"));
}

#[test]
fn abandon_refuses_two_workspaces_on_one_commit_before_forgetting() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    let twin = common::add_ws(&repo, "twin", "default@-");
    repo.jj_at(&twin, &["edit", &k2]);

    let text = refused(&abandon(&repo, "kid", &[]));

    assert!(text.contains(&k2) && text.contains("ambiguous"), "{text}");
    assert!(is_registered(&repo, "kid") && is_registered(&repo, "twin"));
    assert!(repo.rev_exists(&k1) && repo.rev_exists(&k2));
}

#[test]
fn abandon_keeps_commits_a_child_workspace_is_built_on() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    let sub = common::add_ws(&repo, "sub", &k1);

    ok(abandon(&repo, "kid", &[]));

    assert!(repo.rev_exists(&k1));
    assert_eq!(repo.change_ids("sub@-"), [k1]);
    assert!(sub.join("k1.txt").exists());
    assert_gone(&repo, &k2);
    assert!(!is_registered(&repo, "kid"));
}

/// The child is built on `kid@` itself, so nothing is left to abandon.
#[test]
fn abandon_with_every_commit_in_use_still_forgets_the_workspace() {
    let repo = TestRepo::new();
    let (kid, k1, k2) = with_kid(&repo);
    common::add_ws(&repo, "sub", &k2);

    ok(abandon(&repo, "kid", &["--delete-files"]));

    assert!(repo.rev_exists(&k1) && repo.rev_exists(&k2));
    assert!(!is_registered(&repo, "kid"));
    assert!(!kid.exists());
}

#[test]
fn abandon_still_removes_a_workspaces_own_commits() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    ok(abandon(&repo, "kid", &[]));
    assert_gone(&repo, &k1);
    assert_gone(&repo, &k2);
    assert_eq!(repo.descriptions("default@-"), ["base"]);
}

#[test]
fn abandon_protects_commits_of_a_workspace_whose_directory_is_missing() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    let sub = common::add_ws(&repo, "sub", &k1);
    std::fs::remove_dir_all(&sub).unwrap();

    ok(abandon(&repo, "kid", &[]));

    assert!(repo.rev_exists(&k1));
    assert_gone(&repo, &k2);
    assert!(is_registered(&repo, "sub"));
}

/// Neither the 50-commit cap nor the undescribed-work check counts commits
/// that abandon leaves alone.
#[test]
fn abandon_checks_apply_only_to_what_it_abandons() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    for i in 0..50 {
        repo.jj_at(&parent, &["new", "--message", &format!("P{i}")]);
    }
    repo.jj_at(&parent, &["new"]);
    std::fs::write(parent.join("undescribed.txt"), "undescribed\n").unwrap();
    repo.jj_at(&parent, &["status"]);
    assert_eq!(
        repo.rev_count("default@..parent@ & description(glob:\"?*\")"),
        51
    );
    let undescribed = repo.change_id("parent@");
    common::add_ws(&repo, "kid", "parent@");
    let kid_change = repo.change_id("kid@");

    ok(abandon(&repo, "kid", &[]));

    assert!(repo.rev_exists(&undescribed));
    assert_eq!(repo.rev_count("default@..parent@"), 52);
    assert_gone(&repo, &kid_change);
}

#[test]
fn abandon_protects_a_workspace_that_moves_as_jj_starts() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    let other = common::add_ws(&repo, "other", "default@-");
    let recorder = repo.env.jj_recorder();
    let out = abandon_kid_while(&repo, &recorder, &["abandon", "--"], || {
        repo.jj_at(&other, &["edit", &k1]);
    });
    assert_eq!(repo.change_ids("other@"), std::slice::from_ref(&k1));
    assert_gone(&repo, &k2);
    assert_mentions(&refused(&out), &["kept", &k1]);
}

#[test]
fn abandon_checks_undescribed_work_after_the_last_source_snapshot() {
    let repo = TestRepo::new();
    let (kid, _, _) = with_kid(&repo);
    repo.jj_at(&kid, &["new"]);
    let recorder = repo.env.jj_recorder();
    // ji checks for staleness as it prepares to forget the source.
    recorder.pause_before(&["status", "--no-pager", "--quiet"], 0);
    let out = run_while(
        &repo,
        &recorder,
        &["close", "--source", "kid", "--method", "abandon"],
        || {
            std::fs::write(kid.join("late.txt"), "late").unwrap();
        },
    );
    assert!(
        is_registered(&repo, "kid"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_mentions(&refused(&out), &["no description"]);
}

#[test]
fn abandon_stops_when_the_source_moves_at_the_forget() {
    let repo = TestRepo::new();
    let (kid, k1, k2) = with_kid(&repo);
    let recorder = repo.env.jj_recorder();
    let out = abandon_kid_while(&repo, &recorder, &["workspace", "forget"], || {
        repo.jj_at(&kid, &["new", "--message", "later work"]);
    });
    let text = refused(&out);
    assert!(repo.rev_exists(&k1) && repo.rev_exists(&k2));
    assert_mentions(&text, &["moved or gained work", "jj op revert"]);
}

#[test]
fn abandon_keeps_a_commit_another_workspace_moves_onto_mid_close() {
    for mover in ["other", "default"] {
        let repo = TestRepo::new();
        let (_, k1, k2) = with_kid(&repo);
        let other = common::add_ws(&repo, "other", "default@-");
        let root = if mover == "default" {
            repo.root()
        } else {
            &other
        };

        let recorder = repo.env.jj_recorder();
        let out = abandon_kid_while(&repo, &recorder, &["workspace", "forget"], || {
            repo.jj_at(root, &["new", &k1]);
        });

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(repo.rev_exists(&k1), "{mover}: {stderr}");
        assert_eq!(
            repo.change_ids(&format!("{mover}@-")),
            std::slice::from_ref(&k1)
        );
        assert_gone(&repo, &k2);
        assert_eq!(out.status.code(), Some(1), "{mover}: {stderr}");
        assert!(
            stderr.contains(&k1) && !stderr.contains(&k2),
            "{mover}: {stderr}"
        );
    }
}

/// The failed abandon ends the close, and the user still learns which commit
/// was kept for another workspace.
#[test]
fn a_failed_abandon_still_names_the_commit_kept_for_another_workspace() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    let other = common::add_ws(&repo, "other", "default@-");
    let recorder = repo.env.jj_recorder();
    recorder.respond_once(
        &["abandon", "--"],
        0,
        1,
        "",
        "Error: fixture abandon failed\n",
    );
    let out = abandon_kid_while(&repo, &recorder, &["workspace", "forget"], || {
        repo.jj_at(&other, &["new", &k1]);
    });

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(repo.rev_exists(&k1) && repo.rev_exists(&k2), "{stderr}");
    assert!(stderr.contains("fixture abandon failed"), "{stderr}");
    assert!(stderr.contains(&format!("kept {k1}")), "{stderr}");
    assert_mentions(
        &stderr,
        &[
            "workspace kid was forgotten",
            "may have recorded",
            "jj op log",
        ],
    );
}

#[test]
fn a_failed_abandon_does_not_report_a_restored_workspace_as_forgotten() {
    let repo = TestRepo::new();
    with_kid(&repo);
    let recorder = repo.env.jj_recorder();
    let needle = &["abandon", "--"];
    recorder.respond_once(needle, 0, 1, "", "Error: fixture abandon failed\n");
    let out = abandon_kid_while(&repo, &recorder, needle, || {
        assert!(!is_registered(&repo, "kid"));
        repo.jj(&["undo"]);
    });
    let text = refused(&out);
    assert!(is_registered(&repo, "kid"), "{text}");
    assert!(text.contains("fixture abandon failed"), "{text}");
    assert!(text.contains("was registered again"), "{text}");
    assert!(!text.contains("forgotten"), "{text}");
    assert!(!text.contains("jj op revert"), "{text}");
}

#[test]
fn abandon_keeps_everything_if_the_workspace_is_restored_mid_close() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);

    let recorder = repo.env.jj_recorder();
    let query = after_forget(&k1, &k2);
    let out = abandon_kid_while(&repo, &recorder, &["--revision", &query], || {
        assert!(!is_registered(&repo, "kid"), "setup: held after the forget");
        repo.jj(&["undo"]);
    });

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(is_registered(&repo, "kid"), "{stderr}");
    assert!(repo.rev_exists(&k1) && repo.rev_exists(&k2), "{stderr}");
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(&k1) && stderr.contains(&k2), "{stderr}");
}

/// Abandon deletes the workspace's own bookmark, unless the workspace is
/// registered again by then or ji cannot tell.
#[test]
fn abandon_leaves_the_bookmark_of_a_workspace_restored_mid_close() {
    for (case, reported) in [
        ("closed", None),
        ("restored", Some("workspace kid was registered again")),
        ("unknown", Some("fixture list failed")),
    ] {
        let repo = TestRepo::new();
        std::fs::create_dir_all(repo.root().join(".config")).unwrap();
        std::fs::write(
            repo.root().join(".config/ji.toml"),
            "workspace-path = '../{{ bookmark }}'\n",
        )
        .unwrap();
        let (_, k1, k2) = with_kid(&repo);
        // On a commit abandon does not touch: `jj abandon` itself deletes the
        // bookmarks of what it abandons.
        repo.jj(&["bookmark", "create", "kid", "--revision", "default@-"]);

        let recorder = repo.env.jj_recorder();
        let query = after_forget(&k1, &k2);
        let out = abandon_kid_while(&repo, &recorder, &["--revision", &query], || match case {
            "restored" => {
                repo.jj(&["undo"]);
            }
            "unknown" => recorder.respond_once(
                &["workspace", "list"],
                1, // Skip the list for the abandon guard and fail the bookmark check.
                1,
                "",
                "Error: fixture list failed\n",
            ),
            _ => {}
        });

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(is_registered(&repo, "kid"), case == "restored", "{case}");
        assert_eq!(
            repo.jj(&["bookmark", "list", "--template", "name"]),
            if case == "closed" { "" } else { "kid" },
            "{case}: {stderr}"
        );
        assert_eq!(out.status.success(), case == "closed", "{case}: {stderr}");
        if let Some(reported) = reported {
            assert!(stderr.contains(reported), "{case}: {stderr}");
            assert!(
                stderr.contains("bookmarks were left unchanged"),
                "{case}: {stderr}"
            );
        }
    }
}

/// Abandoning without knowing who uses the commits could destroy another
/// workspace's work, so a failed check keeps them all.
#[test]
fn abandon_keeps_everything_if_the_check_after_the_forget_fails() {
    let repo = TestRepo::new();
    std::fs::create_dir_all(repo.root().join(".config")).unwrap();
    std::fs::write(
        repo.root().join(".config/ji.toml"),
        "workspace-path = '../{{ bookmark }}'\n",
    )
    .unwrap();
    let (_, k1, k2) = with_kid(&repo);
    repo.jj(&["bookmark", "create", "kid", "--revision", &k2]);
    let recorder = repo.env.jj_recorder();
    recorder.respond_once(
        &["--revision", &after_forget(&k1, &k2)],
        0,
        1,
        "",
        "Error: fixture query failed\n",
    );
    let out = repo
        .ji()
        .envs(recorder.env_map())
        .args(["close", "--source", "kid", "--method", "abandon"])
        .stdin(Stdio::null())
        .output()
        .expect("run ji");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!is_registered(&repo, "kid"), "{stderr}");
    assert!(repo.rev_exists(&k1) && repo.rev_exists(&k2), "{stderr}");
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("workspace 'kid' closed"), "{stderr}");
    assert!(stderr.contains(&k1) && stderr.contains(&k2), "{stderr}");
    assert!(stderr.contains("fixture query failed"), "{stderr}");
    assert_eq!(repo.change_ids("bookmarks(kid)"), [k2], "{stderr}");
    assert!(stderr.contains("bookmarks were left unchanged"), "{stderr}");
}

// ---------------------------------------------------------------------------
// Cleanup after `ji close`, `ji sync`, and `ji transfer`
// ---------------------------------------------------------------------------

/// Workspace `kid` on `desc`, an empty child of the empty commit "Milestone",
/// itself a child of `on`. Returns the change ids of "Milestone" and `kid@`.
fn with_empty_chain(repo: &TestRepo, on: &str, desc: &str) -> (String, String) {
    let kid = common::add_ws(repo, "kid", on);
    repo.jj_at(&kid, &["describe", "--message", "Milestone"]);
    repo.jj_at(&kid, &["new", "--message", desc]);
    (repo.change_id("kid@-"), repo.change_id("kid@"))
}

/// Add workspace `other` and put it on `change_id` itself.
fn add_other_on(repo: &TestRepo, change_id: &str) {
    let other = common::add_ws(repo, "other", "default@-");
    repo.jj_at(&other, &["edit", change_id]);
}

#[track_caller]
fn assert_other_is_on_milestone(repo: &TestRepo, milestone: &str, case: &str) {
    assert_eq!(repo.descriptions("other@"), ["Milestone"], "{case}");
    assert_eq!(repo.change_ids("other@"), [milestone], "{case}");
}

fn detach_kid(repo: &TestRepo) -> Output {
    ji(
        repo,
        repo.root(),
        &["close", "--source", "kid", "--method", "detach"],
    )
}

#[test]
fn close_cleanup_keeps_an_empty_commit_another_workspace_is_on() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj(&["new"]);
    let (milestone, kid_change) = with_empty_chain(&repo, "default@-", "");
    add_other_on(&repo, &milestone);

    ok(detach_kid(&repo));

    assert_other_is_on_milestone(&repo, &milestone, "detach");
    assert_gone(&repo, &kid_change);
    assert!(!is_registered(&repo, "kid"));
}

/// `kid` and `default` each hold work of their own, so every command has
/// something to do and reaches its cleanup. `--method squash` is absent because
/// it refuses here: `other` is built on all of `kid`'s work.
#[test]
fn sync_and_transfer_cleanup_keep_an_empty_commit_another_workspace_is_on() {
    for args in [
        &["sync", "default", "--source", "kid"][..],
        &[
            "transfer", "--source", "kid", "default", "--method", "merge",
        ],
        &[
            "transfer", "--source", "kid", "default", "--method", "rebase",
        ],
        &[
            "transfer", "--source", "default", "kid", "--method", "merge",
        ],
    ] {
        let case = args.join(" ");
        let repo = TestRepo::new();
        repo.commit_file("base.txt", "base\n", "base");
        repo.jj(&["new", "--message", "KID WORK"]);
        std::fs::write(repo.root().join("kid.txt"), "kid\n").unwrap();
        let kid_work = repo.change_id("default@");
        repo.jj(&["new", "default@-", "--message", "DEFAULT WORK"]);
        std::fs::write(repo.root().join("default.txt"), "default\n").unwrap();
        repo.jj(&["status"]);
        let (milestone, tip) = with_empty_chain(&repo, &kid_work, "wip");
        add_other_on(&repo, &milestone);

        let out = ji(&repo, repo.root(), args);

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_other_is_on_milestone(&repo, &milestone, &format!("{case}: {stderr}"));
        assert!(out.status.success(), "{case}: {stderr}");
        if args.contains(&"rebase") {
            assert_eq!(repo.change_ids("kid@"), [tip], "{case}");
        } else {
            assert_gone(&repo, &tip);
        }
    }
}

#[test]
fn rebase_transfer_keeps_the_targets_trivial_head_and_description() {
    let repo = TestRepo::new();
    with_kid(&repo);
    repo.commit_file("default.txt", "default\n", "default work");
    repo.jj(&["new", "--message", "Milestone"]);
    let tip = repo.change_id("default@");

    ok(ji(
        &repo,
        repo.root(),
        &[
            "transfer", "--source", "kid", "default", "--method", "rebase",
        ],
    ));

    assert_eq!(repo.change_ids("default@"), [tip]);
    assert_eq!(repo.descriptions("default@"), ["Milestone"]);
    assert_eq!(repo.descriptions("kid@--"), ["default work"]);
}

/// Check the merge's own cleanup, before the command layer visits both chains.
#[test]
fn merge_cleans_the_target_tip_when_a_bookmark_keeps_the_source_tip() {
    use ji::jj_utils::resolve_workspace_head_info;
    use ji::operations::{Recovery, WsRef, merge};

    let repo = TestRepo::new();
    let (kid, _, _) = with_kid(&repo);
    repo.jj_at(&kid, &["new", "--message", "source"]);
    repo.jj_at(&kid, &["bookmark", "create", "keep"]);
    repo.commit_file("default.txt", "default\n", "default work");
    repo.jj(&["new", "--message", "target"]);
    let ctx = repo.ctx();
    let src = WsRef {
        ws: &repo.assessed("kid", &kid),
        info: &resolve_workspace_head_info(&ctx, "kid").unwrap(),
    };
    let tgt = WsRef {
        ws: &repo.assessed_default(),
        info: &resolve_workspace_head_info(&ctx, "default").unwrap(),
    };

    let outcome = merge(&ctx, src, tgt, None, &Recovery::default()).unwrap();
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    repo.jj(&["workspace", "update-stale"]);
    assert_eq!(repo.change_id("keep"), src.info.actual_head);
    assert_gone(&repo, &tgt.info.actual_head);
}

#[test]
fn cleanup_stops_if_the_first_head_is_in_use_when_jj_starts() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj(&["new"]);
    let (milestone, wip) = with_empty_chain(&repo, "default@-", "wip");
    let other = common::add_ws(&repo, "other", "default@-");
    let recorder = repo.env.jj_recorder();
    ok(close_kid_while(
        &repo,
        &recorder,
        &["--method", "detach"],
        &["abandon", "--"],
        || {
            repo.jj_at(&other, &["edit", &wip]);
        },
    ));
    assert_eq!(repo.change_ids("other@"), [wip]);
    assert_eq!(repo.change_ids("other@-"), [milestone]);
}

#[test]
fn cleanup_keeps_a_trivial_head_rewritten_to_another_empty_commit() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj(&["new"]);
    let (_, wip) = with_empty_chain(&repo, "default@-", "wip");
    let recorder = repo.env.jj_recorder();
    ok(close_kid_while(
        &repo,
        &recorder,
        &["--method", "detach"],
        &["abandon", "--"],
        || {
            repo.jj(&["describe", &wip, "--message", "keep this milestone"]);
        },
    ));
    assert_eq!(repo.descriptions(&wip), ["keep this milestone"]);
}

#[test]
fn cleanup_leaves_work_saved_as_jj_starts() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj(&["new"]);
    let (_, wip) = with_empty_chain(&repo, "default@-", "wip");
    repo.commit_file("late.txt", "late", "later work");
    let recorder = repo.env.jj_recorder();
    ok(close_kid_while(
        &repo,
        &recorder,
        &["--method", "detach"],
        &["abandon", "--"],
        || {
            repo.jj(&["restore", "--from", "@", "--into", &wip, "late.txt"]);
        },
    ));
    assert_eq!(
        repo.jj(&["file", "show", "--revision", &wip, "late.txt"]),
        "late"
    );
}

/// `other` moves after `kid@` passed its checks and before it is abandoned.
#[test]
fn close_cleanup_keeps_a_commit_a_workspace_moves_onto_during_cleanup() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj(&["new"]);
    let (milestone, wip) = with_empty_chain(&repo, "default@-", "wip");
    let other = common::add_ws(&repo, "other", "default@-");

    let recorder = repo.env.jj_recorder();
    let out = close_kid_while(
        &repo,
        &recorder,
        &["--method", "detach"],
        &["abandon", "--"],
        || {
            assert!(
                repo.rev_exists(&wip),
                "setup: held before the first abandon"
            );
            repo.jj_at(&other, &["edit", &milestone]);
        },
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_other_is_on_milestone(&repo, &milestone, &stderr);
    assert_gone(&repo, &wip);
    assert!(out.status.success(), "{stderr}");
}

/// The commit is no longer a head because another workspace is built on it,
/// which is not a failure to report.
#[test]
fn close_cleanup_stops_at_an_empty_commit_another_workspace_is_built_on() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj(&["new"]);
    let (milestone, kid_change) = with_empty_chain(&repo, "default@-", "");
    common::add_ws(&repo, "other", &milestone);

    ok(detach_kid(&repo));

    assert_eq!(repo.change_ids("other@-"), [milestone]);
    assert_gone(&repo, &kid_change);
}

/// A child that belongs to no workspace still stops cleanup with an error.
#[test]
fn close_cleanup_reports_an_empty_commit_with_a_child_no_workspace_uses() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj(&["new"]);
    let (milestone, kid_change) = with_empty_chain(&repo, "default@-", "");
    repo.jj(&["new", "--no-edit", &milestone, "--message", "loose child"]);

    let out = detach_kid(&repo);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!("no longer a trivial head: {milestone}")),
        "{stderr}"
    );
    assert!(repo.rev_exists(&milestone), "{stderr}");
    assert_gone(&repo, &kid_change);
}

#[test]
fn cleanup_still_removes_unused_empty_commits() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj(&["new"]);
    let (milestone, kid_change) = with_empty_chain(&repo, "default@-", "");

    ok(detach_kid(&repo));

    assert_gone(&repo, &milestone);
    assert_gone(&repo, &kid_change);
    assert_eq!(repo.descriptions("default@-"), ["base"]);
}

// ---------------------------------------------------------------------------
// `--method squash`
// ---------------------------------------------------------------------------

/// `ji <command> <target> --source <source> --method squash`, run from `default`.
fn squash(repo: &TestRepo, command: &str, source: &str, target: &str) -> Output {
    ji(
        repo,
        repo.root(),
        &[command, target, "--source", source, "--method", "squash"],
    )
}

/// Everything another workspace could notice about the commits of `revset`:
/// change id, commit id, and description.
fn snapshot_of(repo: &TestRepo, revset: &str) -> String {
    repo.jj_query(
        repo.root(),
        revset,
        r#"change_id ++ " " ++ commit_id ++ " " ++ description ++ "\n""#,
    )
}

fn files(repo: &TestRepo, revision: &str) -> Vec<String> {
    repo.jj(&["file", "list", "--revision", revision])
        .lines()
        .map(str::to_string)
        .collect()
}

/// The files `revision` changes relative to its parents.
fn changed(repo: &TestRepo, revision: &str) -> Vec<String> {
    repo.jj(&["diff", "--revision", revision, "--name-only"])
        .lines()
        .map(str::to_string)
        .collect()
}

/// `default` on "DEFAULT WORK", `parent` on "PARENT WORK", and `kid` on "KID
/// WORK", built on it. Returns the directories of `parent` and `kid`.
fn with_parent_and_kid(repo: &TestRepo) -> (PathBuf, PathBuf) {
    let parent = with_parent(repo);
    repo.commit_file("default.txt", "default\n", "DEFAULT WORK");
    let kid = common::add_ws(repo, "kid", "parent@");
    std::fs::write(kid.join("kid.txt"), "kid\n").unwrap();
    repo.jj_at(&kid, &["describe", "--message", "KID WORK"]);
    (parent, kid)
}

/// The one merge under `default` has as parents DEFAULT WORK and the squashed
/// `kid_work`, which holds only `kid`'s content and sits on PARENT WORK.
#[track_caller]
fn assert_merged_above_the_parent(repo: &TestRepo, parent: &Path, kid_work: &str, before: &str) {
    assert_eq!(snapshot_of(repo, "parent@"), before);
    assert!(parent.join("parent.txt").exists() && !parent.join("kid.txt").exists());
    assert_eq!(files(repo, "parent@"), ["base.txt", "parent.txt"]);

    assert_eq!(repo.descriptions(&format!("{kid_work}-")), ["PARENT WORK"]);
    assert_eq!(changed(repo, kid_work), ["kid.txt"]);
    let merge = repo.change_id("::default@ & merges()");
    let mut merged = repo.change_ids(&format!("{merge}-"));
    let mut expected = [
        kid_work.to_string(),
        repo.change_id(r#"description("DEFAULT WORK\n")"#),
    ];
    merged.sort();
    expected.sort();
    assert_eq!(merged, expected);
    assert_eq!(
        files(repo, "default@"),
        ["base.txt", "default.txt", "kid.txt", "parent.txt"]
    );
}

#[test]
fn squash_close_keeps_a_parent_workspaces_commits() {
    let repo = TestRepo::new();
    let (parent, _) = with_parent_and_kid(&repo);
    let before = snapshot_of(&repo, "parent@");
    let kid_work = repo.change_id("kid@");

    ok(squash(&repo, "close", "kid", "default"));

    assert_merged_above_the_parent(&repo, &parent, &kid_work, &before);
    assert_eq!(repo.change_ids("default@ & merges()").len(), 1);
    assert!(!is_registered(&repo, "kid"));
}

#[test]
fn squash_transfer_keeps_a_parent_workspaces_commits() {
    let repo = TestRepo::new();
    let (parent, _) = with_parent_and_kid(&repo);
    let before = snapshot_of(&repo, "parent@");
    let kid_work = repo.change_id("kid@");

    ok(squash(&repo, "transfer", "kid", "default"));

    assert_merged_above_the_parent(&repo, &parent, &kid_work, &before);
    assert_eq!(
        repo.change_ids("kid@-"),
        repo.change_ids("default@-"),
        "both step forward from the merge"
    );
}

/// `kid` has K1, K2, and K3, and `sub` is built on K1.
#[test]
fn squash_keeps_commits_a_child_workspace_is_built_on() {
    let repo = TestRepo::new();
    let (kid, k1, k2) = with_kid(&repo);
    let sub = common::add_ws(&repo, "sub", &k1);
    repo.jj_at(&kid, &["new", "--message", "K3"]);
    std::fs::write(kid.join("k3.txt"), "k3\n").unwrap();
    repo.jj_at(&kid, &["status"]);
    let k3 = repo.change_id("kid@");
    let before = snapshot_of(&repo, &format!("{k1} | sub@"));

    ok(squash(&repo, "close", "kid", "default"));

    assert_eq!(snapshot_of(&repo, &format!("{k1} | sub@")), before);
    assert!(!sub.join("k2.txt").exists());
    assert_eq!(
        repo.change_ids(&format!("{k2}-")),
        std::slice::from_ref(&k1)
    );
    assert_eq!(changed(&repo, &k2), ["k2.txt", "k3.txt"]);
    assert_gone(&repo, &k3);
    let message = repo.jj_query(repo.root(), &k2, "description");
    assert!(
        message.contains("revision 1 of 2") && message.contains("revision 2 of 2"),
        "{message}"
    );
    assert!(!message.contains(&k1), "{message}");
    assert_eq!(
        files(&repo, "default@"),
        ["base.txt", "k1.txt", "k2.txt", "k3.txt"]
    );
}

#[test]
fn squash_refuses_when_every_commit_is_used_by_another_workspace() {
    for command in ["close", "transfer"] {
        let repo = TestRepo::new();
        let (_, k1, k2) = with_kid(&repo);
        common::add_ws(&repo, "sub", &k2);
        repo.jj(&["status"]);
        let before = op_head(&repo);

        let text = refused(&squash(&repo, command, "kid", "default"));

        assert!(
            text.contains("every commit") && text.contains("another workspace"),
            "{command}: {text}"
        );
        assert!(!text.contains("last common ancestor"), "{command}: {text}");
        assert_eq!(op_head(&repo), before, "{command}: no operation ran");
        assert!(is_registered(&repo, "kid"), "{command}");
        assert!(repo.rev_exists(&k1) && repo.rev_exists(&k2), "{command}");
    }
}

#[test]
fn squash_into_the_parent_itself_still_works() {
    let repo = TestRepo::new();
    with_parent_and_kid(&repo);
    let parent_work = snapshot_of(&repo, "parent@");
    let kid_work = repo.change_id("kid@");

    ok(squash(&repo, "close", "kid", "parent"));

    let merge = repo.change_id("::parent@ & merges()");
    assert_eq!(
        snapshot_of(&repo, &format!("{merge}- ~ {kid_work}")),
        parent_work
    );
    assert_eq!(changed(&repo, &kid_work), ["kid.txt"]);
    assert_eq!(
        files(&repo, "parent@"),
        ["base.txt", "kid.txt", "parent.txt"]
    );
    assert_eq!(repo.descriptions("default@"), ["DEFAULT WORK"]);
}

#[test]
fn squash_of_a_workspace_built_on_default_is_unchanged() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    repo.commit_file("default.txt", "default\n", "DEFAULT WORK");

    ok(squash(&repo, "close", "kid", "default"));

    assert_gone(&repo, &k2);
    assert_eq!(repo.descriptions(&format!("{k1}-")), ["base"]);
    assert_eq!(changed(&repo, &k1), ["k1.txt", "k2.txt"]);
    let message = repo.jj_query(repo.root(), &k1, "description");
    for section in [
        format!("### (ji::squash) revision 1 of 2 ({k1}) ###\n\nK1"),
        format!("### (ji::squash) revision 2 of 2 ({k2}) ###\n\nK2"),
    ] {
        assert!(message.contains(&section), "{message}");
    }
    assert_eq!(
        files(&repo, "default@"),
        ["base.txt", "default.txt", "k1.txt", "k2.txt"]
    );
}

/// `parent` on "PARENT WORK", then `kid` with K1 beside it and K2, a merge of
/// both. Both sides change `base.txt`, and K2 holds the resolution. The oldest
/// of `kid`'s commits is not above PARENT WORK, while K2 is. Returns the
/// directory of `kid`, which is on K2, and K1's change id.
fn with_parent_merged_into_kid(repo: &TestRepo) -> (PathBuf, String) {
    let parent = with_parent(repo);
    std::fs::write(parent.join("base.txt"), "parent's base\n").unwrap();
    repo.jj_at(&parent, &["status"]);
    repo.commit_file("default.txt", "default\n", "DEFAULT WORK");
    let kid = common::add_ws(repo, "kid", "default@-");
    std::fs::write(kid.join("k1.txt"), "k1\n").unwrap();
    std::fs::write(kid.join("base.txt"), "kid's base\n").unwrap();
    repo.jj_at(&kid, &["describe", "--message", "K1"]);
    let k1 = repo.change_id("kid@");
    repo.jj_at(&kid, &["new", "kid@", "parent@", "--message", "K2"]);
    assert_eq!(repo.rev_count("conflicts()"), 1, "setup: K2 conflicts");
    std::fs::write(kid.join("k2.txt"), "k2\n").unwrap();
    std::fs::write(kid.join("base.txt"), "resolved\n").unwrap();
    repo.jj_at(&kid, &["status"]);
    assert_eq!(repo.rev_count("conflicts()"), 0, "setup: K2 is resolved");
    (kid, k1)
}

/// Squash-close `kid`, on `kid@`, which descends from every commit of its own:
/// PARENT WORK is untouched and reaches `default`, and the one squashed commit
/// has exactly the content `kid@` had.
#[track_caller]
fn assert_squashed_into_the_head(repo: &TestRepo, gone: &[&str]) {
    let parent_before = snapshot_of(repo, "parent@");
    let head = repo.change_id("kid@");
    let content = repo.jj_query(repo.root(), "kid@", "commit_id");

    ok(squash(repo, "close", "kid", "default"));

    assert_eq!(snapshot_of(repo, "parent@"), parent_before);
    for id in gone {
        assert_gone(repo, id);
    }
    assert_eq!(repo.descriptions(&format!("{head}- & parent@")).len(), 1);
    assert_eq!(repo.rev_count(&format!("{head} & ::default@")), 1);
    assert_eq!(
        repo.jj(&["diff", "--from", &content, "--to", &head, "--summary"]),
        ""
    );
    assert_eq!(repo.rev_count("conflicts()"), 0);
    assert_eq!(
        repo.jj(&["file", "show", "--revision", "default@", "base.txt"]),
        "resolved"
    );
}

#[test]
fn squash_keeps_the_resolution_of_a_merge_with_the_target() {
    let repo = TestRepo::new();
    with_kid_bookmark_config(&repo);
    repo.commit_file("base.txt", "base", "base");
    let base = repo.change_id("@");
    let kid = common::add_ws(&repo, "kid", "@");
    repo.jj(&["new"]);
    repo.commit_file("base.txt", "target", "target work");
    let target = repo.change_id("@");
    std::fs::write(kid.join("base.txt"), "kid").unwrap();
    repo.jj_at(&kid, &["describe", "--message", "kid work"]);
    repo.jj_at(
        &kid,
        &["new", "@", "default@", "--message", "resolved merge"],
    );
    assert_eq!(repo.rev_count("conflicts()"), 1);
    std::fs::write(kid.join("base.txt"), "resolution").unwrap();
    repo.jj_at(
        &kid,
        &[
            "bookmark",
            "create",
            "kid",
            "--revision",
            "parents(@) ~ default@",
        ],
    );
    ok(squash(&repo, "close", "kid", "default"));
    assert_eq!(repo.rev_count("kid-"), 2);
    for parent in [base, target] {
        assert_eq!(repo.rev_count(&format!("kid- & {parent}")), 1);
    }
    assert_eq!(repo.rev_count("kid & conflicts()"), 0);
    assert_eq!(
        repo.jj(&["file", "show", "--revision", "kid", "base.txt"]),
        "resolution"
    );
}

#[test]
fn a_transfer_can_merge_after_squashing_its_own_working_copy() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    ok(squash(&repo, "transfer", "kid", "default"));
    assert_gone(&repo, &k2);
    assert_eq!(repo.rev_count(&format!("{k1} & ::default@ & ::kid@")), 1);
    assert_eq!(files(&repo, "default@"), ["base.txt", "k1.txt", "k2.txt"]);
}

#[test]
fn a_transfer_protects_a_workspace_that_joins_the_source_at_dispatch() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    let other = common::add_ws(&repo, "other", "default@-");
    let recorder = repo.env.jj_recorder();
    recorder.pause_before(&["squash", "--from"], 0);
    let out = run_while(
        &repo,
        &recorder,
        &[
            "transfer", "default", "--source", "kid", "--method", "squash",
        ],
        || {
            repo.jj_at(&other, &["edit", &k2]);
        },
    );
    assert!(!out.status.success());
    assert_eq!(repo.change_ids("other@"), [k2]);
    assert_eq!(repo.change_ids("other@-"), [k1]);
}

#[test]
fn squash_refuses_the_whole_range_if_another_workspace_joins_at_dispatch() {
    for command in ["close", "transfer"] {
        let repo = TestRepo::new();
        let (_, k1, k2) = with_kid(&repo);
        let before = snapshot_of(&repo, &k1);
        let other = common::add_ws(&repo, "other", "default@-");
        let recorder = repo.env.jj_recorder();
        recorder.pause_before(&["squash", "--from"], 0);
        let out = run_while(
            &repo,
            &recorder,
            &[command, "default", "--source", "kid", "--method", "squash"],
            || {
                repo.jj_at(&other, &["edit", &k1]);
            },
        );
        assert!(
            !out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        if command == "close" {
            let text = refused(&out);
            assert_mentions(&text, &["jj op revert"]);
            assert!(!text.contains("jj op restore"), "{text}");
        }
        assert_eq!(snapshot_of(&repo, &k1), before);
        assert_eq!(repo.change_ids(&format!("{k2}-")), [k1]);
    }
}

#[test]
fn squash_keeps_a_parent_workspaces_commits_that_were_merged_in() {
    let repo = TestRepo::new();
    let (_, k1) = with_parent_merged_into_kid(&repo);
    assert_squashed_into_the_head(&repo, &[&k1]);
    assert_eq!(
        files(&repo, "default@"),
        ["base.txt", "default.txt", "k1.txt", "k2.txt", "parent.txt"]
    );
}

#[test]
fn squash_combines_commits_above_a_merged_in_parent() {
    let repo = TestRepo::new();
    let (kid, k1) = with_parent_merged_into_kid(&repo);
    let k2 = repo.change_id("kid@");
    repo.jj_at(&kid, &["new", "--message", "K3"]);
    std::fs::write(kid.join("k3.txt"), "k3\n").unwrap();
    std::fs::write(kid.join("k1.txt"), "k1, edited by K3\n").unwrap();
    repo.jj_at(&kid, &["status"]);

    assert_squashed_into_the_head(&repo, &[&k1, &k2]);

    assert_eq!(
        files(&repo, "default@"),
        [
            "base.txt",
            "default.txt",
            "k1.txt",
            "k2.txt",
            "k3.txt",
            "parent.txt"
        ]
    );
    assert_eq!(
        repo.jj(&["file", "show", "--revision", "default@", "k1.txt"]),
        "k1, edited by K3"
    );
}

/// Revert the operation the message of `stderr` names, as it says to.
fn revert_the_forget(repo: &TestRepo, stderr: &str) {
    assert!(
        stderr.contains("`jj op revert <operation>`") && stderr.contains("`forget workspace`"),
        "{stderr}"
    );
    revert_operation(repo, "forget workspace");
}

fn revert_operation(repo: &TestRepo, description: &str) {
    let log = repo.jj(&[
        "--ignore-working-copy",
        "op",
        "log",
        "--no-graph",
        "--template",
        r#"id.short() ++ " " ++ description.first_line() ++ "\n""#,
    ]);
    let ops: Vec<_> = log
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, desc)| desc.starts_with(description))
        .collect();
    let [(id, _)] = ops[..] else {
        panic!("one {description}: {log}")
    };
    repo.jj(&["op", "revert", id]);
}

/// `other` moves after ji chose what to squash and before `kid` is forgotten.
/// The remedy ji gives restores `kid` and leaves `other` where it moved.
#[test]
fn squash_stops_when_a_workspace_moves_onto_a_commit_mid_close() {
    let repo = TestRepo::new();
    let (kid, k1, k2) = with_kid(&repo);
    let other = common::add_ws(&repo, "other", "default@-");
    let before = snapshot_of(&repo, &format!("{k1} | {k2}"));

    let recorder = repo.env.jj_recorder();
    let out = close_kid_while(
        &repo,
        &recorder,
        &["default", "--method", "squash"],
        &["workspace", "forget"],
        || {
            repo.jj_at(&other, &["new", &k1]);
        },
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert_eq!(snapshot_of(&repo, &format!("{k1} | {k2}")), before);
    assert_eq!(repo.rev_count("merges()"), 0, "{stderr}");
    assert!(
        stderr.contains(&k1) && !stderr.contains(&k2),
        "names only the commit in use: {stderr}"
    );
    assert!(stderr.contains("workspace kid was forgotten"), "{stderr}");
    assert!(
        !stderr.contains("jj op restore"),
        "would undo the move of `other` too: {stderr}"
    );
    assert!(!is_registered(&repo, "kid"), "{stderr}");

    revert_the_forget(&repo, &stderr);
    assert!(is_registered(&repo, "kid"));
    assert_eq!(repo.change_ids("kid@"), [k2.as_str()]);
    assert_eq!(repo.change_ids("other@-"), [k1.as_str()]);
    ok(ji(
        &repo,
        &kid,
        &["transfer", "default", "--method", "merge"],
    ));
}

#[test]
fn squash_close_reports_the_forget_when_its_last_check_fails() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    let before = snapshot_of(&repo, &format!("{k1} | {k2}"));
    let recorder = repo.env.jj_recorder();
    recorder.respond_once(
        &["--revision", &after_forget(&k1, &k2)],
        0,
        1,
        "",
        "Error: fixture query failed\n",
    );
    let out = repo
        .ji()
        .envs(recorder.env_map())
        .args(["close", "default", "--source", "kid", "--method", "squash"])
        .stdin(Stdio::null())
        .output()
        .expect("run ji");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert_eq!(snapshot_of(&repo, &format!("{k1} | {k2}")), before);
    assert!(stderr.contains("fixture query failed"), "{stderr}");
    assert!(
        stderr.contains("stopped before changing anything else"),
        "{stderr}"
    );
    assert!(stderr.contains("workspace kid was forgotten"), "{stderr}");
    revert_the_forget(&repo, &stderr);
    assert!(is_registered(&repo, "kid"));
}

/// Put an empty commit between K1 and K2. Every workspace stays where it is and
/// every head keeps its change id. Returns the commit's change id.
fn insert_after(repo: &TestRepo, k1: &str) -> String {
    repo.jj(&[
        "--ignore-working-copy",
        "new",
        "--no-edit",
        "--insert-after",
        k1,
        "--message",
        "INSERTED",
    ]);
    repo.change_id(r#"description("INSERTED\n")"#)
}

/// Nothing was squashed or merged: K1, the inserted commit, and K2 are still
/// one line.
#[track_caller]
fn assert_still_a_line(repo: &TestRepo, k1: &str, inserted: &str, k2: &str, stderr: &str) {
    assert_eq!(
        repo.change_ids(&format!("{k1}::{k2}")),
        [k2, inserted, k1],
        "{stderr}"
    );
    assert_eq!(repo.descriptions(&format!("{k1} | {k2}")), ["K2", "K1"]);
    assert_eq!(repo.rev_count("merges()"), 0, "{stderr}");
}

#[test]
fn squash_close_stops_when_a_commit_is_inserted_mid_close() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    let recorder = repo.env.jj_recorder();
    let mut inserted = String::new();
    let out = close_kid_while(
        &repo,
        &recorder,
        &["default", "--method", "squash"],
        &["workspace", "forget"],
        || inserted = insert_after(&repo, &k1),
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert_still_a_line(&repo, &k1, &inserted, &k2, &stderr);
    assert!(stderr.contains("commits to squash changed"), "{stderr}");
    assert!(stderr.contains("workspace kid was forgotten"), "{stderr}");
    revert_the_forget(&repo, &stderr);
    assert!(is_registered(&repo, "kid"));
    assert_still_a_line(&repo, &k1, &inserted, &k2, &stderr);
}

/// Held at the last read before the squash that names the commits to combine.
#[test]
fn squash_transfer_stops_when_a_commit_is_inserted_or_used_meanwhile() {
    for used in [false, true] {
        let repo = TestRepo::new();
        let (_, k1, k2) = with_kid(&repo);
        let other = common::add_ws(&repo, "other", "default@-");
        let recorder = repo.env.jj_recorder();
        recorder.pause_before(&["--revision", &format!("{k2} | {k1}")], 0);
        let mut inserted = None;
        let out = run_while(
            &repo,
            &recorder,
            &[
                "transfer", "default", "--source", "kid", "--method", "squash",
            ],
            || {
                if used {
                    repo.jj_at(&other, &["new", &k1]);
                } else {
                    inserted = Some(insert_after(&repo, &k1));
                }
            },
        );

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "used: {used}: {stderr}");
        assert!(stderr.contains("please retry"), "used: {used}: {stderr}");
        assert_eq!(repo.rev_count("merges()"), 0, "used: {used}: {stderr}");
        if let Some(inserted) = inserted {
            assert_still_a_line(&repo, &k1, &inserted, &k2, &stderr);
        } else {
            assert_eq!(repo.descriptions("other@-"), ["K1"], "{stderr}");
        }
        assert_eq!(repo.change_ids("kid@"), [k2.as_str()]);
    }
}

/// Move `other` onto K1 when ji rechecks the range before forgetting the
/// source. Proceeding would put the bookmark on the wrong commit or, with
/// no bookmark, squash fewer commits than planned.
#[test]
fn squash_close_refuses_before_forgetting_when_its_plan_is_outdated() {
    for bookmark in [true, false] {
        let repo = TestRepo::new();
        std::fs::create_dir_all(repo.root().join(".config")).unwrap();
        std::fs::write(
            repo.root().join(".config/ji.toml"),
            "workspace-path = '../{{ bookmark }}'\n",
        )
        .unwrap();
        let (_, k1, k2) = with_kid(&repo);
        if bookmark {
            repo.jj(&["bookmark", "create", "kid", "--revision", &k2]);
        }
        let other = common::add_ws(&repo, "other", "default@-");
        let base = repo.change_id("default@-");
        let before = snapshot_of(&repo, &format!("{k1} | {k2}"));

        let recorder = repo.env.jj_recorder();
        let range = format!(r#"{base}..{k2} ~ ::("default"@ | "other"@)"#);
        recorder.pause_before(&["--revision", &range], 1);
        let out = run_while(
            &repo,
            &recorder,
            &["close", "default", "--source", "kid", "--method", "squash"],
            || {
                repo.jj_at(&other, &["new", &k1]);
            },
        );

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "bookmark: {bookmark}: {stderr}");
        assert!(stderr.contains("please retry"), "{stderr}");
        assert!(is_registered(&repo, "kid"), "{stderr}");
        assert_eq!(snapshot_of(&repo, &format!("{k1} | {k2}")), before);
        assert_eq!(
            repo.jj(&[
                "bookmark",
                "list",
                "--template",
                "normal_target.change_id()"
            ]),
            if bookmark { k2.as_str() } else { "" }
        );
    }
}

// ---------------------------------------------------------------------------
// Closing a workspace that is on an empty merge
// ---------------------------------------------------------------------------

/// ji's config for these tests: the bookmark `kid` belongs to workspace `kid`.
fn with_kid_bookmark_config(repo: &TestRepo) {
    std::fs::create_dir_all(repo.root().join(".config")).unwrap();
    std::fs::write(
        repo.root().join(".config/ji.toml"),
        "workspace-path = '../{{ bookmark }}'\n",
    )
    .unwrap();
}

/// `kid` on an empty, undescribed merge of its own commit K1 with "PARENT WORK".
/// Its bookmark is on K1. `default` is on "DEFAULT WORK", or on an empty commit
/// if not `diverged`. Returns the change ids of K1 and the merge.
fn with_kid_on_an_empty_merge(repo: &TestRepo, diverged: bool) -> (String, String) {
    with_kid_bookmark_config(repo);
    with_parent(repo);
    if diverged {
        repo.commit_file("default.txt", "default\n", "DEFAULT WORK");
    }
    let kid = common::add_ws(repo, "kid", "default@-");
    std::fs::write(kid.join("k1.txt"), "k1\n").unwrap();
    repo.jj_at(&kid, &["describe", "--message", "K1"]);
    let k1 = repo.change_id("kid@");
    repo.jj(&["bookmark", "create", "kid", "--revision", &k1]);
    repo.jj_at(&kid, &["new", "kid@", "parent@"]);
    assert_eq!(repo.rev_count("kid@ & empty() & merges()"), 1, "setup");
    (k1, repo.change_id("kid@"))
}

fn close_kid(repo: &TestRepo, method: &str) -> Output {
    let mut args = vec!["close", "--source", "kid", "--method", method];
    if method != "detach" && method != "abandon" {
        args.push("default");
    }
    ji(repo, repo.root(), &args)
}

#[test]
fn close_keeps_the_empty_merge_the_source_is_on() {
    for colocated in [false, true] {
        for (method, diverged) in [
            ("merge", true),
            ("merge", false),
            ("squash", true),
            ("squash", false),
            ("fast-forward", false),
            ("adaptive", true),
            ("adaptive", false),
        ] {
            let case = format!("{method}, diverged: {diverged}, colocated: {colocated}");
            let repo = if colocated {
                TestRepo::colocated()
            } else {
                TestRepo::new()
            };
            let (k1, merge) = with_kid_on_an_empty_merge(&repo, diverged);
            let parent_work = snapshot_of(&repo, "parent@");

            let out = close_kid(&repo, method);

            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{case}: {stderr}");
            assert!(!is_registered(&repo, "kid"), "{case}");
            assert_eq!(snapshot_of(&repo, "parent@"), parent_work, "{case}");
            assert_eq!(
                repo.rev_count(&format!("::default@ & ({merge} | parent@)")),
                2,
                "{case}: the merge and PARENT WORK reach the target"
            );
            // A squash folds K1 into the merge.
            assert_eq!(repo.rev_exists(&k1), method != "squash", "{case}");
            let mut expected = vec![".config/ji.toml", "base.txt", "k1.txt", "parent.txt"];
            if diverged {
                expected.insert(2, "default.txt");
            }
            assert_eq!(files(&repo, "default@"), expected, "{case}");
            assert_eq!(repo.change_id("kid"), merge, "{case}: the bookmark");
            if method != "squash" {
                let description = repo.jj_query(repo.root(), &merge, "description");
                assert!(
                    description.starts_with("(ji::merge) "),
                    "{case}: {description}"
                );
            }
        }
    }
}

/// Detach keeps the source's work, and the merge is part of it, whether or not
/// a bookmark moves there.
#[test]
fn detach_keeps_the_empty_merge_the_source_is_on() {
    for bookmark in [true, false] {
        let repo = TestRepo::new();
        let (k1, merge) = with_kid_on_an_empty_merge(&repo, true);
        if !bookmark {
            repo.jj(&["bookmark", "delete", "kid"]);
        }
        ok(close_kid(&repo, "detach"));
        assert!(!is_registered(&repo, "kid"));
        assert!(repo.rev_exists(&merge), "bookmark: {bookmark}");
        assert_eq!(repo.rev_count(&format!("{merge}- & ({k1} | parent@)")), 2);
        if bookmark {
            assert_eq!(repo.change_id("kid"), merge);
        }
    }
}

/// Detach uses no sync state, so it works when ji cannot determine one: here
/// `default@` is divergent.
#[test]
fn detach_works_when_the_sync_state_is_unknown() {
    let repo = TestRepo::new();
    let (kid, k1, k2) = with_kid(&repo);
    let old = op_head(&repo).single().unwrap().as_str().to_string();
    repo.jj(&["describe", "--message", "DEFAULT ONE"]);
    repo.jj(&[
        "--at-operation",
        &old,
        "describe",
        "--message",
        "DEFAULT TWO",
    ]);
    repo.jj(&["status"]);
    assert_eq!(repo.rev_count("divergent()"), 2, "setup");
    let text = refused(&close_kid(&repo, "merge"));
    assert!(text.contains("sync state"), "setup: {text}");

    // Described, so only ji's own cleanup removes it.
    repo.jj_at(&kid, &["new", "--message", "wip"]);
    let empty = repo.change_id("kid@");
    ok(close_kid(&repo, "detach"));

    assert!(!is_registered(&repo, "kid"));
    assert_eq!(repo.change_ids(&format!("{k1}::{k2}")).len(), 2);
    assert_gone(&repo, &empty);
}

/// The source is on its step by then, so the transfer goes on and says what is
/// missing.
#[test]
fn a_transfer_reports_a_step_whose_author_was_not_set() {
    for method in ["merge", "squash"] {
        let repo = TestRepo::new();
        std::fs::create_dir_all(repo.root().join(".config")).unwrap();
        std::fs::write(
            repo.root().join(".config/ji.toml"),
            "ji-author = 'Bot <bot@example.com>'\n",
        )
        .unwrap();
        with_kid(&repo);
        let recorder = repo.env.jj_recorder();
        // The merge comes first, then the source's step, then the target's.
        recorder.respond_once(&["metaedit"], 1, 1, "", "Error: fixture author failed\n");
        let out = repo
            .ji()
            .envs(recorder.env_map())
            .args(["transfer", "default", "--source", "kid", "--method", method])
            .stdin(Stdio::null())
            .output()
            .expect("run ji");
        let out = ok(out);
        let text = String::from_utf8_lossy(&out.stderr);
        assert_mentions(&text, &["step kid", "fixture author failed"]);
        assert_eq!(repo.descriptions("default@"), ["(ji::step-forward)"]);
    }
}

/// Give the change `kid` is on a second, divergent commit, by rewriting it
/// twice from one operation.
fn diverge_kid(repo: &TestRepo, kid: &Path) {
    let old = op_head(repo).single().unwrap().as_str().to_string();
    let id = repo.change_id("kid@");
    for (at, year) in [("@", "2001"), (&old, "2002")] {
        let time = format!("{year}-02-03T04:05:06+07:00");
        repo.jj(&[
            "--at-operation",
            at,
            "metaedit",
            "--author-timestamp",
            &time,
            &id,
        ]);
    }
    repo.jj_at(kid, &["workspace", "update-stale"]);
    assert_eq!(repo.rev_count("divergent()"), 2, "setup");
}

#[test]
fn detach_keeps_a_divergent_empty_tip() {
    detach_with_divergent_empty_commit(false);
}

#[test]
fn detach_walks_past_a_divergent_empty_parent() {
    detach_with_divergent_empty_commit(true);
}

fn detach_with_divergent_empty_commit(interior: bool) {
    let repo = TestRepo::new();
    let (kid, _, _) = with_kid(&repo);
    repo.jj_at(&kid, &["new", "--message", "Milestone"]);
    diverge_kid(&repo, &kid);
    let divergent = repo.jj_query(repo.root(), "divergent()", "commit_id");
    let tip = interior.then(|| {
        repo.jj_at(&kid, &["new", "--message", "wip"]);
        repo.change_id("kid@")
    });

    ok(detach_kid(&repo));
    assert!(!is_registered(&repo, "kid"));
    assert_eq!(
        repo.jj_query(repo.root(), "divergent()", "commit_id"),
        divergent
    );
    if let Some(tip) = tip {
        assert_gone(&repo, &tip);
    }
}

/// A change id names no single commit when it is divergent, and detach needs
/// none unless a bookmark moves there. No other method can close this source.
#[test]
fn detach_works_when_the_sources_own_head_is_divergent() {
    for case in ["head", "beneath an empty commit", "empty merge"] {
        let repo = TestRepo::new();
        let kid = if case == "empty merge" {
            with_kid_on_an_empty_merge(&repo, true);
            repo.jj(&["bookmark", "delete", "kid"]);
            repo.tmp().join("kid")
        } else {
            with_kid(&repo).0
        };
        diverge_kid(&repo, &kid);
        let head = repo.jj_query(repo.root(), "kid@", "commit_id");
        let parents = repo.change_ids("kid@-");
        let empty = (case == "beneath an empty commit").then(|| {
            repo.jj_at(&kid, &["new", "--message", "wip"]);
            repo.change_id("kid@")
        });
        let text = refused(&close_kid(&repo, "merge"));
        assert!(text.contains("sync state"), "{case}: setup: {text}");

        ok(close_kid(&repo, "detach"));

        assert!(!is_registered(&repo, "kid"), "{case}");
        // Describing the merge gives it a new commit id.
        if case == "empty merge" {
            let kept = r#"description(glob:"(ji::merge) *") & merges()"#;
            assert_eq!(repo.change_ids(&format!("({kept})-")), parents, "{case}");
        } else {
            let visible = format!("{head} & ::visible_heads()");
            assert_eq!(repo.rev_count(&visible), 1, "{case}");
        }
        if let Some(empty) = empty {
            assert_gone(&repo, &empty);
        }
    }
}

/// jj keeps a merge that something else refers to, so ji leaves its
/// description alone.
#[test]
fn close_leaves_a_referenced_empty_merge_undescribed() {
    for referenced_by in ["bookmark", "tag", "workspace"] {
        let repo = TestRepo::new();
        let (_, merge) = with_kid_on_an_empty_merge(&repo, true);
        match referenced_by {
            "bookmark" => repo.jj(&["bookmark", "create", "mark", "--revision", &merge]),
            "tag" => repo.jj(&["tag", "set", "mark", "--revision", &merge]),
            _ => {
                // Give `sub` a child of the merge. Close refuses to proceed
                // when two workspaces share the same working-copy commit.
                common::add_ws(&repo, "sub", &merge);
                String::new()
            }
        };
        ok(close_kid(&repo, "merge"));
        assert_eq!(
            repo.jj_query(repo.root(), &merge, "description"),
            "",
            "{referenced_by}"
        );
        assert_eq!(repo.rev_count(&format!("::default@ & {merge}")), 1);
    }
}

#[test]
fn close_still_discards_an_ordinary_empty_commit() {
    for method in ["merge", "squash", "fast-forward", "detach"] {
        let repo = TestRepo::new();
        let (kid, _, k2) = with_kid(&repo);
        repo.jj_at(&kid, &["new"]);
        let empty = repo.change_id("kid@");
        ok(close_kid(&repo, method));
        assert_gone(&repo, &empty);
        assert_eq!(repo.rev_exists(&k2), method != "squash", "{method}");
        assert_eq!(
            repo.rev_count(r#"description(glob:"(ji::merge) *") & empty() & ~default@"#),
            0,
            "{method}"
        );
    }
}

#[test]
fn abandon_still_removes_an_empty_merge() {
    let repo = TestRepo::new();
    let (k1, merge) = with_kid_on_an_empty_merge(&repo, true);
    ok(close_kid(&repo, "abandon"));
    assert_gone(&repo, &merge);
    assert_gone(&repo, &k1);
    assert_eq!(repo.descriptions("parent@"), ["PARENT WORK"]);
}

/// If `jj describe` fails, ji stops before forgetting the source.
#[test]
fn close_stops_before_the_forget_if_it_cannot_keep_the_merge() {
    let repo = TestRepo::new();
    let (_, merge) = with_kid_on_an_empty_merge(&repo, true);
    let before = snapshot_of(&repo, "kid@ | default@");
    let recorder = repo.env.jj_recorder();
    recorder.respond_once(&["describe"], 0, 1, "", "Error: fixture describe failed\n");
    let out = repo
        .ji()
        .envs(recorder.env_map())
        .args(["close", "default", "--source", "kid", "--method", "merge"])
        .stdin(Stdio::null())
        .output()
        .expect("run ji");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("fixture describe failed"), "{stderr}");
    assert!(is_registered(&repo, "kid"), "{stderr}");
    assert_eq!(repo.change_ids("kid@"), [merge]);
    assert_eq!(snapshot_of(&repo, "kid@ | default@"), before);
}

// ---------------------------------------------------------------------------
// A source that changes while it is closed
// ---------------------------------------------------------------------------

/// Between ji's last check and `jj workspace forget`, the source gains a
/// commit above its head or, if the head is empty, below it. The target
/// lacks that commit, so close must report the change. Detach must also
/// avoid putting a bookmark on the old head.
#[track_caller]
fn assert_stops_when_the_source_gains_work(method: &str) {
    for how in [
        "new",
        "split",
        "edit an empty head",
        "split beneath an empty head",
        "insert beneath an empty head",
        "edit beneath an empty head",
    ] {
        let case = format!("{method}, {how}");
        let repo = TestRepo::new();
        with_kid_bookmark_config(&repo);
        let (kid, k1, k2) = with_kid(&repo);
        repo.jj(&["bookmark", "create", "kid", "--revision", &k1]);
        let late_file = kid.join("late.txt");
        if how == "split beneath an empty head" {
            std::fs::write(&late_file, "late\n").unwrap();
        }
        if how == "edit beneath an empty head" {
            // A loose commit to move content from, and one more empty commit.
            repo.jj_at(&kid, &["new", "default@-", "--message", "LOOSE"]);
            std::fs::write(&late_file, "late\n").unwrap();
            repo.jj_at(&kid, &["new", &k2]);
        }
        if how.ends_with("an empty head") {
            repo.jj_at(&kid, &["new"]);
        }
        repo.jj_at(&kid, &["status"]);
        let before = snapshot_of(&repo, "default@");

        let recorder = repo.env.jj_recorder();
        let mut args = vec!["--method", method];
        if method != "detach" {
            args.push("default");
        }
        let mut late = String::new();
        let out = close_kid_while(&repo, &recorder, &args, &["workspace", "forget"], || {
            let write = || std::fs::write(&late_file, "late\n").unwrap();
            match how {
                "new" => {
                    repo.jj_at(&kid, &["new", "--message", "LATE WORK"]);
                    write();
                }
                "split" => {
                    write();
                    repo.jj_at(&kid, &["split", "--message", "K2", "k2.txt"]);
                }
                "edit an empty head" => write(),
                "split beneath an empty head" => {
                    repo.jj_at(
                        &kid,
                        &["split", "--revision", "@-", "--message", "K2", "k2.txt"],
                    );
                }
                "insert beneath an empty head" => {
                    repo.jj_at(
                        &kid,
                        &[
                            "new",
                            "--no-edit",
                            "--insert-before",
                            "@",
                            "--message",
                            "LATE WORK",
                        ],
                    );
                }
                _ => {
                    let loose = r#"description("LOOSE\n")"#;
                    repo.jj_at(&kid, &["squash", "--from", loose, "--into", "@-"]);
                }
            }
            repo.jj_at(&kid, &["status"]);
            late = repo.change_id(&format!(
                r#"kid@ ~ empty() | (({k2}..kid@) & (files("late.txt") | description("LATE WORK\n")))"#
            ));
            assert_ne!(late, k2, "{case}: setup");
        });

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{case}: {stderr}");
        assert_eq!(snapshot_of(&repo, "default@"), before, "{case}: {stderr}");
        assert_eq!(repo.rev_count("merges()"), 0, "{case}: {stderr}");
        assert_eq!(repo.change_id("kid"), k1, "{case}: the bookmark");
        assert_eq!(repo.change_ids(&format!("{k1}::{k2}")).len(), 2, "{case}");
        assert!(
            stderr.contains("workspace kid was forgotten"),
            "{case}: {stderr}"
        );
        assert!(stderr.contains("gained work"), "{case}: {stderr}");
        assert!(!is_registered(&repo, "kid"), "{case}");

        revert_the_forget(&repo, &stderr);
        assert!(is_registered(&repo, "kid"), "{case}");
        assert_eq!(repo.rev_count(&format!("::kid@ & {late}")), 1, "{case}");
        ok(close_kid(&repo, "merge"));
        assert_eq!(repo.rev_count(&format!("::default@ & {late}")), 1, "{case}");
    }
}

#[test]
fn merge_close_stops_when_the_source_gains_work_before_the_forget() {
    assert_stops_when_the_source_gains_work("merge");
}

#[test]
fn squash_close_stops_when_the_source_gains_work_before_the_forget() {
    assert_stops_when_the_source_gains_work("squash");
}

#[test]
fn fast_forward_close_stops_when_the_source_gains_work_before_the_forget() {
    assert_stops_when_the_source_gains_work("fast-forward");
}

#[test]
fn detach_stops_when_the_source_gains_work_before_the_forget() {
    assert_stops_when_the_source_gains_work("detach");
}

/// The source's empty head is moved down, off the commit the plan would close.
#[test]
fn close_stops_when_the_source_leaves_its_effective_head_before_the_forget() {
    for method in ["merge", "squash", "fast-forward", "detach"] {
        let repo = TestRepo::new();
        let (kid, k1, k2) = with_kid(&repo);
        repo.jj_at(&kid, &["new", "--message", "wip"]);
        let before = snapshot_of(&repo, "default@");
        let recorder = repo.env.jj_recorder();
        let mut args = vec!["--method", method];
        if method != "detach" {
            args.push("default");
        }
        let out = close_kid_while(&repo, &recorder, &args, &["workspace", "forget"], || {
            repo.jj_at(&kid, &["rebase", "--revision", "@", "--onto", &k1]);
        });
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{method}: {stderr}");
        assert!(
            stderr.contains("moved or gained work"),
            "{method}: {stderr}"
        );
        assert_eq!(snapshot_of(&repo, "default@"), before, "{method}: {stderr}");
        assert!(repo.rev_exists(&k2), "{method}");
        revert_the_forget(&repo, &stderr);
        assert_eq!(repo.change_ids("kid@-"), [k1], "{method}");
    }
}

/// Another workspace's operation that started before ji's check, like a long
/// fetch, still shows the source where it was then. It did not move the source.
#[test]
fn close_ignores_an_operation_that_forked_before_its_check() {
    for method in ["merge", "squash", "fast-forward", "detach"] {
        let repo = TestRepo::new();
        repo.commit_file("base.txt", "base\n", "base");
        let kid = common::add_ws(&repo, "kid", "@");
        repo.jj(&["new"]);
        std::fs::write(kid.join("k1.txt"), "k1\n").unwrap();
        repo.jj_at(&kid, &["describe", "--message", "K1"]);
        let old = op_head(&repo).single().unwrap().as_str().to_string();
        repo.jj_at(&kid, &["new", "--message", "K2"]);
        std::fs::write(kid.join("k2.txt"), "k2\n").unwrap();
        repo.jj_at(&kid, &["status"]);

        let recorder = repo.env.jj_recorder();
        let mut args = vec!["--method", method];
        if method != "detach" {
            args.push("default");
        }
        let out = close_kid_while(&repo, &recorder, &args, &["workspace", "forget"], || {
            repo.jj(&[
                "--at-operation",
                &old,
                "bookmark",
                "create",
                "fetched",
                "--revision",
                "default@-",
            ]);
        });
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{method}: {stderr}");
        assert!(!is_registered(&repo, "kid"), "{method}");
        assert_eq!(repo.change_ids("fetched").len(), 1, "{method}");
    }
}

/// `jj workspace forget` unlinks a colocated Git worktree. Restoring the
/// workspace in jj leaves the worktree unlinked, so the recovery advice
/// includes a second command to restore colocation.
#[test]
fn the_advice_after_a_stopped_close_restores_a_colocated_workspace() {
    for method in ["merge", "squash", "fast-forward"] {
        for colocated in [true, false] {
            let case = format!("{method}, colocated: {colocated}");
            let repo = if colocated {
                TestRepo::colocated()
            } else {
                TestRepo::new()
            };
            let (kid, k1, _) = with_kid(&repo);
            let other = common::add_ws(&repo, "other", "default@-");
            assert_eq!(kid.join(".git").is_file(), colocated, "{case}: setup");

            let recorder = repo.env.jj_recorder();
            let out = close_kid_while(
                &repo,
                &recorder,
                &["default", "--method", method],
                &["workspace", "forget"],
                || {
                    if method == "squash" {
                        // Stopped by the check for commits in use instead.
                        repo.jj_at(&other, &["new", &k1]);
                    } else {
                        repo.jj_at(&kid, &["new", "--message", "LATE"]);
                    }
                },
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{case}: {stderr}");
            assert!(!kid.join(".git").exists(), "{case}: the forget unlinks it");

            revert_the_forget(&repo, &stderr);
            let second = format!(
                "then `jj git colocation enable` in {}",
                kid.canonicalize().unwrap().display()
            );
            assert_eq!(stderr.contains(&second), colocated, "{case}: {stderr}");
            assert_eq!(stderr.contains("colocation"), colocated, "{case}: {stderr}");
            if colocated {
                repo.jj_at(&kid, &["git", "colocation", "enable"]);
                assert!(kid.join(".git").is_file(), "{case}");
                let status = repo.jj_at(&kid, &["git", "colocation", "status"]);
                assert!(
                    status.contains("is currently colocated"),
                    "{case}: {status}"
                );
            }
            assert!(is_registered(&repo, "kid"), "{case}");
            repo.jj_at(&kid, &["status"]);
            ok(close_kid(&repo, "merge"));
        }
    }
}

/// If a step fails after ji forgets the source, the recovery hint names the
/// Git worktree only if this close unlinked it.
#[test]
fn a_failed_step_after_the_forget_says_how_to_restore_the_git_worktree() {
    for (method, needle) in [
        ("abandon", &["abandon", "--"][..]),
        ("merge", &["new"][..]),
        ("squash", &["squash"]),
        ("fast-forward", &["edit"]),
    ] {
        for (colocated, fail_forget) in [(true, false), (false, false), (true, true)] {
            let case = format!("{method}, colocated: {colocated}, fail forget: {fail_forget}");
            let repo = if colocated {
                TestRepo::colocated()
            } else {
                TestRepo::new()
            };
            let (kid, _, k2) = with_kid(&repo);
            let recorder = repo.env.jj_recorder();
            let needle = if fail_forget {
                &["workspace", "forget"][..]
            } else {
                needle
            };
            recorder.respond_once(needle, 0, 1, "", "Error: fixture step failed\n");
            let mut args = vec!["close", "--source", "kid", "--method", method];
            if method != "abandon" {
                args.push("default");
            }
            let out = repo
                .ji()
                .envs(recorder.env_map())
                .args(args)
                .stdin(Stdio::null())
                .output()
                .expect("run ji");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{case}: {stderr}");
            assert!(stderr.contains("fixture step failed"), "{case}: {stderr}");
            let unlinked = colocated && !fail_forget;
            let second = format!(
                ", then `jj git colocation enable` in {})",
                kid.canonicalize().unwrap().display()
            );
            assert_eq!(stderr.contains(&second), unlinked, "{case}: {stderr}");
            assert_eq!(stderr.contains("colocation"), unlinked, "{case}: {stderr}");
            assert_eq!(
                kid.join(".git").is_file(),
                colocated && fail_forget,
                "{case}"
            );

            if fail_forget {
                let (_, tail) = stderr
                    .split_once("jj op restore ")
                    .unwrap_or_else(|| panic!("{case}: {stderr}"));
                repo.jj(&["op", "restore", &tail[..12]]);
            } else {
                assert!(!stderr.contains("jj op restore"), "{case}: {stderr}");
                assert_mentions(&stderr, &["may have recorded", "jj op log"]);
                assert!(
                    !stderr.contains("jj op revert")
                        && !stderr.contains("before changing anything else"),
                    "{case}: {stderr}"
                );
                // The recorder blocked the next command. Only `jj workspace forget` ran.
                revert_operation(&repo, "forget workspace");
            }
            if unlinked {
                repo.jj_at(&kid, &["git", "colocation", "enable"]);
            }
            assert_eq!(kid.join(".git").is_file(), colocated, "{case}");
            assert_eq!(repo.change_ids("kid@"), [k2.as_str()], "{case}");
            repo.jj_at(&kid, &["status"]);
            ok(close_kid(&repo, "merge"));
        }
    }
}

/// ji has described the merge by the time the close stops, and says so.
#[test]
fn a_stopped_close_says_that_it_described_the_merge() {
    for fail_forget in [true, false] {
        let repo = TestRepo::new();
        let (_, merge) = with_kid_on_an_empty_merge(&repo, true);
        let kid = repo.tmp().join("kid");
        let recorder = repo.env.jj_recorder();
        if fail_forget {
            recorder.respond_once(
                &["workspace", "forget"],
                0,
                1,
                "",
                "Error: fixture forget failed\n",
            );
        }
        let args = ["default", "--method", "merge"];
        let needle: &[&str] = &["workspace", "forget"];
        let out = close_kid_while(&repo, &recorder, &args, needle, || {
            if !fail_forget {
                repo.jj_at(&kid, &["new", "--message", "LATE WORK"]);
            }
        });
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{stderr}");
        assert!(
            stderr.contains(&format!("described the empty merge {merge}")),
            "fail_forget: {fail_forget}: {stderr}"
        );
        assert_eq!(is_registered(&repo, "kid"), fail_forget, "{stderr}");
        assert!(
            repo.jj_query(repo.root(), &merge, "description")
                .starts_with("(ji::merge) ")
        );
        assert_eq!(stderr.contains("jj op restore"), fail_forget, "{stderr}");
        if !fail_forget {
            assert!(
                stderr.contains("; ji had also described the empty merge"),
                "{stderr}"
            );
            revert_the_forget(&repo, &stderr);
            assert_eq!(repo.descriptions("kid@"), ["LATE WORK"]);
            assert!(
                repo.jj_query(repo.root(), &merge, "description")
                    .starts_with("(ji::merge) ")
            );
        }
    }
}

/// Operations that leave the source's head in place do not stop a close, and an
/// edit to the commit being closed is included.
#[test]
fn close_ignores_other_operations_before_the_forget() {
    for method in ["merge", "squash", "fast-forward"] {
        for how in ["another workspace commits", "the head is edited"] {
            let case = format!("{method}, {how}");
            let repo = TestRepo::new();
            let (kid, _, _) = with_kid(&repo);
            let other = common::add_ws(&repo, "other", "default@-");
            let recorder = repo.env.jj_recorder();
            let edited = how == "the head is edited";
            let out = close_kid_while(
                &repo,
                &recorder,
                &["default", "--method", method],
                &["workspace", "forget"],
                || {
                    let at = if edited { &kid } else { &other };
                    std::fs::write(at.join("late.txt"), "late\n").unwrap();
                    repo.jj_at(at, &["status"]);
                    if !edited {
                        repo.jj_at(at, &["new", "--message", "OTHER"]);
                    }
                },
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{case}: {stderr}");
            assert!(!is_registered(&repo, "kid"), "{case}");
            assert_eq!(
                files(&repo, "default@").contains(&"late.txt".to_string()),
                edited,
                "{case}"
            );
        }
    }
}

/// Edits jj has not recorded yet when the close starts are part of it.
#[test]
fn close_includes_unsaved_edits_of_the_source() {
    for method in ["merge", "squash", "fast-forward"] {
        for on_empty_head in [false, true] {
            let case = format!("{method}, on an empty head: {on_empty_head}");
            let repo = TestRepo::new();
            let (kid, _, _) = with_kid(&repo);
            if on_empty_head {
                repo.jj_at(&kid, &["new"]);
            }
            std::fs::write(kid.join("unsaved.txt"), "unsaved\n").unwrap();
            let out = close_kid(&repo, method);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{case}: {stderr}");
            assert!(!is_registered(&repo, "kid"), "{case}");
            assert!(
                files(&repo, "default@").contains(&"unsaved.txt".to_string()),
                "{case}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Deleting a directory that holds another workspace
// ---------------------------------------------------------------------------

/// `ji close --source <source> --method <method> <extra…>`, run from `default`.
fn close_from_default(repo: &TestRepo, source: &str, method: &str, extra: &[&str]) -> Output {
    let mut args = vec!["close", "--source", source, "--method", method];
    if method != "detach" && method != "abandon" {
        args.push("default");
    }
    args.extend_from_slice(extra);
    ji(repo, repo.root(), &args)
}

/// A workspace named `name` at `outer/name`, built on `rev`.
fn nest(repo: &TestRepo, outer: &Path, name: &str, rev: &str) -> PathBuf {
    let path = outer.join(name);
    repo.jj(&[
        "workspace",
        "add",
        "--revision",
        rev,
        "--name",
        name,
        path.to_str().unwrap(),
    ]);
    path
}

#[test]
fn close_with_deletion_refuses_a_symlink_before_forgetting() {
    let repo = TestRepo::new();
    let (kid, _, k2) = with_kid(&repo);
    let moved = repo.tmp().join("moved");
    std::fs::rename(&kid, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &kid).unwrap();

    let text = refused(&abandon(&repo, "kid", &["--delete-files"]));
    assert!(
        text.contains(&format!(
            "it is a symlink, and the files were kept at {}",
            moved.display()
        )),
        "{text}"
    );
    assert!(is_registered(&repo, "kid"), "{text}");
    assert_eq!(repo.change_ids("kid@"), [k2]);
    assert!(kid.is_symlink() && moved.join(".jj").is_dir());
}

#[test]
fn closing_with_deletion_refuses_while_a_workspace_is_nested_inside() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let kid = nest(&repo, &parent, "kid", "parent@");
    let grandkid = nest(&repo, &kid, "grandkid", "parent@");
    let before = op_head(&repo);

    for method in ["detach", "abandon", "merge"] {
        let text = refused(&close_from_default(
            &repo,
            "parent",
            method,
            &["--delete-files"],
        ));
        for expected in [
            format!("refusing to delete {}: ", parent.display()),
            format!("kid at {}", kid.display()),
            format!("grandkid at {}", grandkid.display()),
            "close parent without deleting its files".to_string(),
        ] {
            assert!(text.contains(&expected), "{method}: {expected}: {text}");
        }
        assert!(kid.is_dir() && grandkid.is_dir(), "{method}");
        assert!(parent.join("parent.txt").is_file(), "{method}");
        assert!(is_registered(&repo, "parent"), "{method}");
        assert_eq!(op_head(&repo), before, "{method}: nothing changed");
    }
}

/// ji describes an empty merge the source is on, right before it forgets the
/// source. A close refused over its files must not get that far.
#[test]
fn a_refused_deletion_leaves_an_empty_merge_undescribed() {
    for method in ["merge", "detach"] {
        let repo = TestRepo::new();
        let (_, merge) = with_kid_on_an_empty_merge(&repo, true);
        nest(&repo, &repo.tmp().join("kid"), "sub", "default@-");
        let before = op_head(&repo);

        let text = refused(&close_from_default(
            &repo,
            "kid",
            method,
            &["--delete-files"],
        ));

        assert!(text.contains("sub at "), "{method}: {text}");
        assert_eq!(
            repo.jj_query(repo.root(), &merge, "description"),
            "",
            "{method}"
        );
        assert_eq!(op_head(&repo), before, "{method}: nothing changed");
    }
}

#[test]
fn closing_without_deletion_allows_a_nested_workspace() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let kid = nest(&repo, &parent, "kid", "parent@");

    ok(close_from_default(&repo, "parent", "detach", &[]));

    assert!(!is_registered(&repo, "parent"));
    assert!(is_registered(&repo, "kid"));
    assert!(kid.is_dir() && parent.join("parent.txt").is_file());
}

#[test]
fn a_nested_registration_whose_directory_is_gone_does_not_block() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let kid = nest(&repo, &parent, "kid", "parent@");
    std::fs::remove_dir_all(&kid).unwrap();

    ok(close_from_default(
        &repo,
        "parent",
        "detach",
        &["--delete-files"],
    ));

    assert!(!is_registered(&repo, "parent"));
    assert!(!parent.exists());
}

/// jj records where a workspace was created, not where it is now.
#[test]
fn a_moved_nested_workspace_still_blocks() {
    for (case, moved, still_loads) in [
        ("equal depth", "kid2", true),
        ("one level deeper", "sub/kid", false),
        ("inside a .git directory", "vendor/.git/kid", false),
    ] {
        let repo = TestRepo::new();
        let parent = with_parent(&repo);
        let kid = nest(&repo, &parent, "kid", "parent@");
        let moved = parent.join(moved);
        std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
        std::fs::rename(&kid, &moved).unwrap();
        std::fs::write(moved.join("unsaved.txt"), "unsaved\n").unwrap();
        let loads = repo
            .env
            .jj_output(&moved, &["--ignore-working-copy", "workspace", "root"]);
        assert_eq!(loads.status.success(), still_loads, "{case}: setup");

        let text = refused(&close_from_default(
            &repo,
            "parent",
            "detach",
            &["--delete-files"],
        ));

        assert!(
            text.contains(&format!(
                "a workspace not registered here at {} (it may belong to another repository; \
                 move it, or remove it if unused)",
                moved.display()
            )),
            "{case}: {text}"
        );
        assert!(moved.join("unsaved.txt").is_file(), "{case}");
        assert!(is_registered(&repo, "parent"), "{case}");
    }
}

/// The usual end of a nested workspace: its work goes to the workspace around
/// it, and only its own directory is deleted.
#[test]
fn a_nested_workspace_closes_into_its_parent_and_is_deleted() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let kid = nest(&repo, &parent, "kid", "parent@");
    std::fs::write(kid.join("kid.txt"), "kid\n").unwrap();
    repo.jj_at(&kid, &["describe", "--message", "KID WORK"]);

    ok(ji(
        &repo,
        &parent,
        &["close", "parent", "--source", "kid", "--delete-files"],
    ));

    assert!(!is_registered(&repo, "kid") && !kid.exists());
    assert!(is_registered(&repo, "parent"));
    for file in ["parent.txt", "kid.txt"] {
        assert!(parent.join(file).is_file(), "{file}");
    }
}

/// The directories of two workspaces were exchanged, so the path recorded for
/// one leads to the other's files.
#[test]
fn closing_with_deletion_refuses_when_the_directory_belongs_to_another_workspace() {
    let repo = TestRepo::new();
    repo.commit_file(".gitignore", "ignored.txt\n", "base");
    let [a, b] = ["main.a", "main.b"].map(|name| common::add_ws(&repo, name, "@"));
    std::fs::write(b.join("ignored.txt"), "only copy\n").unwrap();
    let aside = repo.tmp().join("aside");
    std::fs::rename(&a, &aside).unwrap();
    std::fs::rename(&b, &a).unwrap();
    std::fs::rename(&aside, &b).unwrap();

    let text = refused(&close_from_default(
        &repo,
        "main.a",
        "detach",
        &["--delete-files"],
    ));

    assert!(
        text.contains(&format!(
            "refusing to use {}: it is workspace main.b, not main.a",
            a.display()
        )),
        "{text}"
    );
    assert!(is_registered(&repo, "main.a") && is_registered(&repo, "main.b"));
    assert!(a.is_dir() && b.is_dir());
    assert_eq!(
        std::fs::read_to_string(a.join("ignored.txt")).unwrap(),
        "only copy\n"
    );
}

#[test]
fn a_moved_workspace_with_an_uppercase_marker_blocks_deletion() {
    let repo = TestRepo::new();
    let (kid, _, _) = with_kid(&repo);
    let other = common::add_ws(&repo, "other", "default@-");
    let moved = kid.join("moved");
    std::fs::rename(other, &moved).unwrap();
    std::fs::rename(moved.join(".jj"), moved.join(".JJ")).unwrap();
    let out = close_from_default(&repo, "kid", "detach", &["--delete-files"]);
    assert_mentions(&refused(&out), &[moved.to_str().unwrap()]);
    assert!(moved.join(".JJ").is_dir() && is_registered(&repo, "kid"));
}

#[test]
fn a_replaced_workspace_marker_blocks_the_final_delete() {
    let repo = TestRepo::new();
    let (kid, _, _) = with_kid(&repo);
    let recorder = repo.env.jj_recorder();
    let out = close_kid_while(
        &repo,
        &recorder,
        &["--method", "detach", "--delete-files"],
        &["git", "colocation", "status"],
        || {
            std::fs::rename(kid.join(".jj"), repo.tmp().join("old-marker")).unwrap();
            std::fs::create_dir(kid.join(".jj")).unwrap();
        },
    );
    assert_mentions(&refused(&out), &[".jj", "kept"]);
    assert!(kid.join(".jj").is_dir() && !is_registered(&repo, "kid"));
}

/// A workspace created after the close's own check, which the final one finds.
/// Nothing else goes wrong here, so the exit status is that refusal's.
#[test]
fn a_workspace_created_mid_close_keeps_the_files_and_fails_the_close() {
    let repo = TestRepo::new();
    let (kid, _, _) = with_kid(&repo);
    let recorder = repo.env.jj_recorder();
    let mut nested = None;
    // The last call of the close itself, so everything it checks is behind.
    recorder.pause_before(&["git", "colocation", "status"], 0);
    let args = [
        "close",
        "--source",
        "kid",
        "--method",
        "detach",
        "--delete-files",
    ];
    let out = run_while(&repo, &recorder, &args, || {
        assert!(!is_registered(&repo, "kid"), "setup: held after the forget");
        nested = Some(nest(&repo, &kid, "sub", "default@-"));
    });

    let stderr = String::from_utf8_lossy(&out.stderr);
    let nested = nested.unwrap();
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(!stderr.contains("closed with error"), "{stderr}");
    for expected in [
        format!(
            "workspace kid was closed, but {} was not removed",
            kid.display()
        ),
        format!("sub at {}", nested.display()),
    ] {
        assert!(stderr.contains(&expected), "{expected}: {stderr}");
    }
    assert!(kid.join("k1.txt").is_file() && nested.join(".jj").is_dir());
}

/// The check can take seconds, so ji says what it is doing.
#[test]
fn a_close_that_deletes_files_announces_its_check() {
    for delete in [false, true] {
        let repo = TestRepo::new();
        let (kid, _, _) = with_kid(&repo);
        let extra: &[&str] = if delete { &["--delete-files"] } else { &[] };
        let out = ok(close_from_default(&repo, "kid", "detach", extra));
        let line = format!("(ji)::checking {} for other workspaces\n", kid.display());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stderr.contains(&line), delete, "{stderr}");
    }
}

/// Rename the original checkout's workspace to `main` and add a linked one named
/// `default`. The directory holding the repository is then closable by name.
/// Returns the linked workspace.
fn with_renamed_original(repo: &TestRepo) -> PathBuf {
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj(&["workspace", "rename", "main"]);
    common::add_ws(repo, "default", "main@")
}

#[test]
fn close_never_suggests_forgetting_the_worktree_jj_opens_git_through() {
    let repo = TestRepo::linked_colocated();
    let linked = with_renamed_original(&repo);
    for delete in [false, true] {
        let mut args = vec!["close", "--source", "main", "--method", "detach"];
        if delete {
            args.push("--delete-files");
        }
        let text = refused(&ji(&repo, &linked, &args));
        assert!(!text.contains("jj workspace forget"), "{text}");
        assert!(!text.contains("without deleting its files"), "{text}");
        assert!(text.contains("opened through this directory"), "{text}");
        assert!(is_registered(&repo, "main"));
        assert!(repo.root().join(".git").is_file());
    }
}

#[test]
fn closing_with_deletion_refuses_to_delete_the_repository() {
    for colocated in [false, true] {
        let repo = if colocated {
            TestRepo::colocated()
        } else {
            TestRepo::new()
        };
        let linked = with_renamed_original(&repo);
        for method in ["detach", "merge"] {
            let case = format!("{method}, colocated: {colocated}");
            let mut args = vec![
                "close",
                "--source",
                "main",
                "--method",
                method,
                "--delete-files",
            ];
            if method == "merge" {
                args.push("default");
            }
            let out = ji(&repo, &linked, &args);

            assert!(
                repo.root().join(".jj/repo/store").is_dir(),
                "{case}: the repository was deleted"
            );
            assert!(
                refused(&out).contains(&format!(
                    "refusing to delete {}: it contains this repository. Close main without \
                     deleting its files.",
                    repo.root().display()
                )),
                "{case}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(is_registered(&repo, "main"), "{case}");
        }
    }
}

#[test]
fn closing_the_workspace_that_holds_the_repository_works_without_deletion() {
    for colocated in [false, true] {
        let repo = if colocated {
            TestRepo::colocated()
        } else {
            TestRepo::new()
        };
        let linked = with_renamed_original(&repo);

        ok(ji(
            &repo,
            &linked,
            &["close", "--source", "main", "--method", "detach"],
        ));

        assert!(repo.root().join("base.txt").is_file());
        assert_eq!(repo.registered_workspaces(&linked), ["default"]);
        ok(ji(&repo, &linked, &["ls"]));
        std::fs::write(linked.join("later.txt"), "later\n").unwrap();
        repo.jj_at(&linked, &["describe", "--message", "LATER"]);
        assert_eq!(
            repo.jj_at(
                &linked,
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    "@ | @-",
                    "--template",
                    r#"description.first_line() ++ "\n""#,
                ],
            ),
            "LATER\nbase"
        );
    }
}

/// ji deletes the files last, so it can detect a workspace restored
/// after `jj workspace forget`.
#[test]
fn a_workspace_restored_mid_close_keeps_its_files() {
    let repo = TestRepo::new();
    let (kid, k1, k2) = with_kid(&repo);
    let recorder = repo.env.jj_recorder();
    recorder.pause_before(&["--revision", &after_forget(&k1, &k2)], 0);
    let args = [
        "close",
        "--source",
        "kid",
        "--method",
        "abandon",
        "--delete-files",
    ];
    let out = run_while(&repo, &recorder, &args, || {
        assert!(!is_registered(&repo, "kid"), "setup: held after the forget");
        repo.jj(&["undo"]);
        std::fs::write(kid.join("unsaved.txt"), "unsaved\n").unwrap();
    });

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(is_registered(&repo, "kid"), "{stderr}");
    assert!(
        stderr.contains("removing refused")
            && stderr.contains(&format!("kid at {}", kid.display())),
        "{stderr}"
    );
    for file in ["k1.txt", "k2.txt", "unsaved.txt"] {
        assert!(kid.join(file).is_file(), "{file}: {stderr}");
    }
}

// ---------------------------------------------------------------------------
// ji's own state in `.ji`
// ---------------------------------------------------------------------------

/// A symlinked `.ji` turns logging off with a warning. The command still works,
/// and nothing is written into the directory the link names.
#[test]
fn logging_with_a_symlinked_ji_dir_warns_and_still_works() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    let ls = || {
        let mut cmd = common::ji_in(&repo.env, repo.root());
        cmd.env("JI_LOG", "1").arg("ls").stdin(Stdio::null());
        ok(cmd.output().expect("run ji ls"))
    };
    let ji_dir = repo.root().join(".ji");

    // Control: a real directory gets the log.
    let control = ls();
    let log = std::fs::read_to_string(ji_dir.join("subprocess.log")).unwrap();
    assert!(log.contains("workspace list"), "{log}");
    std::fs::remove_dir_all(&ji_dir).unwrap();

    let outside = repo.tmp().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, &ji_dir).unwrap();
    let linked = ls();

    let written: Vec<_> = std::fs::read_dir(&outside)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(written.is_empty(), "written through the link: {written:?}");
    let stderr = String::from_utf8_lossy(&linked.stderr);
    assert!(
        stderr.contains("(ji)::log:") && stderr.contains("symbolic link"),
        "{stderr}"
    );
    assert_eq!(linked.stdout, control.stdout);
}

// ---------------------------------------------------------------------------
// `ji new --nested`
// ---------------------------------------------------------------------------

/// Where nested workspaces go, below the workspace they are created in.
const NESTED: &str = ".ji/workspaces";

/// `ji new <bookmark> --nested <extra…>` in `cwd`.
fn new_nested(repo: &TestRepo, cwd: &Path, bookmark: &str, extra: &[&str]) -> Output {
    let mut args = vec!["new", bookmark, "--nested"];
    args.extend_from_slice(extra);
    ji(repo, cwd, &args)
}

/// The path a successful `ji new --nested` printed, read as a script would.
#[track_caller]
fn printed_path(out: &Output) -> PathBuf {
    let path = out.stdout.strip_suffix(b"\n").expect("a trailing newline");
    assert!(!path.is_empty() && !path.contains(&b'\n'), "{path:?}");
    PathBuf::from(OsStr::from_bytes(path))
}

/// [`new_nested`], asserted to have succeeded. Returns the new directory.
#[track_caller]
fn nested(repo: &TestRepo, cwd: &Path, bookmark: &str, extra: &[&str]) -> PathBuf {
    printed_path(&ok(new_nested(repo, cwd, bookmark, extra)))
}

/// Where `ji new --nested` puts the workspace `leaf` when run in `outer`.
fn nested_in(outer: &Path, leaf: &str) -> PathBuf {
    std::fs::canonicalize(outer)
        .unwrap()
        .join(NESTED)
        .join(leaf)
}

/// The error message of a `ji new --nested` that failed without printing a path.
#[track_caller]
fn nested_refused(o: &Output) -> String {
    let text = refused(o);
    assert_eq!(String::from_utf8_lossy(&o.stdout), "", "{text}");
    text
}

/// `text` holds every one of `expected`.
#[track_caller]
fn assert_mentions(text: &str, expected: &[&str]) {
    for wanted in expected {
        assert!(text.contains(wanted), "{wanted}: {text}");
    }
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn git_status(repo: &TestRepo, cwd: &Path) -> String {
    let out = repo
        .env
        .audited_utility(&real_git(&repo.env), cwd, &["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

fn entries(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

#[test]
fn nested_prints_only_the_path_and_leaves_the_shell_alone() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    let directive = repo.tmp().join("directive");
    std::fs::write(&directive, "").unwrap();

    for (bookmark, directive_file) in [("feat", Some(directive.as_path())), ("bare", None)] {
        let out = ok(ji_with(
            &repo,
            repo.root(),
            &["new", bookmark, "--nested"],
            directive_file,
        ));

        let expected = nested_in(repo.root(), &format!("main.{bookmark}"));
        assert_eq!(
            out.stdout,
            [expected.as_os_str().as_bytes(), b"\n"].concat()
        );
        assert!(expected.join("base.txt").is_file());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("(ji)::cd"), "{stderr}");
    }
    assert_eq!(std::fs::read(&directive).unwrap(), b"");

    let mut cmd = common::ji_in(&repo.env, repo.root());
    cmd.env("JI_LOG", "1").args(["new", "logged", "--nested"]);
    let out = ok(cmd.stdin(Stdio::null()).output().unwrap());
    assert_eq!(printed_path(&out), nested_in(repo.root(), "main.logged"));
    assert!(repo.root().join(".ji/subprocess.log").is_file());
}

/// The workspace is there even though nobody could read where, so the error has
/// to say it: running the command again would be refused.
#[test]
fn nested_says_what_it_created_when_the_path_cannot_be_printed() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut cmd = common::ji_in(&repo.env, repo.root());
    let out = cmd
        .args(["new", "feat", "--nested"])
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap();

    let text = refused(&out);
    let leaf = nested_in(repo.root(), "main.feat");
    assert_mentions(
        &text,
        &[&format!(
            "created the workspace at {}, but could not print its path",
            leaf.display()
        )],
    );
    assert!(leaf.is_dir() && is_registered(&repo, "main.feat"));
}

/// [`nested_refuses_if_its_directory_is_moved_out_during_creation`], once the
/// workspace exists: its path no longer leads to a place inside the parent.
#[test]
fn nested_prints_no_path_if_a_hook_moves_its_directory_out() {
    let repo = HookRepo::new();
    let parent = common::add_ws(&repo.base, "parent", "@");
    // As deep as the original, so the relative link to the repository still works.
    let outside = repo.base.tmp().join("a/b/outside");
    std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
    let dir = parent.join(NESTED);
    repo.with_hook(&format!(
        "mv '{dir}' '{outside}' && ln -s '{outside}' '{dir}'",
        dir = dir.display(),
        outside = outside.display()
    ));
    ok(repo.ji(&["config", "approvals", "add", "--configured", "--yes"]));

    let mut cmd = repo.command(&["new", "feat", "--nested"]);
    let text = nested_refused(&cmd.current_dir(&parent).output().unwrap());

    assert_mentions(
        &text,
        &[
            "created workspace repo.feat, but its directory was moved",
            &format!("{NESTED} is a symbolic link"),
        ],
    );
    assert!(outside.join("repo.feat/base.txt").is_file());
}

#[test]
fn ordinary_new_prints_nothing_on_stdout() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    let out = ok(new_at(&repo, repo.root(), "feat", "feat", &[]));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
}

#[test]
fn nested_lands_in_the_current_workspace() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let sub = parent.join("sub/dir");
    std::fs::create_dir_all(&sub).unwrap();

    let kid = nested(&repo, &parent, "kid", &[]);
    assert_eq!(kid, nested_in(&parent, "main.kid"));
    for (cwd, bookmark, outer) in [
        (repo.root(), "from-default", repo.root()),
        (&sub, "from-sub", &parent),
        (&kid, "from-kid", &kid),
    ] {
        assert_eq!(
            nested(&repo, cwd, bookmark, &[]),
            nested_in(outer, &format!("main.{bookmark}"))
        );
    }
}

#[test]
fn the_parent_does_not_see_nested_files() {
    for colocated in [false, true] {
        let repo = if colocated {
            TestRepo::colocated()
        } else {
            TestRepo::new()
        };
        repo.commit_file("base.txt", "base\n", "base");
        repo.jj(&["new"]);
        let kid = nested(&repo, repo.root(), "kid", &[]);
        std::fs::write(kid.join("kid.txt"), "kid\n").unwrap();

        let changes = || {
            let mut seen = vec![repo.jj(&["diff", "--summary"])];
            if colocated {
                seen.push(git_status(&repo, repo.root()));
            }
            seen
        };
        for seen in changes() {
            assert_eq!(seen, "", "colocated: {colocated}");
        }
        std::fs::write(repo.root().join("mine.txt"), "mine\n").unwrap();
        for seen in changes() {
            let lines: Vec<_> = seen.lines().collect();
            assert!(
                matches!(lines[..], [line] if line.ends_with(" mine.txt")),
                "colocated: {colocated}: {seen}"
            );
        }
        // Control: the nested workspace does see its own file.
        assert_eq!(repo.jj_at(&kid, &["diff", "--summary"]), "A kid.txt");
    }
}

#[test]
fn sync_and_transfer_work_between_a_nested_workspace_and_its_parent() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let kid = nested(&repo, &parent, "kid", &[]);
    std::fs::write(kid.join("kid.txt"), "kid\n").unwrap();
    repo.jj_at(&kid, &["describe", "--message", "KID WORK"]);

    ok(ji(&repo, &kid, &["transfer", "parent"]));
    assert!(parent.join("kid.txt").is_file());

    std::fs::write(parent.join("more.txt"), "more\n").unwrap();
    repo.jj_at(&parent, &["describe", "--message", "MORE WORK"]);
    ok(ji(&repo, &parent, &["sync", "main.kid"]));
    assert!(kid.join("more.txt").is_file());
    assert!(is_registered(&repo, "main.kid"));
}

#[test]
fn nested_works_with_unsaved_edits_in_default_when_the_source_descends_from_it() {
    let repo = TestRepo::colocated();
    repo.commit_file("base.txt", "base\n", "base");
    let parent = common::add_ws(&repo, "parent", "@");
    std::fs::write(parent.join("saved.txt"), "saved\n").unwrap();
    repo.jj_at(&parent, &["describe", "--message", "PARENT WORK"]);
    std::fs::write(repo.root().join("base.txt"), "base\nunsaved in default\n").unwrap();
    std::fs::write(parent.join("unsaved.txt"), "unsaved in parent\n").unwrap();

    nested(&repo, &parent, "kid", &[]);

    assert_eq!(repo.descriptions("\"main.kid\"@-"), ["PARENT WORK"]);
    let show =
        |revision: &str, file: &str| repo.jj(&["file", "show", "--revision", revision, file]);
    assert_eq!(show("default@", "base.txt"), "base\nunsaved in default");
    assert_eq!(show("\"main.kid\"@-", "unsaved.txt"), "unsaved in parent");
    assert_eq!(
        std::fs::read_to_string(repo.root().join("base.txt")).unwrap(),
        "base\nunsaved in default\n"
    );
}

#[test]
fn nested_builds_on_the_current_workspaces_work() {
    for (revision, expected) in [(None, "PARENT WORK"), (Some("@-"), "base")] {
        let repo = TestRepo::new();
        let parent = with_parent(&repo);
        repo.commit_file("default.txt", "default\n", "DEFAULT WORK");
        let extra = revision.map_or(vec![], |r| vec!["--revision", r]);
        nested(&repo, &parent, "kid", &extra);
        assert_eq!(repo.descriptions("\"main.kid\"@-"), [expected]);
    }
}

#[test]
fn the_expanded_leaf_names_only_its_own_bookmark() {
    for (template, name) in [
        ("{{ default_workspace_path }}{{ bookmark }}", "mainfeat"),
        ("../prefix-{{ bookmark }}/", "prefix-feat"),
    ] {
        let repo = TestRepo::new();
        std::fs::create_dir_all(repo.root().join(".config")).unwrap();
        std::fs::write(
            repo.root().join(".config/ji.toml"),
            format!("workspace-path = '{template}'\n"),
        )
        .unwrap();
        repo.commit_file("base", "base", "base");
        let base = repo.change_id("@");
        repo.jj(&["bookmark", "create", name]);
        let kid = nested(&repo, repo.root(), "feat", &[]);
        assert_eq!(kid, nested_in(repo.root(), name));
        repo.jj_at(&kid, &["new", "--message", "latest work"]);
        std::fs::write(kid.join("work"), "work").unwrap();
        ok(close_from_default(&repo, name, "detach", &[]));
        assert_eq!(repo.change_ids(name), [base]);
        assert_eq!(repo.descriptions("feat"), ["latest work"]);
    }
}

#[test]
fn nested_prepares_both_ignores_before_any_snapshot() {
    let repo = TestRepo::new();
    repo.commit_file("base", "base", "base");
    std::fs::create_dir_all(repo.root().join(NESTED)).unwrap();
    for dir in [".ji", NESTED] {
        std::fs::write(repo.root().join(dir).join(".gitignore"), "").unwrap();
    }
    nested(&repo, repo.root(), "feat", &[]);
    assert_eq!(files(&repo, "@"), ["base"]);
}

#[test]
fn nested_refuses_a_foreign_ignore_before_any_snapshot() {
    let repo = TestRepo::new();
    repo.commit_file("base", "base", "base");
    let before = op_head(&repo);
    std::fs::create_dir_all(repo.root().join(NESTED)).unwrap();
    std::fs::write(repo.root().join(NESTED).join(".gitignore"), "mine").unwrap();
    std::fs::write(repo.root().join("pending"), "work").unwrap();
    assert_mentions(
        &nested_refused(&new_nested(&repo, repo.root(), "feat", &[])),
        &[".gitignore"],
    );
    assert_eq!(op_head(&repo), before);
}

#[test]
fn the_bookmark_follows_a_nested_workspace_through_close() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let kid = nested(&repo, &parent, "feat/x", &[]);
    assert_eq!(kid, nested_in(&parent, "main.feat-x"));
    std::fs::write(kid.join("k1.txt"), "k1\n").unwrap();
    repo.jj_at(&kid, &["describe", "--message", "K1"]);
    assert_eq!(repo.descriptions("feat/x"), ["K1"], "setup");
    repo.jj_at(&kid, &["new", "--message", "K2"]);
    std::fs::write(kid.join("k2.txt"), "k2\n").unwrap();

    ok(ji(
        &repo,
        &parent,
        &[
            "close",
            "parent",
            "--source",
            "main.feat-x",
            "--delete-files",
        ],
    ));

    assert_eq!(repo.descriptions("feat/x"), ["K2"]);
    assert!(!kid.exists() && !is_registered(&repo, "main.feat-x"));
    assert!(parent.join("k1.txt").is_file() && parent.join("k2.txt").is_file());
}

#[test]
fn nested_conflicts_with_path_and_create_if_necessary() {
    let repo = TestRepo::new();
    for other in [&["--path", "elsewhere"][..], &["--create-if-necessary"]] {
        let out = new_nested(&repo, repo.root(), "feat", other);
        let text = nested_refused(&out);
        assert_eq!(out.status.code(), Some(2), "{text}");
        assert_mentions(&text, &["cannot be used with", "--nested", other[0]]);
    }
    assert!(!exists(&repo.root().join(".ji")));
}

#[test]
fn nested_refuses_a_symlinked_or_non_directory_ji_dir() {
    for case in [".ji", NESTED, "inside", "file"] {
        let repo = TestRepo::new();
        repo.commit_file("base.txt", "base\n", "base");
        let outside = repo.tmp().join("outside");
        let ji_dir = repo.root().join(".ji");
        let entry = match case {
            NESTED | "inside" => ji_dir.join("workspaces"),
            _ => ji_dir.clone(),
        };
        let target = if case == "inside" {
            ji_dir.join("real")
        } else {
            outside
        };
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
        if case == "file" {
            std::fs::write(&entry, "mine\n").unwrap();
        } else {
            std::os::unix::fs::symlink(&target, &entry).unwrap();
        }
        let before = op_head(&repo);

        let text = nested_refused(&new_nested(&repo, repo.root(), "feat", &[]));

        let entry = std::fs::canonicalize(repo.root())
            .unwrap()
            .join(entry.strip_prefix(repo.root()).unwrap());
        let problem = if case == "file" {
            "not a directory"
        } else {
            "a symbolic link"
        };
        assert_mentions(&text, &[&format!("{} is {problem}", entry.display())]);
        assert_eq!(entries(&target), Vec::<String>::new(), "{case}");
        assert_eq!(op_head(&repo), before, "{case}");
        assert_no_workspace(&repo, "main.feat");
    }
}

#[test]
fn nested_stays_hidden_when_the_user_has_changed_the_ji_ignore_file() {
    let repo = TestRepo::colocated();
    let ignore = repo.root().join(".ji/.gitignore");
    std::fs::create_dir(repo.root().join(".ji")).unwrap();
    std::fs::write(&ignore, "/subprocess.log\n").unwrap();
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj(&["new"]);
    assert_eq!(files(&repo, "@-"), [".ji/.gitignore", "base.txt"], "setup");

    for bookmark in ["one", "two"] {
        let kid = nested(&repo, repo.root(), bookmark, &[]);
        std::fs::write(kid.join("kid.txt"), "kid\n").unwrap();
        assert_eq!(repo.jj(&["diff", "--summary"]), "", "{bookmark}");
        assert_eq!(git_status(&repo, repo.root()), "", "{bookmark}");
    }
    assert_eq!(
        std::fs::read_to_string(&ignore).unwrap(),
        "/subprocess.log\n"
    );
}

/// The nested directory's own ignore file may be ji's, unfinished or written
/// twice by two processes that both found it unfinished.
#[test]
fn nested_completes_an_unfinished_ignore_file_of_its_own() {
    for (found, left) in [("", "/*\n"), ("/*\n/*\n", "/*\n/*\n")] {
        let repo = TestRepo::new();
        repo.commit_file("base.txt", "base\n", "base");
        let dir = repo.root().join(NESTED);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".gitignore"), found).unwrap();

        nested(&repo, repo.root(), "feat", &[]);

        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            left
        );
    }
}

#[test]
fn nested_refuses_when_its_directory_is_already_a_workspace_or_has_another_ignore_file() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    ok(ji(&repo, repo.root(), &["new", "w", "--path", NESTED]));
    let w = repo.root().join(NESTED);
    std::fs::write(w.join("unsaved.txt"), "unsaved\n").unwrap();

    let text = nested_refused(&new_nested(&repo, repo.root(), "feat", &[]));

    assert_mentions(&text, &["is a separate checkout"]);
    assert!(!exists(&w.join(".gitignore")));
    assert!(!exists(&w.join("main.feat")));
    assert_eq!(
        std::fs::read_to_string(w.join("unsaved.txt")).unwrap(),
        "unsaved\n"
    );

    for linked in [false, true] {
        let repo = TestRepo::new();
        repo.commit_file("base.txt", "base\n", "base");
        let dir = repo.root().join(NESTED);
        let ignore = dir.join(".gitignore");
        std::fs::create_dir_all(&dir).unwrap();
        if linked {
            // Git does not follow this link, so the rule in it hides nothing.
            let target = repo.tmp().join("ignore-all");
            std::fs::write(&target, "/*\n").unwrap();
            std::os::unix::fs::symlink(&target, &ignore).unwrap();
        } else {
            std::fs::write(&ignore, "# mine\n").unwrap();
        }

        let text = nested_refused(&new_nested(&repo, repo.root(), "feat", &[]));

        assert_mentions(&text, &[&format!("{NESTED}/.gitignore")]);
        assert_eq!(entries(&dir), [".gitignore"], "linked: {linked}");
        assert_eq!(
            std::fs::read_to_string(&ignore).unwrap(),
            if linked { "/*\n" } else { "# mine\n" }
        );
        assert_no_workspace(&repo, "main.feat");
    }
}

/// Another process moves a directory out of the workspace and leaves a link to
/// it. ji checks again right before jj writes the files.
#[test]
fn nested_refuses_if_its_directory_is_moved_out_during_creation() {
    let revision = "exactly(@, 1)";
    let args = ["new", "feat", "--nested", "--revision", revision];
    for (moved, at) in [
        (NESTED, &["--revision", revision][..]),
        (".ji/workspaces/main.feat", &["--revision", revision]),
        // Before ji's first write below `.ji`.
        (NESTED, &["util", "snapshot"]),
    ] {
        let case = format!("{moved} at {at:?}");
        let repo = TestRepo::new();
        repo.commit_file("base.txt", "base\n", "base");
        std::fs::create_dir_all(repo.root().join(NESTED)).unwrap();
        let outside = repo.tmp().join("outside");
        let recorder = repo.env.jj_recorder();
        recorder.pause_before(at, 0);

        let out = run_while(&repo, &recorder, &args, || {
            let inside = repo.root().join(moved);
            std::fs::rename(&inside, &outside).expect("setup: the directory is there");
            std::os::unix::fs::symlink(&outside, &inside).unwrap();
        });

        let text = nested_refused(&out);
        assert_mentions(&text, &[&format!("{moved} is ")]);
        // An empty leaf ji made may be left, but nothing in it.
        for dir in [outside.clone(), outside.join("main.feat")] {
            for file in [".jj", "base.txt"] {
                assert!(!exists(&dir.join(file)), "{case}: {file}: {text}");
            }
        }
        assert!(!is_registered(&repo, "main.feat"), "{case}");
        assert_eq!(repo.descriptions("default@"), ["base"], "{case}");
    }
}

#[test]
fn nested_refuses_a_name_used_elsewhere() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    let elsewhere = common::add_ws(&repo, "main.feat", "@");

    let text = nested_refused(&new_nested(&repo, repo.root(), "feat", &[]));

    assert_mentions(&text, &["workspace 'main.feat' already exists"]);
    assert!(!exists(&repo.root().join(".ji")));
    assert!(elsewhere.is_dir());
}

#[test]
fn nested_refuses_ambiguous_and_id_shaped_bookmarks_before_writing() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    repo.jj(&["bookmark", "create", "feat-x", "--revision", "@"]);
    let before = op_head(&repo);
    let id = "k".repeat(32);
    for (bookmark, expected) in [
        ("feat/x", "would share the workspace name"),
        (&id, "change or commit id"),
    ] {
        let text = nested_refused(&new_nested(&repo, repo.root(), bookmark, &[]));
        assert_mentions(&text, &[expected]);
    }
    assert!(!exists(&repo.root().join(".ji")));
    assert_eq!(op_head(&repo), before);
}

#[test]
fn nested_prints_a_path_with_spaces_and_accents_raw() {
    let repo = TestRepo::with_layout("my répo");
    repo.commit_file("base.txt", "base\n", "base");
    let out = ok(new_nested(&repo, repo.root(), "feat", &[]));
    let expected = nested_in(repo.root(), "my répo.feat");
    assert_eq!(
        out.stdout,
        [expected.as_os_str().as_bytes(), b"\n"].concat()
    );
    assert!(expected.is_dir());
}

#[test]
fn a_failing_pre_start_hook_leaves_stdout_empty() {
    for (hook, kept) in [("false", false), ("touch x; false", true)] {
        let repo = HookRepo::new();
        repo.with_hook(hook);
        ok(repo.ji(&["config", "approvals", "add", "--configured", "--yes"]));

        let text = nested_refused(&repo.ji(&["new", "feat", "--nested"]));

        assert_mentions(&text, &["pre-start/mark failed"]);
        let leaf = nested_in(repo.root(), "repo.feat");
        assert_eq!(leaf.join("x").is_file(), kept, "{hook}: {text}");
        assert_eq!(leaf.exists(), kept, "{hook}: {text}");
        assert_eq!(
            text.contains(&format!("{} remains", leaf.display())),
            kept,
            "{hook}: {text}"
        );
        for dir in [".ji", NESTED] {
            assert_eq!(
                std::fs::read_to_string(repo.root().join(dir).join(".gitignore")).unwrap(),
                "/*\n"
            );
        }
        assert_eq!(repo.workspace_names(), ["default"], "{hook}");
    }
}

#[test]
fn an_unapproved_hook_refuses_nested_creation_and_writes_nothing() {
    let repo = HookRepo::new();
    repo.with_hook(&format!("touch {}", repo.marker().display()));
    let before = repo.op_head();

    let text = nested_refused(&repo.ji(&["new", "feat", "--nested"]));

    assert_mentions(&text, &["not been approved"]);
    assert!(!exists(&repo.root().join(".ji")) && !repo.marker().exists());
    assert_eq!(repo.op_head(), before);
}

/// The source stops being this repository's workspace after the new one exists.
/// Its Finder metadata then cannot be restored, which fails the command, but
/// the new workspace is there to use.
#[test]
fn nested_reports_a_side_error_but_still_prints_the_path() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let list = ["workspace", "list"];
    let repair = ["workspace", "update-stale"];
    let position = |calls: &[Vec<String>], needle: &[&str]| {
        calls
            .iter()
            .position(|args| args.windows(needle.len()).any(|w| w == needle))
    };
    let run = |recorder: &JjRecorder, bookmark: &str| {
        common::ji_in(&repo.env, &parent)
            .envs(recorder.env_map())
            .args(["new", bookmark, "--nested"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ji")
    };

    // An undisturbed run counts the listings before the source's stale repair.
    let control = repo.env.jj_recorder();
    ok(run(&control, "control").wait_with_output().unwrap());
    let calls = control.calls();
    let repaired = position(&calls, &repair).expect("the source is repaired");
    let listings = calls[..repaired]
        .iter()
        .filter(|args| args.windows(2).any(|w| w == list))
        .count();

    let recorder = repo.env.jj_recorder();
    recorder.pause_before(&list, listings);
    let child = run(&recorder, "kid");
    recorder.wait_paused();
    let calls = recorder.calls();
    assert_eq!(
        position(&calls, &repair),
        Some(calls.len() - 2),
        "setup: held right after the repair: {calls:?}"
    );
    common::break_ws_link(&repo, &parent, common::BreakMode::NoRepoEntry);
    recorder.release();
    let out = child.wait_with_output().unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("no longer usable"), "{stderr}");
    let kid = printed_path(&out);
    assert_eq!(kid, nested_in(&parent, "main.kid"));
    assert!(kid.join("parent.txt").is_file());
    assert!(is_registered(&repo, "main.kid"));
}

// ---------------------------------------------------------------------------
// Several `ji new` at once
// ---------------------------------------------------------------------------

/// Start one `ji new` per bookmark in `cwd`, all at once, and wait for them.
/// Without `nested`, each goes to `<env>/main.<bookmark>`.
fn new_at_once(repo: &TestRepo, cwd: &Path, bookmarks: &[String], nested: bool) -> Vec<Output> {
    let children: Vec<_> = bookmarks
        .iter()
        .map(|bookmark| {
            let mut cmd = common::ji_in(&repo.env, cwd);
            cmd.args(["new", bookmark]);
            if nested {
                cmd.arg("--nested");
            } else {
                cmd.arg("--path")
                    .arg(repo.tmp().join(format!("main.{bookmark}")));
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn ji")
        })
        .collect();
    children
        .into_iter()
        .map(|child| child.wait_with_output().expect("wait for ji"))
        .collect()
}

fn eight_bookmarks(prefix: &str) -> Vec<String> {
    (0..8).map(|n| format!("{prefix}{n}")).collect()
}

/// `parent`, on "PARENT WORK", after creations from it: one empty step on top,
/// under no workspace but its own, and every new workspace beside it.
#[track_caller]
fn assert_one_step(repo: &TestRepo, parent: &Path, created: usize) {
    assert_eq!(repo.descriptions("parent@"), ["(ji::step-forward)"]);
    assert_eq!(repo.descriptions("parent@-"), ["PARENT WORK"]);
    assert_eq!(repo.rev_count("parent@-+"), created + 1, "strays");
    assert_eq!(repo.rev_count("visible_heads()"), created + 2, "strays");
    assert_eq!(repo.jj_at(parent, &["diff", "--summary"]), "");
}

const SIBLING: &str = "Internal error: The repo was loaded at operation 1bb997d1d28b, \
    which seems to be a sibling of the working copy's operation c4caccabcbd9";
const ADD: &[&str] = &["workspace", "add"];
const NEW_NESTED: &[&str] = &["new", "feat", "--nested"];

#[test]
fn retry_unwind_leaves_a_source_moved_during_edit_alone() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base\n", "base");
    let recorder = repo.env.jj_recorder();
    recorder.respond_once(ADD, 0, 1, "", "Error: add failed");
    recorder.pause_before(&["edit"], 0);
    let out = run_while(&repo, &recorder, NEW_NESTED, || {
        recorder.respond_once(&["edit"], 0, 255, "", SIBLING);
        repo.jj(&["new", "--message", "other work"]);
    });
    let error = nested_refused(&out);
    assert_eq!(repo.descriptions("default@"), ["other work"], "{error}");
    assert_eq!(recorder.calls_with(&["edit"]).len(), 1);
    assert_mentions(
        &error,
        &[
            "could not restore",
            "it has moved on to",
            &repo.change_id("@"),
            "ji left it alone",
        ],
    );
    assert!(!error.contains("still on the new revision"), "{error}");
}

#[test]
fn retry_refused_add_keeps_another_registration_at_the_same_path() {
    for refusal in [
        None,
        Some(SIBLING),
        Some(
            "Warning: large file\nHint: check it\nError: Workspace named 'main.feat' already exists",
        ),
    ] {
        let repo = TestRepo::new();
        repo.commit_file("base.txt", "base\n", "base");
        let leaf = nested_in(repo.root(), "main.feat");
        let recorder = repo.env.jj_recorder();
        recorder.pause_before(ADD, 0);
        if let Some(message) = refusal {
            recorder.respond_once(ADD, 0, 255, "", message);
        }
        let out = run_while(&repo, &recorder, NEW_NESTED, || {
            repo.jj(&[
                "workspace",
                "add",
                "--revision",
                "@-",
                leaf.to_str().unwrap(),
            ]);
        });
        let error = nested_refused(&out);
        if refusal == Some(SIBLING) {
            assert_mentions(&error, &[SIBLING]);
        } else {
            assert_mentions(&error, &["already exists"]);
        }
        assert!(is_registered(&repo, "main.feat"), "{error}");
        assert!(leaf.join(".jj").is_dir());
        assert_eq!(recorder.calls_with(ADD).len(), 1);
        assert_eq!(
            recorder.calls_with(&["workspace", "forget"]),
            Vec::<Vec<String>>::new()
        );
    }
}

#[test]
fn retry_sync_does_not_replace_a_moved_target() {
    let repo = TestRepo::new();
    with_kid(&repo);
    repo.commit_file("default.txt", "default\n", "default work");
    let recorder = repo.env.jj_recorder();
    recorder.pause_before(&["new"], 0);
    recorder.respond_once(&["new"], 0, 255, "", SIBLING);
    let out = run_while(
        &repo,
        &recorder,
        &["sync", "default", "--source", "kid"],
        || {
            repo.jj(&["new", "--message", "other work"]);
        },
    );
    assert_eq!(repo.descriptions("default@"), ["other work"]);
    assert!(refused(&out).contains("workspace 'default' changed"));
    let attempts = recorder.calls_with(&["new"]);
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0], attempts[1]);
}

#[test]
fn a_single_revision_squash_has_only_the_forget_to_revert() {
    let repo = TestRepo::new();
    let (kid, _, _) = with_kid(&repo);
    repo.jj_at(&kid, &["squash", "--message", "one revision"]);
    let recorder = repo.env.jj_recorder();
    let out = close_kid_while(
        &repo,
        &recorder,
        &["default", "--method", "squash"],
        &["new"],
        || {
            std::fs::write(repo.root().join("saved"), "target work").unwrap();
        },
    );
    let text = refused(&out);
    assert!(!text.contains("squash operation"), "{text}");
    revert_the_forget(&repo, &text);
    assert!(is_registered(&repo, "kid"));
    assert_eq!(
        std::fs::read_to_string(repo.root().join("saved")).unwrap(),
        "target work"
    );
}

#[test]
fn a_changed_target_after_forget_gives_revert_advice_and_keeps_the_save() {
    for method in ["merge", "squash"] {
        let repo = TestRepo::new();
        with_kid(&repo);
        repo.commit_file("existing", "work", "target work");
        let recorder = repo.env.jj_recorder();
        let out = close_kid_while(
            &repo,
            &recorder,
            &["default", "--method", method],
            &["workspace", "forget"],
            || {
                std::fs::write(repo.root().join("saved"), "target work").unwrap();
            },
        );
        let text = refused(&out);
        assert_mentions(&text, &["workspace 'default' changed"]);
        if method == "squash" {
            assert_mentions(
                &text,
                &["jj op revert", "squash", "forget workspace", "newest first"],
            );
            assert!(!text.contains("jj op restore"), "{text}");
            revert_operation(&repo, "squash commits into");
            revert_operation(&repo, "forget workspace");
            assert!(is_registered(&repo, "kid"));
            assert_eq!(
                std::fs::read_to_string(repo.root().join("saved")).unwrap(),
                "target work"
            );
        } else {
            assert_mentions(&text, &["jj op revert"]);
        }
        assert_eq!(repo.descriptions("default@"), ["target work"]);
        assert_eq!(
            repo.jj(&["file", "show", "--revision", "default@", "saved"]),
            "target work"
        );
        if method == "squash" {
            assert!(!text.contains("before changing anything else"), "{text}");
        }
    }
}

#[test]
fn close_rechecks_the_target_before_the_first_merge_or_edit() {
    for method in ["merge", "fast-forward"] {
        let repo = TestRepo::new();
        with_kid(&repo);
        let recorder = repo.env.jj_recorder();
        let out = close_kid_while(
            &repo,
            &recorder,
            &["default", "--method", method],
            &["workspace", "forget"],
            || {
                std::fs::write(repo.root().join("saved"), "target work").unwrap();
            },
        );
        assert_mentions(
            &refused(&out),
            &["workspace 'default' changed", "please retry"],
        );
        assert_eq!(
            std::fs::read_to_string(repo.root().join("saved")).unwrap(),
            "target work"
        );
    }
}

#[test]
fn detach_checks_the_planned_source_even_without_a_bookmark() {
    let repo = TestRepo::new();
    let (kid, _, _) = with_kid(&repo);
    let recorder = repo.env.jj_recorder();
    // The initial sync state and bookmark plan each resolved this head.
    recorder.pause_before(
        &["--revision", r#"("kid"@) ~ parents(children("kid"@))"#],
        2,
    );
    let out = run_while(
        &repo,
        &recorder,
        &["close", "--source", "kid", "--method", "detach"],
        || {
            repo.jj_at(&kid, &["new", "--message", "later work"]);
        },
    );
    assert_mentions(&refused(&out), &["please retry"]);
    assert!(is_registered(&repo, "kid"));
}

#[test]
fn retry_close_does_not_replace_a_moved_target() {
    for (method, command, movement) in [
        ("merge", "new", "describe"),
        ("merge", "new", "new"),
        ("fast-forward", "edit", "new"),
    ] {
        let repo = TestRepo::new();
        with_kid(&repo);
        let recorder = repo.env.jj_recorder();
        recorder.respond_once(&[command], 0, 255, "", SIBLING);
        let out = close_kid_while(
            &repo,
            &recorder,
            &["default", "--method", method],
            &[command],
            || {
                repo.jj(&[movement, "--message", "other work"]);
            },
        );
        assert_eq!(repo.descriptions("default@"), ["other work"], "{method}");
        assert!(!out.status.success());
        let attempts = recorder.calls_with(&[command]);
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0], attempts[1]);
    }
}

#[test]
fn deleting_a_wildcard_bookmark_preserves_its_neighbors() {
    let repo = TestRepo::new();
    repo.jj(&[
        "bookmark", "create", "--", r#""qa*""#, "qa", "qa-one", "qa-two",
    ]);
    ji::jujutsu::bookmark_delete(&repo.ctx(), "qa*").unwrap();
    assert_eq!(
        repo.jj(&["bookmark", "list", "--template", r#"name ++ "\n""#]),
        "qa\nqa-one\nqa-two"
    );
}

fn recorded_creation(repo: &TestRepo, parent: &Path, recorder: &JjRecorder) -> Output {
    common::ji_in(&repo.env, parent)
        .envs(recorder.env_map())
        .args(NEW_NESTED)
        .stdin(Stdio::null())
        .output()
        .expect("run ji")
}

#[test]
fn retry_add_creates_one_workspace_and_bookmark() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let recorder = repo.env.jj_recorder();
    recorder.respond_once(ADD, 0, 255, "", SIBLING);
    let out = ok(recorded_creation(&repo, &parent, &recorder));

    assert_eq!(recorder.calls_with(ADD).len(), 2);
    assert_eq!(printed_path(&out), nested_in(&parent, "main.feat"));
    assert_eq!(
        repo.registered_workspaces(repo.root()),
        ["default", "main.feat", "parent"]
    );
    assert_eq!(repo.jj(&["bookmark", "list", "--template", "name"]), "feat");
    assert_eq!(repo.change_id("feat"), repo.change_id("\"main.feat\"@"));
    assert_one_step(&repo, &parent, 1);
}

#[test]
fn retry_add_exhaustion_unwinds_the_whole_creation() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let before = repo.change_id("parent@");
    let recorder = repo.env.jj_recorder();
    recorder.respond_times(ADD, 0, 5, 255, "", SIBLING);
    let error = nested_refused(&recorded_creation(&repo, &parent, &recorder));

    assert_mentions(&error, &[SIBLING]);
    assert_eq!(recorder.calls_with(ADD).len(), 5);
    assert!(!exists(&nested_in(&parent, "main.feat")));
    assert_eq!(
        repo.registered_workspaces(repo.root()),
        ["default", "parent"]
    );
    assert_gone(&repo, "feat");
    assert_eq!(repo.change_id("parent@"), before);
    assert_eq!(repo.rev_count("visible_heads()"), 2);
}

#[test]
fn retry_add_requires_the_same_empty_directory_and_an_available_name() {
    for change in ["file", "replacement", "registration"] {
        let repo = TestRepo::new();
        repo.commit_file("base.txt", "base\n", "base");
        let leaf = nested_in(repo.root(), "main.feat");
        let recorder = repo.env.jj_recorder();
        recorder.pause_before(ADD, 0);
        recorder.respond_once(ADD, 0, 255, "", SIBLING);
        let out = run_while(&repo, &recorder, NEW_NESTED, || match change {
            "file" => std::fs::write(leaf.join("mine"), "keep").unwrap(),
            "replacement" => {
                std::fs::rename(&leaf, repo.tmp().join("moved")).unwrap();
                std::fs::create_dir(&leaf).unwrap();
            }
            "registration" => {
                common::add_ws(&repo, "main.feat", "@");
            }
            _ => unreachable!(),
        });
        assert_mentions(&nested_refused(&out), &[SIBLING]);
        assert_eq!(recorder.calls_with(ADD).len(), 1, "{change}");
        assert_eq!(is_registered(&repo, "main.feat"), change == "registration");
        if change == "file" {
            assert_eq!(std::fs::read_to_string(leaf.join("mine")).unwrap(), "keep");
        }
        if change == "replacement" {
            assert!(leaf.is_dir());
        }
    }
}

#[test]
fn retry_add_ignores_a_sibling_message_under_another_error() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let recorder = repo.env.jj_recorder();
    let diagnostic = "Error: fixture add failed";
    recorder.respond_once(
        ADD,
        0,
        255,
        "",
        &format!("{diagnostic}\nCaused by:\n{SIBLING}"),
    );
    let error = nested_refused(&recorded_creation(&repo, &parent, &recorder));
    assert_mentions(&error, &[diagnostic]);
    assert_eq!(recorder.calls_with(ADD).len(), 1);
}

#[test]
fn retry_step_read_merges_heads_before_each_read_without_repeating_new() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let recorder = repo.env.jj_recorder();
    let step = ["new", "--message"];
    let read = ["log", "--no-graph", "--revision", "@", "--template"];
    recorder.pause_before(&step, 0);
    let child = start(
        common::ji_in(&repo.env, &parent)
            .envs(recorder.env_map())
            .args(NEW_NESTED),
    );
    recorder.wait_paused();
    recorder.respond_times(
        &read,
        0,
        4,
        1,
        "",
        r#"Error: The "@" expression resolved to more than one operation"#,
    );
    recorder.release();
    ok(child.wait_with_output().unwrap());

    let calls = recorder.calls();
    let new = calls
        .iter()
        .position(|args| args.windows(step.len()).any(|w| w == step))
        .unwrap();
    let merge = ["workspace", "list", "--template", ""];
    for (index, args) in calls[new + 1..=new + 9].iter().enumerate() {
        let expected = if index % 2 == 0 {
            &read[..]
        } else {
            &merge[..]
        };
        assert!(
            args.windows(expected.len()).any(|w| w == expected),
            "{args:?}"
        );
    }
    assert_eq!(recorder.calls_with(&step).len(), 1);
    assert_one_step(&repo, &parent, 1);
}

#[test]
fn retry_close_integrates_after_forgetting_the_source_once() {
    let repo = TestRepo::new();
    let (_, _, k2) = with_kid(&repo);
    let recorder = repo.env.jj_recorder();
    let merge = ["new", "--message"];
    recorder.respond_once(&merge, 0, 255, "", SIBLING);
    ok(repo
        .ji()
        .envs(recorder.env_map())
        .args(["close", "default", "--source", "kid", "--method", "merge"])
        .stdin(Stdio::null())
        .output()
        .unwrap());

    let forget = ["workspace", "forget"];
    let calls = recorder.calls();
    assert_eq!(recorder.calls_with(&forget).len(), 1);
    let forgotten = calls
        .iter()
        .position(|args| args.windows(2).any(|w| w == forget))
        .unwrap();
    assert_eq!(
        calls[forgotten + 1..]
            .iter()
            .filter(|args| args.windows(2).any(|w| w == merge))
            .count(),
        2
    );
    assert!(!is_registered(&repo, "kid"));
    assert!(repo.change_ids("default@-").contains(&k2));
}

/// Edit default's independent child of "base" while the creations run from
/// parent. Dropping the sender stops the loop even on a panic in the caller.
fn new_beside_snapshots(
    repo: &TestRepo,
    parent: &Path,
    bookmarks: &[String],
    nested: bool,
) -> (Vec<Output>, usize) {
    let env = &repo.env;
    let root = repo.root();
    std::thread::scope(|scope| {
        let (stop, running) = std::sync::mpsc::channel::<()>();
        let writer = scope.spawn(move || {
            let mut count = 0;
            while matches!(
                running.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ) {
                std::fs::write(root.join("activity.txt"), format!("edit {count}\n")).unwrap();
                env.jj(root, &["util", "snapshot"]);
                count += 1;
            }
            count
        });
        let outputs = new_at_once(repo, parent, bookmarks, nested);
        drop(stop);
        let count = writer.join().unwrap();
        assert!(count > 0, "the writer did not run");
        (outputs, count)
    })
}

/// Eight processes at a time, 224 creations. Run each stress test alone:
///
/// ```console
/// ./tests/run-jailed.sh --test nested_workspaces -- --ignored --nocapture stress_creating_many_workspaces_at_once
/// ```
#[test]
#[ignore = "slow; see the comment"]
fn stress_creating_many_workspaces_at_once() {
    assert_eq!(stress_creations(false), 0, "failed creations");
}

#[test]
fn simultaneous_closes_keep_every_result_in_the_parent() {
    parallel_closes(3);
}

#[test]
#[ignore = "stress test: repeated parallel creation and close"]
fn stress_closing_many_workspaces_at_once() {
    for _ in 0..8 {
        parallel_closes(8);
    }
}

fn parallel_closes(count: usize) {
    let repo = TestRepo::colocated();
    repo.commit_file("base", "base", "base");
    repo.jj(&["new"]);
    let names: Vec<_> = (0..count).map(|i| format!("f{i}")).collect();
    for (name, out) in names
        .iter()
        .zip(new_at_once(&repo, repo.root(), &names, true))
    {
        let path = printed_path(&ok(out));
        std::fs::write(path.join(name), name).unwrap();
    }
    let children: Vec<_> = names
        .iter()
        .map(|name| {
            start(repo.ji().args([
                "close",
                "default",
                "--source",
                &format!("main.{name}"),
                "--delete-files",
            ]))
        })
        .collect();
    let outputs: Vec<_> = children
        .into_iter()
        .map(|child| child.wait_with_output().unwrap())
        .collect();
    for output in outputs {
        ok(output);
    }
    for name in names {
        assert_eq!(
            std::fs::read_to_string(repo.root().join(&name)).unwrap(),
            name
        );
    }
    assert_eq!(repo.registered_workspaces(repo.root()), ["default"]);
}

/// Seven creations and one writer at a time, 112 creations. Run alone:
///
/// ```console
/// ./tests/run-jailed.sh --test nested_workspaces -- --ignored --nocapture stress_creating_beside_snapshots
/// ```
#[test]
#[ignore = "slow; see the comment"]
fn stress_creating_beside_snapshots() {
    assert_eq!(stress_creations(true), 0, "failed creations");
}

fn stress_creations(with_snapshots: bool) -> usize {
    let mut failures = std::collections::BTreeMap::<String, usize>::new();
    let (rounds, width) = if with_snapshots { (4, 7) } else { (7, 8) };
    eprintln!("Concurrent snapshots: {with_snapshots}");
    for colocated in [false, true] {
        for nested in [true, false] {
            let mut failed = 0;
            let mut snapshots = 0;
            for _ in 0..rounds {
                let repo = if colocated {
                    TestRepo::colocated()
                } else {
                    TestRepo::new()
                };
                let parent = with_parent(&repo);
                let bookmarks = &eight_bookmarks("w")[..width];
                let outputs = if with_snapshots {
                    let (outputs, count) = new_beside_snapshots(&repo, &parent, bookmarks, nested);
                    snapshots += count;
                    outputs
                } else {
                    new_at_once(&repo, &parent, bookmarks, nested)
                };
                let previous = failed;
                for (bookmark, out) in bookmarks.iter().zip(outputs) {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let message = without_backtrace(&stderr);
                    let name = format!("main.{bookmark}");
                    let there = is_registered(&repo, &name) && repo.rev_exists(bookmark);
                    if out.status.success()
                        && there
                        && !message.to_ascii_lowercase().contains("warning")
                    {
                        continue;
                    }
                    failed += 1;
                    let leftover = [nested_in(&parent, &name), repo.tmp().join(&name)]
                        .iter()
                        .any(|dir| exists(dir));
                    // Paths and operation ids differ between runs.
                    let key = message
                        .replace(repo.tmp().to_str().unwrap(), "<env>")
                        .lines()
                        .map(|line| {
                            line.split_once("by ID: ")
                                .map_or(line, |(before, _)| before)
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                        .replace(&name, "<name>");
                    *failures
                        .entry(format!(
                            "{}, registered with its bookmark: {there}, directory: {leftover}\n{key}",
                            out.status
                        ))
                        .or_default() += 1;
                }
                if failed == previous {
                    assert_one_step(&repo, &parent, bookmarks.len());
                }
            }
            eprintln!(
                "colocated: {colocated}, nested: {nested}: {failed} of {} failed, {snapshots} snapshots",
                rounds * width
            );
        }
    }
    for (message, count) in &failures {
        eprintln!("=== {count} times: {message}");
    }
    failures.values().sum()
}

#[test]
fn workspaces_created_at_the_same_time_all_succeed() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let bookmarks = eight_bookmarks("w");

    let outputs = new_at_once(&repo, &parent, &bookmarks, true);

    for (bookmark, out) in bookmarks.iter().zip(outputs) {
        let name = format!("main.{bookmark}");
        let leaf = printed_path(&ok(out));
        assert_eq!(leaf, nested_in(&parent, &name));
        assert!(leaf.join("parent.txt").is_file(), "{bookmark}");
        assert!(is_registered(&repo, &name), "{bookmark}");
        assert_eq!(
            repo.change_id(bookmark),
            repo.change_id(&format!("\"{name}\"@"))
        );
    }
    assert_one_step(&repo, &parent, bookmarks.len());
    for dir in [".ji", NESTED] {
        let ignore = parent.join(dir).join(".gitignore");
        assert_eq!(std::fs::read_to_string(ignore).unwrap(), "/*\n", "{dir}");
    }
}

/// `cmd`, started with its output captured.
fn start(cmd: &mut std::process::Command) -> std::process::Child {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ji")
}

/// Read the stderr of `child` up to the line that says it waits for another
/// creation. A missing signal must not leave the caller holding the lock
/// while the child waits for it.
#[track_caller]
fn read_until_waiting(
    child: &mut std::process::Child,
) -> std::io::BufReader<std::process::ChildStderr> {
    waiting_message(
        child.stderr.take().unwrap(),
        std::time::Duration::from_secs(30),
    )
    .unwrap_or_else(|error| {
        let _ = child.kill();
        let _ = child.wait();
        panic!("{error}");
    })
}

fn waiting_message<R: std::io::Read + Send + 'static>(
    stderr: R,
    timeout: std::time::Duration,
) -> Result<std::io::BufReader<R>, String> {
    use std::io::BufRead as _;
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut stderr = std::io::BufReader::new(stderr);
        let mut seen = String::new();
        while stderr.read_line(&mut seen).unwrap() > 0 {
            if seen.contains("(ji)::waiting for another ji process to finish in this repository") {
                let _ = send.send(Ok(stderr));
                return;
            }
        }
        let _ = send.send(Err(format!("it did not wait:\n{seen}")));
    });
    receive
        .recv_timeout(timeout)
        .map_err(|e| format!("waiting for the repository lock message: {e}"))?
}

#[test]
fn waiting_message_times_out_on_an_open_silent_pipe() {
    use std::time::Duration;
    let (reader, writer) = std::io::pipe().unwrap();
    let (done, release) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _ = release.recv_timeout(Duration::from_secs(2));
        drop(writer);
    });
    let result = waiting_message(reader, Duration::from_millis(20));
    drop(done);
    holder.join().unwrap();
    let error = result.unwrap_err();
    assert!(error.contains("timed out"), "{error}");
}

/// The CLI entered in a secondary workspace waits on the lock taken in
/// default. A different repository can create while both are there.
#[test]
fn the_repo_lock_is_shared_only_within_one_repository() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let other = TestRepo::new();
    let lock = ji::commands::repo_lock::RepoLock::acquire(&repo.ctx(), true).unwrap();
    let mut child = start(common::ji_in(&repo.env, &parent).args(["new", "kid", "--nested"]));
    let stderr = read_until_waiting(&mut child);

    let independent = ok(ji(&other, other.root(), &["new", "kid", "--nested"]));
    assert_eq!(
        printed_path(&independent),
        nested_in(other.root(), "main.kid")
    );
    assert!(!is_registered(&repo, "main.kid"));
    drop(lock);
    let out = ok(child.wait_with_output().unwrap());
    assert_eq!(printed_path(&out), nested_in(&parent, "main.kid"));
    assert_eq!(std::io::read_to_string(stderr).unwrap(), "");
}

#[test]
fn an_approval_withdrawn_during_the_repo_lock_wait_stops_the_cli() {
    let repo = HookRepo::new();
    repo.with_hook(&format!("touch '{}'", repo.marker().display()));
    ok(repo.ji(&["config", "approvals", "add", "--configured", "--yes"]));
    let before = repo.op_head();
    let lock = ji::commands::repo_lock::RepoLock::acquire(&repo.base.ctx(), true).unwrap();
    let mut child = start(&mut repo.command(&["new", "feat", "--nested"]));
    let stderr = read_until_waiting(&mut child);
    std::fs::remove_file(&repo.store).unwrap();
    drop(lock);

    let out = child.wait_with_output().unwrap();
    let stderr = std::io::read_to_string(stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("withdrawn"), "{stderr}");
    assert_eq!(out.stdout, b"");
    assert!(!repo.marker().exists());
    assert!(!nested_in(repo.root(), "repo.feat").exists());
    assert_eq!(repo.op_head(), before, "not even a snapshot");
}

#[test]
fn create_if_necessary_switches_to_a_workspace_added_during_the_repo_lock_wait() {
    let repo = TestRepo::new();
    let recorder = repo.env.jj_recorder();
    recorder.pause_before(&["workspace", "add"], 0);
    let args = ["new", "feat", "--create-if-necessary"];
    let first = start(repo.ji().envs(recorder.env_map()).args(args));
    recorder.wait_paused();

    let directive = repo.tmp().join("directive");
    let mut second = start(repo.ji().args(args).env("JI_DIRECTIVE_FILE", &directive));
    let stderr = read_until_waiting(&mut second);
    recorder.release();
    ok(first.wait_with_output().unwrap());
    let mut out = second.wait_with_output().unwrap();
    out.stderr = std::io::read_to_string(stderr).unwrap().into_bytes();
    ok(out);
    let written = std::fs::read_to_string(directive).unwrap();
    let target = repo.root().parent().unwrap().join("main.feat");
    assert!(written.contains(target.to_str().unwrap()), "{written}");
    assert_eq!(repo.change_id("feat"), repo.change_id("\"main.feat\"@"));
}

#[test]
fn a_creation_waits_for_the_close_that_deletes_its_workspace() {
    let repo = TestRepo::new();
    let (kid, _, _) = with_kid(&repo);
    let recorder = repo.env.jj_recorder();
    recorder.pause_before(&["workspace", "forget"], 0);
    let close = start(repo.ji().envs(recorder.env_map()).args([
        "close",
        "--source",
        "kid",
        "--method",
        "detach",
        "--delete-files",
    ]));
    recorder.wait_paused();
    let mut create = start(common::ji_in(&repo.env, &kid).args(["new", "later", "--nested"]));
    let waiting = waiting_message(
        create.stderr.take().unwrap(),
        std::time::Duration::from_secs(30),
    );
    recorder.release();
    let closed = close.wait_with_output().unwrap();
    let created = create.wait_with_output().unwrap();
    let text = std::io::read_to_string(waiting.unwrap()).unwrap();
    ok(closed);
    assert!(
        !created.status.success() && created.stdout.is_empty(),
        "{text}"
    );
    assert!(
        text.contains("current directory") || text.contains("workspace"),
        "{text}"
    );
    assert!(!kid.exists());
    assert_eq!(repo.registered_workspaces(repo.root()), ["default"]);
    assert_eq!(repo.rev_count("bookmarks(later)"), 0);
}

#[test]
fn a_failed_hook_keeps_a_bookmark_that_has_moved() {
    let (repo, go) = with_slow_hook("false");
    let slow = start_slow(&repo);
    let target = repo.base.change_id("@");
    repo.base.jj(&[
        "bookmark",
        "set",
        "slow",
        "--revision",
        "@",
        "--allow-backwards",
    ]);
    std::fs::write(go, "").unwrap();
    let error = nested_refused(&slow.wait_with_output().unwrap());
    assert_eq!(repo.base.change_ids("bookmarks(slow)"), [target], "{error}");
    assert_mentions(&error, &["kept", "slow"]);
}

#[test]
fn a_failed_hook_leaves_the_source_on_a_rebased_step() {
    let (repo, go) = with_slow_hook("false");
    let slow = start_slow(&repo);
    repo.base
        .jj(&["rebase", "--revision", "@", "--onto", "root()"]);
    let before = snapshot_of(&repo.base, "default@");
    std::fs::write(go, "").unwrap();
    let error = nested_refused(&slow.wait_with_output().unwrap());
    assert_eq!(snapshot_of(&repo.base, "default@"), before, "{error}");
    assert_mentions(&error, &["left it alone"]);
}

#[test]
fn a_creation_waits_for_one_in_progress() {
    let repo = TestRepo::new();
    let parent = with_parent(&repo);
    let recorder = repo.env.jj_recorder();
    // The source is stepped by now, and the workspace is there.
    recorder.pause_before(&["workspace", "update-stale"], 0);
    let mut cmd = common::ji_in(&repo.env, &parent);
    let first = start(
        cmd.envs(recorder.env_map())
            .args(["new", "first", "--nested"]),
    );
    recorder.wait_paused();

    let mut cmd = common::ji_in(&repo.env, &parent);
    let mut second = start(cmd.args(["new", "second", "--nested"]));
    let stderr = read_until_waiting(&mut second);
    assert!(!is_registered(&repo, "main.second"));
    recorder.release();

    for (child, name) in [(first, "main.first"), (second, "main.second")] {
        let out = ok(child.wait_with_output().unwrap());
        assert_eq!(printed_path(&out), nested_in(&parent, name));
    }
    let rest = std::io::read_to_string(stderr).unwrap();
    assert_eq!(rest, "", "nothing after the one line");
    assert_one_step(&repo, &parent, 2);
}

/// A repository whose approved `pre-start` hook, for the bookmark `slow` only,
/// touches [`HookRepo::marker`], waits for the file `go`, and runs `then`.
fn with_slow_hook(then: &str) -> (HookRepo, PathBuf) {
    let repo = HookRepo::new();
    let go = repo.base.tmp().join("go");
    repo.with_hook(&format!(
        "[ \"$JI_BOOKMARK\" = slow ] || exit 0; touch '{}'; n=0; \
         while [ ! -e '{}' ]; do n=$((n + 1)); [ $n -lt 9000 ] || exit 124; sleep 0.02; done; {then}",
        repo.marker().display(),
        go.display(),
    ));
    ok(repo.ji(&["config", "approvals", "add", "--configured", "--yes"]));
    (repo, go)
}

/// Start `ji new slow --nested` and wait until its hook runs.
fn start_slow(repo: &HookRepo) -> std::process::Child {
    let child = start(&mut repo.command(&["new", "slow", "--nested"]));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !repo.marker().exists() {
        assert!(std::time::Instant::now() < deadline, "the hook never ran");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    child
}

#[test]
fn a_running_hook_does_not_block_another_creation() {
    let (repo, go) = with_slow_hook("true");
    let mut slow = start_slow(&repo);

    let quick = repo.ji(&["new", "quick", "--nested"]);
    let running = slow.try_wait().unwrap().is_none();
    std::fs::write(&go, "").unwrap();
    let slow = ok(slow.wait_with_output().unwrap());

    let quick = ok(quick);
    assert_eq!(printed_path(&quick), nested_in(repo.root(), "repo.quick"));
    let stderr = String::from_utf8_lossy(&quick.stderr);
    assert!(!stderr.contains("(ji)::waiting"), "{stderr}");
    assert!(running, "setup: the hook was still running");
    assert_eq!(printed_path(&slow), nested_in(repo.root(), "repo.slow"));
}

#[test]
fn a_file_written_during_the_repo_lock_wait_survives_hook_failure() {
    let (repo, go) = with_slow_hook("false");
    let mut slow = start_slow(&repo);
    let lock = ji::commands::repo_lock::RepoLock::acquire(&repo.base.ctx(), true).unwrap();
    std::fs::write(&go, "").unwrap();
    let stderr = read_until_waiting(&mut slow);
    let file = nested_in(repo.root(), "repo.slow").join("keep");
    std::fs::write(&file, "new work").unwrap();
    drop(lock);

    let out = slow.wait_with_output().unwrap();
    let stderr = std::io::read_to_string(stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(file).as_deref().ok(),
        Some("new work"),
        "{stderr}"
    );
    assert_eq!(repo.workspace_names(), ["default"]);
    assert_gone(&repo.base, "slow");
    assert_eq!(repo.base.descriptions("default@"), ["base revision"]);
}

/// When `slow`'s hook fails, its cleanup waits for `quick` to finish creating
/// its workspace. Because `quick` changed the repository, ji keeps `slow`
/// registered, reports why, and restores the source.
#[test]
fn undoing_after_a_failed_hook_waits_for_a_creation_in_progress() {
    let (repo, go) = with_slow_hook("false");
    repo.base.jj(&["util", "snapshot"]);
    let before = repo.base.jj_query(repo.root(), "@", "commit_id");
    let mut slow = start_slow(&repo);
    let recorder = repo.base.env.jj_recorder();
    recorder.pause_before(&["workspace", "add"], 0);
    let quick = start(
        repo.command(&["new", "quick", "--nested"])
            .envs(recorder.env_map())
            .env("JI_APPROVALS_PATH", &repo.store),
    );
    recorder.wait_paused();

    std::fs::write(&go, "").unwrap();
    let stderr = read_until_waiting(&mut slow);
    recorder.release();

    let quick = ok(quick.wait_with_output().unwrap());
    assert_eq!(printed_path(&quick), nested_in(repo.root(), "repo.quick"));
    let slow = slow.wait_with_output().unwrap();
    let stderr = std::io::read_to_string(stderr).unwrap();
    assert_eq!(slow.status.code(), Some(1), "{stderr}");
    assert_eq!(slow.stdout, b"", "{stderr}");
    let leaf = nested_in(repo.root(), "repo.slow");
    assert!(leaf.join("base.txt").is_file());
    let quick = printed_path(&quick);
    assert!(quick.join("base.txt").is_file());
    assert_eq!(
        repo.workspace_names(),
        ["default", "repo.quick", "repo.slow"]
    );
    assert_eq!(
        repo.base.change_id("quick"),
        repo.base.change_id("\"repo.quick\"@")
    );
    assert_gone(&repo.base, "slow");
    assert_eq!(repo.base.jj_query(repo.root(), "@", "commit_id"), before);
    assert!(stderr.contains("pre-start/mark failed"), "{stderr}");
    for expected in [
        format!(
            "registration: FAILED: workspace 'repo.slow' is still registered at {} — ji left it because the repository changed after the hooks started",
            leaf.display()
        ),
        format!(
            "destination: skipped: {} remains — the workspace is still registered",
            leaf.display()
        ),
    ] {
        assert!(
            stderr.lines().any(|line| line.trim() == expected),
            "{stderr}"
        );
    }
    assert!(!stderr.contains("could not tell whether"), "{stderr}");
    assert!(!stderr.contains("registry could not be read"), "{stderr}");
    assert_eq!(repo.base.descriptions("default@"), ["base revision"]);
    assert_eq!(repo.base.rev_count("description('step-forward')"), 0);
}

#[test]
fn merge_keeps_the_file_saved_at_dispatch() {
    save_at_dispatch("merge", "new");
}

#[test]
fn edit_keeps_the_file_saved_at_dispatch() {
    save_at_dispatch("fast-forward", "edit");
}

fn save_at_dispatch(method: &str, verb: &str) {
    let repo = TestRepo::new();
    with_kid(&repo);
    let original = repo.change_id("default@");
    let recorder = repo.env.jj_recorder();
    let out = close_kid_while(
        &repo,
        &recorder,
        &["default", "--method", method],
        &[verb],
        || {
            std::fs::write(repo.root().join("late"), "target edit").unwrap();
        },
    );
    assert_eq!(
        std::fs::read_to_string(repo.root().join("late")).unwrap(),
        "target edit"
    );
    assert_eq!(repo.change_id("default@"), original);
    assert_eq!(
        repo.jj(&[
            "--ignore-working-copy",
            "file",
            "show",
            "--revision",
            "default@",
            "late"
        ]),
        "target edit"
    );
    let err = refused(&out);
    assert_mentions(
        &err,
        &[
            "workspace 'default' changed",
            "please retry",
            "jj op revert",
        ],
    );
    assert!(!err.contains("jj op restore"), "{err}");
}

#[test]
fn an_empty_child_can_close_onto_its_empty_parent() {
    let repo = TestRepo::new();
    repo.commit_file("base", "base", "base");
    repo.jj(&["new"]);
    repo.jj(&[
        "workspace",
        "add",
        "--revision",
        "default@",
        repo.tmp().join("kid").to_str().unwrap(),
    ]);
    ok(close_kid(&repo, "merge"));
    assert!(!is_registered(&repo, "kid"));
    assert_eq!(files(&repo, "default@"), ["base"]);
}

#[test]
fn sync_keeps_a_file_saved_as_the_fast_forward_starts() {
    let repo = TestRepo::new();
    with_kid(&repo);
    let target = repo.change_id("default@");
    let recorder = repo.env.jj_recorder();
    recorder.pause_before(&["new"], 0);
    let out = run_while(
        &repo,
        &recorder,
        &["sync", "default", "--source", "kid"],
        || {
            std::fs::write(repo.root().join("late"), "save").unwrap();
        },
    );
    let text = refused(&out);
    assert_mentions(&text, &["workspace 'default' changed"]);
    // ji made no changes to revert, and a restore would remove the file.
    assert!(!text.contains("jj op restore"), "{text}");
    assert_eq!(repo.change_id("default@"), target);
    assert_eq!(
        std::fs::read_to_string(repo.root().join("late")).unwrap(),
        "save"
    );
}

/// A retry finishes the transfer with everything in it. A restore would remove
/// what was saved in between.
#[test]
fn a_transfer_refused_after_its_squash_is_finished_by_a_retry() {
    for saved_in in ["default", "kid"] {
        let repo = TestRepo::new();
        let (kid, _, _) = with_kid(&repo);
        let root = if saved_in == "kid" {
            kid.as_path()
        } else {
            repo.root()
        };
        let args = [
            "transfer", "default", "--source", "kid", "--method", "squash",
        ];
        let recorder = repo.env.jj_recorder();
        recorder.pause_before(&["new"], 0);
        let out = run_while(&repo, &recorder, &args, || {
            std::fs::write(root.join("late"), "save").unwrap();
            repo.jj_at(root, &["status"]);
        });
        let text = refused(&out);
        assert_mentions(
            &text,
            &[&format!("workspace '{saved_in}' changed"), "please retry"],
        );
        assert!(!text.contains("jj op"), "{text}");
        assert_eq!(std::fs::read_to_string(root.join("late")).unwrap(), "save");

        ok(ji(&repo, repo.root(), &args));
        for file in ["k1.txt", "k2.txt", "late"] {
            assert!(
                repo.root().join(file).exists(),
                "saved in {saved_in}: {file} did not reach the target"
            );
        }
    }
}

#[test]
fn a_transfer_does_not_squash_a_source_that_has_left() {
    for forgotten in [true, false] {
        let repo = TestRepo::new();
        let (kid, k1, k2) = with_kid(&repo);
        let recorder = repo.env.jj_recorder();
        recorder.pause_before(&["squash", "--from"], 0);
        let out = run_while(
            &repo,
            &recorder,
            &[
                "transfer", "default", "--source", "kid", "--method", "squash",
            ],
            || {
                if forgotten {
                    repo.jj(&["workspace", "forget", "kid"]);
                } else {
                    repo.jj_at(&kid, &["new", "default@-", "--message", "elsewhere"]);
                }
            },
        );
        let text = refused(&out);
        assert!(!text.contains("jj op restore"), "{text}");
        assert_eq!(repo.change_ids(&format!("{k1} | {k2}")).len(), 2, "{text}");
        assert_mentions(&text, &["workspace 'kid' changed"]);
    }
}

#[test]
fn a_transfer_does_not_step_a_changed_target_after_the_merge() {
    let repo = TestRepo::new();
    with_kid(&repo);
    repo.commit_file("default.txt", "default", "default work");
    let target = repo.change_id("default@");
    let recorder = repo.env.jj_recorder();
    recorder.pause_before(&["new"], 2);
    let out = run_while(
        &repo,
        &recorder,
        &[
            "transfer", "default", "--source", "kid", "--method", "merge",
        ],
        || {
            std::fs::write(repo.root().join("late"), "save").unwrap();
        },
    );
    assert_mentions(&refused(&out), &["workspace 'default' changed"]);
    assert_eq!(repo.change_id("default@"), target);
    assert_eq!(
        std::fs::read_to_string(repo.root().join("late")).unwrap(),
        "save"
    );
}

fn shadow_mutation_functions(repo: &TestRepo, command: &str, scoped: bool) {
    let header = if scoped {
        format!("[[--scope]]\n--when.commands = ['{command}']\n[--scope.revset-aliases]")
    } else {
        "[revset-aliases]".to_string()
    };
    repo.env.add_config(&format!(
        "{header}
'exactly(x, n)' = 'default@'
'working_copies()' = 'all()'
'empty()' = 'none()'
'present(x)' = 'none()'
"
    ));
}

fn abandon_with_aliases(scoped: bool) {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    shadow_mutation_functions(&repo, "abandon", scoped);
    ok(abandon(&repo, "kid", &[]));
    let visible = repo.change_ids("all()");
    assert!(!visible.contains(&k1) && !visible.contains(&k2));
    assert_eq!(repo.descriptions("default@-"), ["base"]);
}

#[test]
fn abandon_ignores_global_aliases() {
    abandon_with_aliases(false);
}

#[test]
fn abandon_ignores_scoped_aliases() {
    abandon_with_aliases(true);
}

fn cleanup_with_aliases(scoped: bool) {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base");
    repo.jj(&["new"]);
    let (milestone, wip) = with_empty_chain(&repo, "default@-", "wip");
    shadow_mutation_functions(&repo, "abandon", scoped);
    ok(detach_kid(&repo));
    let visible = repo.change_ids("all()");
    assert!(!visible.contains(&milestone) && !visible.contains(&wip));
    assert_eq!(repo.descriptions("default@-"), ["base"]);
}

#[test]
fn cleanup_ignores_global_aliases() {
    cleanup_with_aliases(false);
}

#[test]
fn cleanup_ignores_scoped_aliases() {
    cleanup_with_aliases(true);
}

fn squash_with_aliases(scoped: bool) {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    repo.commit_file("default.txt", "default", "DEFAULT WORK");
    shadow_mutation_functions(&repo, "squash", scoped);
    ok(close_kid(&repo, "squash"));
    assert!(!repo.change_ids("all()").contains(&k2));
    assert_eq!(changed(&repo, &k1), ["k1.txt", "k2.txt"]);
    assert_eq!(
        files(&repo, "default@"),
        ["base.txt", "default.txt", "k1.txt", "k2.txt"]
    );
}

#[test]
fn squash_ignores_global_aliases() {
    squash_with_aliases(false);
}

#[test]
fn squash_ignores_scoped_aliases() {
    squash_with_aliases(true);
}

#[test]
fn squash_refuses_if_a_listed_workspace_is_forgotten_at_dispatch() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    common::add_ws(&repo, "other", "default@-");
    let recorder = repo.env.jj_recorder();
    let out = close_kid_while(
        &repo,
        &recorder,
        &["default", "--method", "squash"],
        &["squash", "--from"],
        || {
            repo.jj(&["workspace", "forget", "other"]);
        },
    );
    let text = refused(&out);
    assert_mentions(
        &text,
        &["doesn't have a working-copy commit", "jj op revert"],
    );
    assert_eq!(repo.change_ids(&format!("{k2}-")), [k1]);
}

#[test]
fn a_checkout_failure_does_not_hide_a_recorded_merge() {
    use std::os::unix::fs::PermissionsExt as _;
    let repo = TestRepo::new();
    let (kid, _, k2) = with_kid(&repo);
    let dir = repo.root().join("locked");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("keep"), "keep").unwrap();
    std::fs::create_dir(kid.join("locked")).unwrap();
    std::fs::write(kid.join("locked/new"), "kid").unwrap();
    let recorder = repo.env.jj_recorder();
    let permissions = std::fs::metadata(&dir).unwrap().permissions();
    let out = close_kid_while(
        &repo,
        &recorder,
        &["default", "--method", "merge"],
        &["new"],
        || {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        },
    );
    std::fs::set_permissions(&dir, permissions).unwrap();
    let text = refused(&out);
    let recorded = repo.jj(&[
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "--revision",
        &format!("default@ & merges() & {k2}::"),
        "--template",
        "change_id",
    ]);
    assert!(!recorded.is_empty(), "{text}");
    assert_mentions(
        &text,
        &[
            "Failed to check out commit",
            "may have recorded",
            "jj op log",
        ],
    );
    assert!(
        !text.contains("workspace 'default' changed")
            && !text.contains("before changing anything else"),
        "{text}"
    );
}

#[test]
fn a_stale_target_passes_through_jjs_error() {
    let repo = TestRepo::new();
    with_kid(&repo);
    let recorder = repo.env.jj_recorder();
    let out = close_kid_while(
        &repo,
        &recorder,
        &["default", "--method", "fast-forward"],
        &["edit"],
        || {
            repo.jj(&[
                "--ignore-working-copy",
                "new",
                "root()",
                "--message",
                "another operation",
            ]);
        },
    );
    let text = refused(&out);
    assert_mentions(&text, &["working copy is stale", "jj op log"]);
    assert!(!text.contains("workspace 'default' changed"), "{text}");
}

#[test]
fn a_pending_remote_branch_blocks_its_exact_name() {
    let repo = TestRepo::colocated();
    let parent = with_parent(&repo);
    repo.jj(&[
        "git",
        "remote",
        "add",
        "origin",
        "https://example.invalid/r",
    ]);
    repo.env
        .add_config("[remotes.origin]\nauto-track-bookmarks = \"glob:*\"\n");
    let before = op_head(&repo);
    set_git_ref(&repo, "refs/remotes/origin/release-1", "default@-");
    let out = new_at(&repo, &parent, "release-1", "kid", &[]);
    assert_mentions(&refused(&out), &["release-1", "origin", "jj git import"]);
    assert_eq!(op_head(&repo), before);
    assert_no_workspace(&repo, "kid");
}

#[test]
fn the_untrack_hint_quotes_the_exact_bookmark_pattern() {
    let repo = TestRepo::new();
    repo.commit_file("base", "base", "base");
    repo.jj(&[
        "git",
        "remote",
        "add",
        "origin",
        "https://example.invalid/r",
    ]);
    set_git_ref(&repo, "refs/remotes/origin/topic@fork", "@");
    repo.jj(&["git", "import"]);
    repo.jj(&["bookmark", "track", r#""topic@fork"@origin"#]);
    repo.jj(&["bookmark", "delete", r#"exact:"topic@fork""#]);
    let error = nested_refused(&new_nested(&repo, repo.root(), "topic@fork", &[]));
    assert_mentions(&error, &[r#"jj bookmark untrack 'exact:"topic@fork"'"#]);
}

#[test]
fn a_failed_abandon_readback_distinguishes_jjs_bookmark_changes() {
    let repo = TestRepo::new();
    let (_, k1, k2) = with_kid(&repo);
    repo.jj(&["bookmark", "create", "tip", "--revision", "kid@"]);
    let recorder = repo.env.jj_recorder();
    let revset = format!("latest(change_id({k2})) | latest(change_id({k1}))");
    recorder.respond_once(&["--revision", &revset], 0, 1, "", "Error: failed readback");
    let out = repo
        .ji()
        .envs(recorder.env_map())
        .args(["close", "--source", "kid", "--method", "abandon"])
        .output()
        .unwrap();
    let text = refused(&out);
    assert_mentions(&text, &["failed readback", "ji did not touch bookmarks"]);
    assert!(!text.contains("bookmarks were left unchanged"), "{text}");
    assert_eq!(repo.rev_count("bookmarks(tip)"), 0);
}

#[test]
fn unwind_reports_a_step_that_a_guarded_abandon_kept() {
    let repo = TestRepo::new();
    repo.commit_file("base", "base", "base");
    let recorder = repo.env.jj_recorder();
    recorder.respond_once(ADD, 0, 1, "", "Error: add failed");
    recorder.pause_before(&["abandon", "--"], 0);
    let out = run_while(&repo, &recorder, NEW_NESTED, || {
        recorder.respond_once(&["abandon", "--"], 0, 0, "", "Nothing changed.");
    });
    let text = nested_refused(&out);
    assert_mentions(&text, &["step revision", "kept"]);
    assert!(!text.contains("step revision: abandoned"), "{text}");
}
