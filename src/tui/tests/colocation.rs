//! Export belongs to the action's undo span, including partially failed batches.
use super::*;
use ji_test_support::JjRecorder;

fn fixture() -> (TestEnv, JjRecorder, PathBuf, App, String) {
    let (env, root, _) = jj_repo_with_workspaces(&[]);
    env.jj(&root, &["git", "colocation", "enable"]);
    env.jj(&root, &["bookmark", "create", "first", "second"]);
    env.jj(&root, &["new", "--message", "next revision"]);
    let target = env.jj(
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
    let recorder = env.jj_recorder();
    let mut app = app_over_env(
        &root,
        vec![ws_at("default", &root)],
        jujutsu::JjEnv::exact(recorder.env_map().clone(), env.tmp_dir().to_path_buf()),
    );
    app.refresh();
    (env, recorder, root, app, target)
}

fn git_ref(env: &TestEnv, root: &Path, name: &str) -> String {
    let out = env
        .audited_utility(
            Path::new("/usr/bin/git"),
            root,
            &[
                "show-ref",
                "--verify",
                "--hash",
                &format!("refs/heads/{name}"),
            ],
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn tug(root: &Path, target: &str, names: &[&str]) -> PendingHandoff {
    PendingHandoff::BookmarkTug {
        names: names.iter().map(ToString::to_string).collect(),
        head_id: target.to_string(),
        subject: BookmarksSubject {
            name: "default".into(),
            root: root.to_path_buf(),
        },
    }
}

#[test]
fn bookmark_batch_exports_successful_moves_despite_one_failure_before_history_post() {
    let (env, recorder, root, mut app, target) = fixture();
    let before = git_ref(&env, &root, "first");
    recorder.respond_once(&["--", "second"], 0, 1, "", "Error: fixture move failed\n");
    let output = effect::execute(tug(&root, &target, &["first", "second"]), &app.ctx);
    let after = git_ref(&env, &root, "first");
    assert_ne!(before, after);
    assert_eq!(git_ref(&env, &root, "second"), before);
    assert_eq!(recorder.calls_with(&["git", "export"]).len(), 1);
    let exported_head = jujutsu::require_single_op_head(&app.ctx).unwrap();
    effect::apply(&mut app, output);
    assert_eq!(app.action_history.last_op_head, Some(exported_head));
    assert!(app.status.plain_text().contains("fixture move failed"));
}

#[test]
fn undoing_a_bookmark_change_asks_about_a_save_before_it() {
    for kind in ["create", "tug", "delete"] {
        let (_env, _recorder, root, mut app, target) = fixture();
        let action = match kind {
            "create" => PendingHandoff::BookmarkCreate {
                name: "fresh".into(),
                change_id: target,
            },
            "tug" => tug(&root, &target, &["first"]),
            _ => PendingHandoff::BookmarkDelete {
                names: vec!["first".into()],
                subject: BookmarksSubject {
                    name: "default".into(),
                    root: root.clone(),
                },
            },
        };
        let saved = root.join("saved.txt");
        std::fs::write(&saved, "saved").unwrap();
        let output = effect::execute(action, &app.ctx);
        effect::apply(&mut app, output);
        assert!(app.action_history.can_undo(), "{kind}");
        let tui = await_job(press(Tui::starting_in(app, Mode::List), KeyCode::Char('Z')));
        assert!(
            matches!(tui.mode(), Mode::UndoRedoConfirm { is_redo: false }),
            "{kind}"
        );
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "saved", "{kind}");
    }
}

/// The dialog showed the bookmark where jj had it. Importing the branch first
/// would delete it wherever Git has it now.
#[test]
fn deleting_a_bookmark_keeps_a_branch_that_git_moved_meanwhile() {
    let (env, _recorder, root, mut app, target) = fixture();
    let moved = env.jj(
        &root,
        &[
            "log",
            "--no-graph",
            "--revision",
            &target,
            "--template",
            "commit_id",
        ],
    );
    let out = env
        .audited_utility(
            Path::new("/usr/bin/git"),
            &root,
            &["update-ref", "refs/heads/first", &moved],
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let output = effect::execute(
        PendingHandoff::BookmarkDelete {
            names: vec!["first".into()],
            subject: BookmarksSubject {
                name: "default".into(),
                root: root.clone(),
            },
        },
        &app.ctx,
    );
    effect::apply(&mut app, output);
    assert_eq!(git_ref(&env, &root, "first"), moved);
    let text = app.status.plain_text();
    assert!(
        text.contains("first"),
        "ji must report the branch it left: {text}"
    );
}

#[test]
fn bookmark_move_undo_redo_need_no_confirmation_after_export() {
    let (env, recorder, root, mut app, target) = fixture();
    let before = git_ref(&env, &root, "first");
    let output = effect::execute(tug(&root, &target, &["first"]), &app.ctx);
    let after = git_ref(&env, &root, "first");
    let exported_head = jujutsu::require_single_op_head(&app.ctx).unwrap();
    effect::apply(&mut app, output);
    assert_eq!(app.action_history.last_op_head, Some(exported_head));
    let mut tui = Tui::starting_in(app, Mode::List);
    for (key, expected) in [('Z', before), ('Y', after)] {
        tui = await_job(press(tui, KeyCode::Char(key)));
        assert_eq!(git_ref(&env, &root, "first"), expected);
        assert!(!matches!(tui.mode(), Mode::UndoRedoConfirm { .. }));
        assert_eq!(
            tui.app().action_history.last_op_head,
            Some(jujutsu::require_single_op_head(&tui.app().ctx).unwrap())
        );
    }
    assert_eq!(
        recorder.calls_with(&["git", "export"]).len(),
        1,
        "live restores do not request export"
    );
}

#[test]
fn id_shaped_bookmark_refusals_never_dispatch_or_export() {
    for create in [false, true] {
        let (env, recorder, root, mut app, target) = fixture();
        env.jj(&root, &["bookmark", "create", &"k".repeat(32)]);
        let action = if create {
            PendingHandoff::BookmarkCreate {
                name: "created".into(),
                change_id: target,
            }
        } else {
            tug(&root, &target, &["first"])
        };
        let output = effect::execute(action, &app.ctx);
        assert_eq!(
            recorder.calls_with(&["git", "export"]),
            Vec::<Vec<String>>::new()
        );
        assert_eq!(
            recorder.calls_with(&["bookmark", "set"]),
            Vec::<Vec<String>>::new()
        );
        assert_eq!(
            recorder.calls_with(&["bookmark", "create"]),
            Vec::<Vec<String>>::new()
        );
        effect::apply(&mut app, output);
        assert!(app.status.plain_text().contains("named like a revision id"));
    }
}

#[test]
fn a_new_bookmark_name_shaped_like_an_id_is_never_created() {
    let (_env, recorder, _root, mut app, target) = fixture();
    let shaped = "k".repeat(32);
    let output = effect::execute(
        PendingHandoff::BookmarkCreate {
            name: shaped.clone(),
            change_id: target,
        },
        &app.ctx,
    );
    assert_eq!(
        recorder.calls_with(&["bookmark", "create"]),
        Vec::<Vec<String>>::new()
    );
    effect::apply(&mut app, output);
    let status = app.status.plain_text();
    assert!(
        status.contains(&format!(
            "bookmark name '{shaped}' has the form of a full change or commit id"
        )),
        "{status}"
    );
}

#[test]
fn export_failure_is_reported_once_by_the_tui() {
    let (env, recorder, root, mut app, target) = fixture();
    let before = git_ref(&env, &root, "first");
    recorder.respond_once(
        &["git", "export"],
        0,
        1,
        "",
        "Error: fixture export failed\n",
    );
    let output = effect::execute(tug(&root, &target, &["first"]), &app.ctx);
    assert_eq!(git_ref(&env, &root, "first"), before);
    effect::apply(&mut app, output);
    assert_eq!(
        app.status
            .plain_text()
            .matches("could not export Git refs")
            .count(),
        1
    );
    assert_eq!(recorder.calls_with(&["git", "export"]).len(), 1);
}

#[test]
fn commands_layer_effect_exports_once() {
    let mut s = scenario::Scenario::with(&["obs"]).selecting("obs").start();
    s.env
        .jj(s.root("default"), &["git", "colocation", "enable"]);
    s.press(KeyCode::Char('s'))
        .press(KeyCode::Enter)
        .wait_worker();
    assert_eq!(
        s.recorder.calls_with(&["git", "export"]).len(),
        1,
        "{}",
        s.app().status.plain_text()
    );
}
