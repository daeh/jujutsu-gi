//! Colocated creation, guarded forget, and Git cleanup warnings.
mod common;

use common::{TestRepo, add_ws, fail_git_worktree};
use ji::{approvals, commands, config::Config, jujutsu};
use ji_test_support::JjRecorder;
use std::fs;
use std::path::Path;

fn recorded_context(repo: &TestRepo, recorder: &JjRecorder) -> ji::workspace_link::RepoContext {
    ji::workspace_link::RepoContext::discover_from_with_env(
        repo.root(),
        jujutsu::JjEnv::exact(recorder.env_map().clone(), repo.env.tmp_dir().to_path_buf()),
    )
    .unwrap()
}

fn git_ref(repo: &TestRepo, bookmark: &str) -> Option<String> {
    let out = repo
        .env
        .audited_utility(
            &common::real_git(&repo.env),
            repo.root(),
            &[
                "show-ref",
                "--verify",
                "--hash",
                &format!("refs/heads/{bookmark}"),
            ],
        )
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).unwrap().trim().to_string())
}

fn recorded_cli(repo: &TestRepo, recorder: &JjRecorder, args: &[&str]) -> (bool, String) {
    let out = repo
        .ji()
        .envs(recorder.env_map())
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn new_cli(repo: &TestRepo, recorder: &JjRecorder) -> (bool, String) {
    recorded_cli(
        repo,
        recorder,
        &[
            "new",
            "feat",
            "--path",
            repo.tmp().join("feat").to_str().unwrap(),
        ],
    )
}

fn configure_hook(repo: &TestRepo, command: &str) {
    fs::create_dir_all(repo.root().join(".config")).unwrap();
    fs::write(
        repo.root().join(".config/ji.toml"),
        format!("[pre-start]\ncheck = {command:?}\n"),
    )
    .unwrap();
    let out = repo
        .ji()
        .args(["config", "approvals", "add", "--configured", "--yes"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn anchor_colocation_uses_jjs_exact_sentences_and_rejects_unknown_output() {
    for (repo, expected, sentence) in [
        (
            TestRepo::colocated(),
            true,
            "Workspace 'default' is currently colocated with Git.",
        ),
        (
            TestRepo::new(),
            false,
            "Workspace 'default' is currently not colocated with Git.",
        ),
    ] {
        let stdout = repo.jj(&["--ignore-working-copy", "git", "colocation", "status"]);
        assert_eq!(stdout.lines().next(), Some(sentence));
        let recorder = repo.env.jj_recorder();
        let ctx = recorded_context(&repo, &recorder);
        assert_eq!(jujutsu::anchor_colocated(&ctx).unwrap(), expected);
        recorder.respond_once(
            &["git", "colocation", "status"],
            0,
            0,
            "unrecognized colocation\n",
            "",
        );
        assert!(jujutsu::anchor_colocated(&ctx).is_err());
        assert_eq!(
            recorder.calls_with(&["git", "colocation", "status"]).len(),
            2
        );
    }
}

#[test]
fn cli_new_exports_before_hooks_and_unwind_exports_the_deletion() {
    for fail_hook in [false, true] {
        let repo = TestRepo::colocated();
        // The marker is outside the destination, so it does not inhibit unwind.
        let marker = repo.tmp().join("hook-saw-ref");
        configure_hook(
            &repo,
            &format!(
                "git show-ref --verify refs/heads/feat > '{}'; {}",
                marker.display(),
                if fail_hook { "exit 7" } else { "true" }
            ),
        );
        let recorder = repo.env.jj_recorder();
        let (ok, text) = new_cli(&repo, &recorder);
        let reference = git_ref(&repo, "feat"); // before any further jj command
        assert_eq!(ok, !fail_hook, "{text}");
        assert!(
            fs::read_to_string(marker)
                .unwrap()
                .contains("refs/heads/feat"),
            "{text}"
        );
        assert_eq!(reference.is_some(), !fail_hook, "{text}");
        assert_eq!(repo.tmp().join("feat").exists(), !fail_hook, "{text}");
        assert_eq!(
            recorder.calls_with(&["git", "export"]).len(),
            if fail_hook { 2 } else { 1 }
        );
    }
}

#[test]
fn cli_new_non_colocated_and_predispatch_refusal_do_not_export() {
    let repo = TestRepo::new();
    let recorder = repo.env.jj_recorder();
    let (ok, text) = new_cli(&repo, &recorder);
    assert!(ok, "{text}");
    assert_eq!(
        recorder.calls_with(&["git", "export"]),
        Vec::<Vec<String>>::new()
    );
    let repo = TestRepo::colocated();
    repo.jj(&["bookmark", "create", "feat"]);
    let recorder = repo.env.jj_recorder();
    let (ok, text) = new_cli(&repo, &recorder);
    assert!(!ok && text.contains("already exists"), "{text}");
    assert_eq!(
        recorder.calls_with(&["git", "export"]),
        Vec::<Vec<String>>::new()
    );
}

#[test]
fn cli_new_partial_export_surfaces_jj_warning_lines() {
    let repo = TestRepo::colocated();
    repo.jj(&["bookmark", "create", "foo"]);
    repo.jj(&["--ignore-working-copy", "bookmark", "create", "foo/bar"]);
    let recorder = repo.env.jj_recorder();
    let (ok, text) = new_cli(&repo, &recorder);
    assert!(git_ref(&repo, "feat").is_some(), "{text}");
    assert!(ok, "{text}");
    assert!(
        text.contains("jj: Warning: Failed to export some bookmarks:"),
        "{text}"
    );
    assert!(text.contains("jj: ") && text.contains("foo/bar"), "{text}");
}

#[test]
fn cli_new_export_failure_warns_and_degrades_later_unwind_evidence() {
    for fail_hook in [false, true] {
        let repo = TestRepo::colocated();
        if fail_hook {
            configure_hook(&repo, "exit 7");
        }
        let recorder = repo.env.jj_recorder();
        recorder.respond_once(
            &["git", "export"],
            0,
            1,
            "",
            "Error: fixture export failed\n",
        );
        let (ok, text) = new_cli(&repo, &recorder);
        assert!(git_ref(&repo, "feat").is_none(), "{text}");
        assert_eq!(ok, !fail_hook, "{text}");
        assert!(
            text.contains("could not export Git refs") && text.contains("fixture export failed"),
            "{text}"
        );
        assert!(
            repo.tmp().join("feat").is_dir(),
            "degraded evidence keeps the workspace: {text}"
        );
        if fail_hook {
            assert!(text.contains("pre-start hook"), "{text}");
            assert!(
                repo.registered_workspaces(repo.root())
                    .contains(&"feat".to_string()),
                "{text}"
            );
        }
        assert_eq!(
            recorder.calls_with(&["git", "export"]).len(),
            if fail_hook { 2 } else { 1 }
        );
    }
}

#[test]
fn cli_new_readback_failure_after_progress_still_exports_once() {
    let repo = TestRepo::colocated();
    repo.commit_file("work", "source work", "source work");
    let before = repo.change_id("@");
    let recorder = repo.env.jj_recorder();
    // Both use workspace_head_id: save the old head, then read the new one.
    let template = r#"json({"change_id" => change_id, "commit_id" => commit_id}) ++ "\n""#;
    recorder.respond_once(
        &["--template", template],
        1,
        1,
        "",
        "Error: fixture readback failed\n",
    );
    let (ok, text) = new_cli(&repo, &recorder);
    assert!(!ok && text.contains("fixture readback failed"), "{text}");
    assert!(git_ref(&repo, "feat").is_none());
    assert_eq!(
        recorder.calls_with(&["new", "--message"]).len(),
        1,
        "{text}"
    );
    assert_eq!(recorder.calls_with(&["git", "export"]).len(), 1, "{text}");
    assert_ne!(
        repo.jj(&[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "--revision",
            "@",
            "--template",
            "change_id"
        ]),
        before
    );
    assert_eq!(recorder.calls_with(&["abandon"]), Vec::<Vec<String>>::new());
    assert_eq!(
        recorder.calls_with(&["workspace", "forget"]),
        Vec::<Vec<String>>::new()
    );
}

#[test]
fn cli_new_source_replacement_refuses_progress_before_dispatch() {
    let repo = TestRepo::colocated();
    let source = add_ws(&repo, "source", "@");
    fs::write(source.join("work"), "source work").unwrap();
    repo.jj_at(&source, &["describe", "--message", "source work"]);
    let template = r#"json({"change_id" => change_id, "commit_id" => commit_id}) ++ "\n""#;
    let saved_head = repo.jj_at(
        &source,
        &[
            "log",
            "--no-graph",
            "--revision",
            "@",
            "--template",
            template,
        ],
    );
    let recorder = repo.env.jj_recorder();
    recorder.pause_before(&["--template", template], 0);
    let child = repo
        .ji()
        .current_dir(&source)
        .envs(recorder.env_map())
        .args([
            "new",
            "feat",
            "--revision",
            "source@",
            "--path",
            repo.tmp().join("feat").to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    recorder.wait_paused();
    fs::rename(&source, repo.tmp().join("saved-source")).unwrap();
    fs::create_dir_all(source.join(".jj")).unwrap();
    fs::write(
        source.join(".jj/repo"),
        repo.root().join(".jj/repo").to_str().unwrap(),
    )
    .unwrap();
    // Finish the already-built restore-head read; the next builder is progress.
    recorder.respond_once(&["--template", template], 0, 0, &saved_head, "");
    recorder.release();
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && text.contains("step source workspace forward"),
        "{text}"
    );
    assert!(
        recorder.calls_with(&["new", "--message"]).is_empty(),
        "{text}"
    );
    assert!(recorder.calls_with(&["git", "export"]).is_empty(), "{text}");
}

fn operation_repo() -> TestRepo {
    let repo = TestRepo::colocated();
    fs::create_dir_all(repo.root().join(".config")).unwrap();
    fs::write(
        repo.root().join(".config/ji.toml"),
        "workspace-path = '../{{ bookmark }}'\n",
    )
    .unwrap();
    repo.commit_file("base", "base", "base work");
    repo.jj(&["bookmark", "create", "default"]);
    let feat = add_ws(&repo, "feat", "@");
    fs::write(feat.join("work"), "feature work").unwrap();
    repo.jj_at(&feat, &["describe", "--message", "feature work"]);
    repo.jj_at(&feat, &["bookmark", "create", "feat"]);
    repo
}

#[test]
fn cli_sync_close_and_transfer_move_git_refs_with_one_export() {
    for args in [
        vec!["sync", "--source", "feat", "default"],
        vec!["close", "--source", "feat", "default", "--method", "merge"],
        vec![
            "transfer", "--source", "feat", "default", "--method", "merge",
        ],
    ] {
        let repo = operation_repo();
        let before = git_ref(&repo, "default").unwrap();
        let recorder = repo.env.jj_recorder();
        let (ok, text) = recorded_cli(&repo, &recorder, &args);
        let after = git_ref(&repo, "default").unwrap();
        assert!(ok, "{args:?}: {text}");
        assert_ne!(after, before, "{args:?}: {text}");
        assert_eq!(
            recorder.calls_with(&["git", "export"]).len(),
            1,
            "{args:?}: {text}"
        );
        let expected = repo.jj(&[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "--revision",
            "default",
            "--template",
            "commit_id",
        ]);
        assert_eq!(after, expected);
    }
}

#[test]
fn cli_error_after_mutation_exports_and_keeps_original_error_on_export_failure() {
    for fail_export in [false, true] {
        let repo = operation_repo();
        let recorder = repo.env.jj_recorder();
        recorder.respond_once(
            &["workspace", "forget"],
            0,
            1,
            "",
            "Error: fixture forget failed\n",
        );
        if fail_export {
            recorder.pause_before(&["git", "export"], 0);
        }
        let child = repo
            .ji()
            .envs(recorder.env_map())
            .args(["close", "--source", "feat", "default", "--method", "squash"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        if fail_export {
            recorder.wait_paused();
            fs::rename(repo.root().join(".git"), repo.tmp().join("saved-git")).unwrap();
            recorder.release();
        }
        let out = child.wait_with_output().unwrap();
        if fail_export {
            fs::rename(repo.tmp().join("saved-git"), repo.root().join(".git")).unwrap();
        }
        let text = String::from_utf8_lossy(&out.stderr);
        if !fail_export {
            assert!(git_ref(&repo, "default").is_some());
        }
        assert!(!out.status.success(), "{text}");
        assert!(text.contains("fixture forget failed"), "{text}");
        assert_eq!(recorder.calls_with(&["git", "export"]).len(), 1, "{text}");
        if fail_export {
            assert!(text.contains("could not export Git refs"), "{text}");
        }
    }
}

fn worktrees(repo: &TestRepo) -> Vec<String> {
    let git = repo.root().join(".git");
    let common = if git.is_dir() {
        git
    } else {
        repo.tmp().join("G/.git")
    };
    let mut entries: Vec<_> = match fs::read_dir(common.join("worktrees")) {
        Ok(entries) => entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => panic!("list worktrees: {e}"),
    };
    entries.sort();
    entries
}

fn has_gitlink(dir: &Path) -> bool {
    dir.join(".git").is_file()
}

fn create(
    repo: &TestRepo,
    dest: &Path,
    config: &Config,
) -> anyhow::Result<commands::types::CreateResult> {
    let mut store = approvals::Approvals::default();
    store.approve(
        "fixture",
        approvals::configured_hooks(config)
            .into_iter()
            .map(|h| h.template),
    );
    let approvals::Gate::Approved(hooks) = approvals::gate(config, "fixture", &store) else {
        unreachable!()
    };
    commands::create::create(&commands::create::CreateParams {
        ctx: &repo.ctx(),
        config,
        repo_name: "repo",
        bookmark: "feat",
        revision: "@",
        entry_ws_root: repo.root(),
        source_ws_root: repo.root(),
        ws_path: dest,
        msg: "created",
        hooks: &hooks,
        quiet: false,
        source_expect: None,
        contained_in: None,
    })
}

fn new_child(repo: &TestRepo) -> std::path::PathBuf {
    let dest = repo.tmp().join("feat");
    create(repo, &dest, &Config::default()).unwrap();
    dest
}

fn close(repo: &TestRepo, delete: bool) -> (bool, String) {
    let mut cmd = repo.ji();
    cmd.args(["close", "--source", "feat", "--method", "detach"]);
    if delete {
        cmd.arg("--delete-files");
    }
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

#[test]
fn a_failed_colocated_add_removes_the_directory_ji_made() {
    let repo = TestRepo::colocated();
    fail_git_worktree(&repo.env, "add", "fixture add refused");
    let dest = repo.tmp().join("parents/nested/feat");
    let error = create(&repo, &dest, &Config::default()).unwrap_err();
    assert!(
        format!("{error:#}").contains("fixture add refused"),
        "{error:#}"
    );
    assert!(!dest.exists(), "{error:#}");
    assert!(!repo.tmp().join("parents").exists(), "{error:#}");
    assert_eq!(
        jujutsu::list_workspace_entries(&repo.ctx()).unwrap().len(),
        1
    );
}

#[test]
fn ji_new_after_a_stale_registration_fails_without_residue() {
    let repo = TestRepo::colocated();
    let dest = add_ws(&repo, "feat", "@");
    let before = worktrees(&repo);
    fs::remove_dir_all(&dest).unwrap();
    jujutsu::workspace_forget_without_snapshot(&repo.ctx(), "feat").unwrap();
    let error = create(&repo, &dest, &Config::default()).unwrap_err();
    assert!(
        format!("{error:#}").contains("missing but already registered worktree"),
        "{error:#}"
    );
    assert!(!dest.exists(), "{error:#}");
    assert_eq!(worktrees(&repo), before);
}

#[test]
fn a_forget_whose_git_cleanup_fails_surfaces_jjs_warning() {
    let repo = TestRepo::colocated();
    let dest = new_child(&repo);
    fail_git_worktree(&repo.env, "prune", "fixture prune refused");
    let (ok, text) = close(&repo, true);
    assert!(ok, "{text}");
    assert!(!dest.exists(), "{text}");
    assert!(
        text.contains("jj: ") && text.contains("fixture prune refused"),
        "{text}"
    );
}

#[test]
fn jj_warning_lines_are_escaped() {
    let repo = TestRepo::colocated();
    new_child(&repo);
    let stderr = "fixture \u{1b}[31m prune refused";
    fail_git_worktree(&repo.env, "prune", stderr);
    let (ok, text) = close(&repo, true);
    assert!(ok, "{text}");
    assert!(text.contains(&approvals::render_line(stderr)), "{text}");
    assert!(!text.contains('\u{1b}'), "{text:?}");
}

#[test]
fn ji_new_in_a_colocated_repo_creates_a_git_worktree() {
    let repo = TestRepo::colocated();
    assert!(has_gitlink(&new_child(&repo)));
    assert_eq!(worktrees(&repo).len(), 1);
}

/// ji runs Git itself for one read; the log names the program that ran.
#[test]
fn the_subprocess_log_names_git_and_jj_calls_apart() {
    let repo = TestRepo::colocated();
    let log = repo.tmp().join("calls.log");
    let out = repo
        .ji()
        .env("JI_LOG", &log)
        .args(["new", "feat", "--path"])
        .arg(repo.tmp().join("feat"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = fs::read_to_string(log).unwrap();
    assert!(log.contains("ms  git for-each-ref\n"), "{log}");
    assert!(!log.contains("jj git for-each-ref"), "{log}");
    assert!(log.contains("ms  jj git root\n"), "{log}");
}

#[test]
fn ji_new_in_a_non_colocated_repo_creates_no_gitlink() {
    let repo = TestRepo::new();
    assert!(!has_gitlink(&new_child(&repo)));
}

#[test]
fn a_failed_ji_new_unwinds_without_leaving_a_worktree_registration() {
    let repo = TestRepo::colocated();
    let dest = repo.tmp().join("feat");
    let mut config = Config::default();
    config.pre_start.insert("fail".into(), "exit 7".into());
    let error = create(&repo, &dest, &config).unwrap_err();
    assert!(format!("{error:#}").contains("pre-start hook"), "{error:#}");
    assert!(!dest.exists(), "{error:#}");
    assert!(worktrees(&repo).is_empty(), "{error:#}");
}

#[test]
fn close_detach_with_delete_files_leaves_no_worktree_registration() {
    let repo = TestRepo::colocated();
    let dest = new_child(&repo);
    let (ok, text) = close(&repo, true);
    assert!(ok, "{text}");
    assert!(!dest.exists());
    assert_eq!(worktrees(&repo), Vec::<String>::new());
}

#[test]
fn forgetting_a_deleted_colocated_workspace_leaves_its_registration() {
    let repo = TestRepo::colocated();
    let dest = add_ws(&repo, "feat", "@");
    let before = worktrees(&repo);
    assert_eq!(before.len(), 1);
    fs::remove_dir_all(dest).unwrap();
    jujutsu::workspace_forget_without_snapshot(&repo.ctx(), "feat").unwrap();
    assert_eq!(worktrees(&repo), before);
}

#[test]
fn user_git_colocate_false_is_honoured() {
    let repo = TestRepo::colocated();
    repo.env.add_config("[git]\ncolocate = false\n");
    assert!(!has_gitlink(&new_child(&repo)));
    assert_eq!(worktrees(&repo), Vec::<String>::new());
}

#[test]
fn closing_a_non_colocated_child_of_a_colocated_repo_is_clean() {
    let repo = TestRepo::colocated();
    let dest = repo.tmp().join("feat");
    repo.jj(&[
        "workspace",
        "add",
        "--revision",
        "@-",
        "--no-colocate",
        "--name",
        "feat",
        dest.to_str().unwrap(),
    ]);
    assert!(!has_gitlink(&dest));
    let (ok, text) = close(&repo, true);
    assert!(ok, "{text}");
    assert!(!text.contains("warning"), "{text}");
    assert!(!dest.exists());
}

fn foreign_gitlink_close() -> String {
    let repo = TestRepo::new();
    let dest = add_ws(&repo, "feat", "@");
    let other = TestRepo::colocated();
    let foreign = add_ws(&other, "foreign", "@");
    // Absolute pointer because the foreign workspace's relative pointer would
    // resolve against a different parent at the destination.
    let raw = fs::read_to_string(foreign.join(".git")).unwrap();
    let target = foreign
        .join(raw.trim_end().strip_prefix("gitdir: ").unwrap())
        .canonicalize()
        .unwrap();
    fs::write(dest.join(".git"), format!("gitdir: {}\n", target.display())).unwrap();
    repo.jj_at(&dest, &["status"]);
    let before = common::op_head(&repo);
    let (ok, text) = close(&repo, false);
    assert!(!ok, "{text}");
    assert!(
        text.contains("move it away first") && text.contains("jj workspace forget feat"),
        "{text}"
    );
    assert_eq!(common::op_head(&repo), before);
    assert_eq!(
        jujutsu::list_workspace_entries(&repo.ctx()).unwrap().len(),
        2
    );
    assert!(has_gitlink(&dest));
    assert!(target.is_dir());
    text
}

#[test]
fn close_detach_spares_a_foreign_gitlink() {
    foreign_gitlink_close();
}

#[test]
fn an_ownership_refusal_on_closes_first_mutation_has_no_recovery_hint() {
    let text = foreign_gitlink_close();
    for hint in ["jj undo", "jj op restore", "jj op log"] {
        assert!(!text.contains(hint), "{text}");
    }
}

#[test]
fn forgetting_in_a_repository_initialized_inside_a_linked_git_worktree() {
    let repo = TestRepo::linked_colocated();
    let before = worktrees(&repo);
    let dest = new_child(&repo);
    assert!(has_gitlink(&dest));
    let backend = jujutsu::git_dir(&repo.ctx()).unwrap();
    let common = ji::workspace_link::common_git_dir(&backend).unwrap();
    assert_eq!(
        ji::workspace_link::gitlink_ownership(&dest, &common).unwrap(),
        ji::workspace_link::GitlinkOwnership::Ours
    );
    assert_eq!(worktrees(&repo).len(), before.len() + 1);
    let (ok, text) = close(&repo, true);
    assert!(ok, "{text}");
    assert!(!dest.exists());
    assert_eq!(worktrees(&repo), before);
}

#[test]
fn a_secondary_aliasing_the_primary_is_never_forgotten() {
    let repo = TestRepo::linked_colocated();
    let dest = add_ws(&repo, "feat", "@");
    let primary_gitlink = fs::read(repo.root().join(".git")).unwrap();
    let before = worktrees(&repo);
    fs::rename(&dest, repo.tmp().join("saved-feat")).unwrap();
    std::os::unix::fs::symlink(repo.root(), &dest).unwrap();
    let (ok, text) = close(&repo, false);
    assert!(!ok, "{text}");
    assert!(text.contains("it is workspace default, not feat"), "{text}");
    assert!(!text.contains("jj workspace forget"), "{text}");
    assert_eq!(fs::read(repo.root().join(".git")).unwrap(), primary_gitlink);
    assert_eq!(worktrees(&repo), before);
}
