//! Races driven through the jj-call recorder: a job's own jj calls are logged
//! and one of them can be held while the test changes the repository.

use super::*;
use ji_test_support::JjRecorder;

/// Route `app`'s jj calls through a new recorder.
fn record_calls(app: &mut App, env: &TestEnv) -> JjRecorder {
    let recorder = env.jj_recorder();
    let root = app.ctx.root().to_path_buf();
    app.ctx = workspace_link::RepoContext::anchor_between_with_env(
        &root,
        &root,
        jujutsu::JjEnv::exact(recorder.env_map().clone(), env.tmp_dir().to_path_buf()),
    )
    .unwrap();
    recorder
}

/// A repository with `default` and `obs`, and an `App` whose jj calls go
/// through a recorder. `obs_ahead` gives `obs` a change of its own, so a
/// Close merges it into its target rather than detaching it.
fn recorded_repo(obs_ahead: bool) -> (TestEnv, JjRecorder, PathBuf, PathBuf, App) {
    let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
    if obs_ahead {
        std::fs::write(linked[0].join("g"), "obs work\n").unwrap();
        env.jj(&linked[0], &["describe", "--message", "obs work"]);
    }
    std::fs::create_dir_all(root.join(".ji")).unwrap();
    let mut app = app_over(
        &root,
        vec![ws_at("default", &root), ws_at("obs", &linked[0])],
    );
    let recorder = record_calls(&mut app, &env);
    app.refresh();
    let obs = linked[0].clone();
    (env, recorder, root, obs, app)
}

/// The dialog under test: Sync `obs` into `default`, or Close/Transfer `obs`
/// into `default`.
fn race_dialog(kind: &str, app: &App, obs: &Path) -> Mode {
    let targets = app.build_target_list("obs");
    let target = targets
        .iter()
        .position(|t| t.name == "default")
        .expect("default is a target");
    if kind == "sync" {
        return Mode::Sync(SyncDialog::new(
            "obs".into(),
            obs.to_path_buf(),
            targets,
            target,
            app.ctx.clone(),
            String::new(),
            "repo".into(),
        ));
    }
    Mode::Close(CloseDialog::new(
        "obs".into(),
        obs.to_path_buf(),
        vec![],
        vec![],
        if kind == "transfer" {
            DialogIntent::Transfer
        } else {
            DialogIntent::Close
        },
        targets,
        target,
        app.ctx.clone(),
        vec![],
        String::new(),
        "repo".into(),
    ))
}

/// The `util snapshot` calls a confirmation's freshness gate makes before
/// its job reaches the command layer: one per involved workspace.
const GATE_SNAPSHOTS: usize = 2;

/// Make the workspace `name` at `stale` stale from `editor`, while `stale`
/// itself runs no command: both write `f`, and `editor` restores its tree
/// into `name@`.
pub(super) fn make_stale(env: &TestEnv, stale: &Path, editor: &Path, name: &str) {
    std::fs::write(stale.join("f"), "v1\n").unwrap();
    env.jj(stale, &["status"]);
    std::fs::write(editor.join("f"), "v2\n").unwrap();
    env.jj(editor, &["status"]);
    env.jj(
        editor,
        &["restore", "--from", "@", "--into", &format!("{name}@"), "f"],
    );
}

/// The execution-time race for Sync, Close and Transfer: `default` goes
/// stale after the command layer's head validation and before
/// `prepare_execution_freshness` snapshots it. The snapshot refuses with the
/// typed error, `apply` still sees it typed, nothing is mutated, and the
/// alert shows with the repair text.
#[test]
fn default_going_stale_inside_the_execution_phase_shows_the_alert() {
    for kind in ["sync", "close", "transfer"] {
        let (env, recorder, root, obs, app) = recorded_repo(kind == "close");
        let mode = race_dialog(kind, &app, &obs);
        if let Mode::Close(dialog) = &mode {
            assert!(
                !matches!(
                    dialog.selected_op(),
                    None | Some(Operation::Detach | Operation::Abandon)
                ),
                "{kind}: the operation consumes `default`"
            );
        }
        recorder.pause_before(&["util", "snapshot"], GATE_SNAPSHOTS);
        let tui = press(Tui::starting_in(app, mode), KeyCode::Enter);
        recorder.wait_paused();
        let calls = recorder.calls();
        let held = calls.len() - 1;
        assert!(
            calls[held - 2]
                .windows(2)
                .any(|w| w == ["workspace", "list"]),
            "{kind}: the held snapshot follows the execution phase's own re-list: {calls:#?}"
        );
        make_stale(&env, &root, &obs, "default");
        recorder.release();
        let mut tui = await_job(tui);
        let after = &recorder.calls()[held + 1..];
        for mutation in [
            &["new"][..],
            &["abandon"],
            &["workspace", "forget"],
            &["rebase"],
        ] {
            assert!(
                !after
                    .iter()
                    .any(|c| c.windows(mutation.len()).any(|w| w == mutation)),
                "{kind}: nothing is mutated after the refusal: {after:#?}"
            );
        }
        assert!(
            registered_workspaces(&env, &obs).contains(&"obs".to_string()),
            "{kind}: obs is still registered"
        );
        assert_eq!(
            tui.app().typed_stale_refusals,
            1,
            "{kind}: the refusal reached apply still typed"
        );
        assert!(
            matches!(tui.mode(), Mode::StaleAlert),
            "{kind}: the alert shows, mode {:?}",
            std::mem::discriminant(tui.mode())
        );
        assert!(tui.app().stale, "{kind}: recorded");
        let rows = screen_rows(&mut tui, 120, 30);
        assert!(
            rows.iter().any(|row| row.contains("update-stale")),
            "{kind}: the repair text is drawn: {rows:#?}"
        );
    }
}

/// The refresh's live staleness probe.
const PROBE: &[&str] = &["status", "--no-pager", "--quiet"];

fn probes(calls: &[Vec<String>]) -> usize {
    calls
        .iter()
        .filter(|c| c.windows(PROBE.len()).any(|w| w == PROBE))
        .count()
}

fn runs(calls: &[Vec<String>], needle: &[&str]) -> bool {
    calls
        .iter()
        .any(|c| c.windows(needle.len()).any(|w| w == needle))
}

/// Press `code`, which starts an effect job, and let it settle. The log is
/// split where the job sent its output: the job's own calls, then the UI
/// thread's between the join and the first draw.
fn settle_split(
    tui: Tui,
    code: KeyCode,
    recorder: &JjRecorder,
) -> (Tui, Vec<Vec<String>>, Vec<Vec<String>>) {
    let start = recorder.calls().len();
    let (done, finished) = mpsc::channel();
    machine::scripted::notify_when_done(done);
    let tui = press(tui, code);
    assert!(tui.job_active(), "{code:?} starts a job");
    finished
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the job sends its output");
    let calls = recorder.calls();
    let job = calls[start..].to_vec();
    let mark = calls.len();
    let tui = await_job(tui);
    let ui = recorder.calls()[mark..].to_vec();
    (tui, job, ui)
}

fn notice_of(mode: &Mode) -> Vec<String> {
    match mode {
        Mode::Sync(dialog) => dialog.notice.clone(),
        Mode::Close(dialog) => dialog.notice.clone(),
        _ => panic!("a Sync or Close dialog"),
    }
}

/// An executed effect is followed by a refresh, whose probes run on the UI
/// thread after the join and before the first draw.
#[test]
fn an_executed_effect_is_followed_by_the_refresh() {
    let (_env, recorder, _root, obs, app) = recorded_repo(false);
    let mode = race_dialog("sync", &app, &obs);
    let (_tui, job, ui) = settle_split(Tui::starting_in(app, mode), KeyCode::Enter, &recorder);
    assert!(runs(&job, &["new"]), "the sync ran: {job:#?}");
    assert!(probes(&ui) > 0, "the refresh probed: {ui:#?}");
}

/// Changes the repository, or the `App`, after a dialog opened.
type Provoke = fn(&TestEnv, &Path, &Path, &mut App);

/// Each `RefreshDialog` cause refreshes and probes, shows its notice,
/// executes nothing, and needs a fresh confirm.
#[test]
fn each_refresh_dialog_cause_refreshes_and_waits_for_a_fresh_confirm() {
    let causes: [(&str, &str, Provoke); 3] = [
        ("sync", "a dialog-open block", |_, _, _, app| {
            app.block(DialogBlock::ProbeIncomplete);
        }),
        ("close", "the repository changed", |env, root, _, _| {
            env.jj(root, &["describe", "--message", "moved meanwhile"]);
        }),
        (
            "sync",
            "an equivalent plan with obs moved",
            |env, root, obs, _| {
                // The same plan at a new path: forgotten, re-added elsewhere, and
                // its original working-copy commit restored with `jj edit`.
                let head = env.jj(
                    root,
                    &[
                        "log",
                        "--no-graph",
                        "--revision",
                        "obs@",
                        "--template",
                        "commit_id",
                    ],
                );
                env.jj(root, &["workspace", "forget", "obs"]);
                let moved = obs.with_file_name("obs-moved");
                env.jj(
                    root,
                    &[
                        "workspace",
                        "add",
                        "--name",
                        "obs",
                        "--revision",
                        &head,
                        moved.to_str().unwrap(),
                    ],
                );
                env.jj(&moved, &["edit", &head]);
            },
        ),
    ];
    for (kind, cause, provoke) in causes {
        let (env, recorder, root, obs, mut app) = recorded_repo(kind == "close");
        let mode = race_dialog(kind, &app, &obs);
        provoke(&env, &root, &obs, &mut app);
        let (tui, job, ui) = settle_split(Tui::starting_in(app, mode), KeyCode::Enter, &recorder);
        for executed in [&["new"][..], &["workspace", "forget"], &["abandon"]] {
            assert!(!runs(&job, executed), "{cause}: nothing executed: {job:#?}");
        }
        assert!(probes(&ui) > 0, "{cause}: the refresh probed: {ui:#?}");
        let notice = notice_of(tui.mode());
        assert!(
            notice.iter().any(|n| n.contains("repo state changed")),
            "{cause}: {notice:?}"
        );
        // A fresh confirm is what proceeds.
        let (_tui, job, _) = settle_split(tui, KeyCode::Enter, &recorder);
        assert!(
            runs(&job, &["new"]) || runs(&job, &["workspace", "forget"]),
            "{cause}: the fresh confirm ran: {job:#?}"
        );
    }
}

/// A Create session over `default` and `obs` whose jj calls are recorded.
fn recorded_create(hook: bool) -> (TestEnv, JjRecorder, PathBuf, PathBuf, Tui) {
    let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
    let mut app = app_over(&root, vec![]);
    let recorder = record_calls(&mut app, &env);
    let (_store, app) = create_app(&env, app, hook, false);
    let obs = linked[0].clone();
    (env, recorder, root, obs, Tui::starting_in(app, Mode::List))
}

/// `n` and a name: Create, ready for its confirming key.
fn fill_create(tui: Tui, bookmark: &str) -> Tui {
    let mut tui = press(tui, KeyCode::Char('n'));
    assert!(matches!(tui.mode(), Mode::Create(_)), "`n` opens Create");
    for c in bookmark.chars() {
        tui = press(tui, KeyCode::Char(c));
    }
    tui
}

/// The update dialog for a stale `obs`, recorded, its diff not started.
fn recorded_update_dialog() -> (TestEnv, JjRecorder, Tui) {
    let (env, mut app, _target, effect) = stale_update_fixture(false, false);
    let recorder = record_calls(&mut app, &env);
    let PendingHandoff::UpdateWorkspaceStale { ws } = effect else {
        unreachable!("the obs fixture updates a workspace");
    };
    let update = UpdateStale {
        target: ws,
        progress: None,
        diff: None,
    };
    (
        env,
        recorder,
        Tui::starting_in(app, Mode::UpdateStale(update)),
    )
}

/// Outcomes that ask, stop or deliver run no refresh: nothing on the UI
/// thread probes between the join and the first draw.
#[test]
fn asks_stops_and_diff_outcomes_run_no_refresh() {
    // An approval ask.
    let (_env, recorder, _root, _obs, tui) = recorded_create(true);
    let (tui, _, ui) = settle_split(fill_create(tui, "feat"), KeyCode::Enter, &recorder);
    assert!(matches!(tui.mode(), Mode::ApproveHooks(_)));
    assert_eq!(probes(&ui), 0, "approval ask: {ui:#?}");

    // A stale stop: Create's own probe sees `default` stale.
    let (env, recorder, root, obs, tui) = recorded_create(false);
    let tui = fill_create(tui, "feat");
    make_stale(&env, &root, &obs, "default");
    let (tui, job, ui) = settle_split(tui, KeyCode::Enter, &recorder);
    assert!(matches!(tui.mode(), Mode::StaleAlert));
    assert!(!runs(&job, &["workspace", "add"]), "nothing was created");
    assert_eq!(probes(&ui), 0, "stale stop: {ui:#?}");

    // An undo/redo confirmation ask.
    let (_env, recorder, _root, _obs, mut app) = recorded_repo(false);
    app.action_history
        .record("one".to_string(), op_head_id('a'), op_head_id('b'));
    let (tui, _, ui) = settle_split(Tui::new(app), KeyCode::Char('Z'), &recorder);
    assert!(matches!(tui.mode(), Mode::UndoRedoConfirm { .. }));
    assert_eq!(probes(&ui), 0, "undo ask: {ui:#?}");

    // A `check_freshness` error: the Sync gate's snapshot of a stale `obs`.
    let (env, recorder, root, obs, app) = recorded_repo(false);
    let mode = race_dialog("sync", &app, &obs);
    make_stale(&env, &obs, &root, "obs");
    let (tui, _, ui) = settle_split(Tui::starting_in(app, mode), KeyCode::Enter, &recorder);
    assert!(
        notice_of(tui.mode())
            .iter()
            .any(|n| n.contains("obs is stale")),
        "{:?}",
        notice_of(tui.mode())
    );
    assert_eq!(probes(&ui), 0, "freshness error: {ui:#?}");

    // A diff delivery.
    let (_env, recorder, tui) = recorded_update_dialog();
    let (tui, release, _ended) = start_held_diff(tui);
    let mark = recorder.calls().len();
    release.send(()).unwrap();
    let tui = await_job(tui);
    assert!(matches!(tui.mode(), Mode::UpdateStale(u) if u.diff.is_some()));
    let ui = recorder.calls()[mark..].to_vec();
    assert_eq!(probes(&ui), 0, "diff delivery: {ui:#?}");

    // A discarded cancelled diff.
    let (_env, recorder, tui) = recorded_update_dialog();
    let (tui, _release, _ended) = start_held_diff(tui);
    let mark = recorder.calls().len();
    let tui = await_job(press(tui, KeyCode::Esc));
    assert!(matches!(tui.mode(), Mode::List));
    let ui = recorder.calls()[mark..].to_vec();
    assert_eq!(probes(&ui), 0, "cancelled diff: {ui:#?}");
}

/// While a diff runs with its `UpdateStale` dialog still open, `FocusGained`,
/// the periodic ticks and the op-graph debounce run no jj call. After the
/// join the deferred refresh runs once, at the next frame tick.
#[test]
fn a_running_diff_pauses_repository_io_until_its_join() {
    let (_env, recorder, tui) = recorded_update_dialog();
    let (tui, release, _ended) = start_held_diff(tui);
    let mark = recorder.calls().len();
    let mut tui = tui.handle_event(Event::FocusGained);
    for tick in [
        Tick::OpHeadsMoved,
        Tick::OpHeadsUnreadable,
        Tick::Staleness,
        Tick::Frame,
    ] {
        tui = tui.tick(tick);
    }
    assert!(
        matches!(tui.mode(), Mode::UpdateStale(_)),
        "the dialog stays"
    );
    assert!(tui.job_active());
    assert_eq!(
        recorder.calls()[mark..],
        [] as [Vec<String>; 0],
        "no call while the diff runs"
    );
    assert!(tui.app().refresh_due, "the focus refresh waits");

    release.send(()).unwrap();
    let tui = await_job(tui);
    assert_eq!(
        recorder.calls()[mark..],
        [] as [Vec<String>; 0],
        "joining runs none either"
    );
    let tui = tui.tick(Tick::Frame);
    let after = recorder.calls()[mark..].to_vec();
    assert!(probes(&after) > 0, "the deferred refresh ran: {after:#?}");
    assert!(!tui.app().refresh_due);
    let mark = recorder.calls().len();
    let _tui = tui.tick(Tick::Frame);
    assert_eq!(recorder.calls()[mark..], [] as [Vec<String>; 0], "once");
}

/// Press a confirming `code` with the job it starts held at its start gate:
/// the transition returns behind the overlay with no jj call made. The job
/// is then released and awaited.
fn confirm_runs_no_jj(tui: Tui, code: KeyCode, recorder: &JjRecorder, what: &str) -> Tui {
    let release = hold_next_job();
    let mark = recorder.calls().len();
    let tui = press(tui, code);
    assert!(
        running(&tui).is_some(),
        "{what}: the job runs behind the overlay"
    );
    assert_eq!(
        recorder.calls()[mark..],
        [] as [Vec<String>; 0],
        "{what}: the key ran no jj"
    );
    drop(release);
    await_job(tui)
}

/// Confirm keys decide nothing that needs jj: their checks run in the job.
#[test]
fn confirm_keys_run_no_jj() {
    for kind in ["sync", "close", "transfer"] {
        let (_env, recorder, _root, obs, app) = recorded_repo(kind == "close");
        let mode = race_dialog(kind, &app, &obs);
        confirm_runs_no_jj(Tui::starting_in(app, mode), KeyCode::Enter, &recorder, kind);
    }

    let (_env, recorder, _root, _obs, tui) = recorded_create(false);
    confirm_runs_no_jj(
        fill_create(tui, "feat"),
        KeyCode::Enter,
        &recorder,
        "create",
    );

    let (_env, recorder, _root, _obs, tui) = recorded_create(true);
    let tui = confirm_runs_no_jj(fill_create(tui, "feat"), KeyCode::Enter, &recorder, "ask");
    assert!(matches!(tui.mode(), Mode::ApproveHooks(_)));
    confirm_runs_no_jj(tui, KeyCode::Enter, &recorder, "approve");

    let (_env, recorder, _root, _obs, mut app) = recorded_repo(false);
    app.action_history
        .record("one".to_string(), op_head_id('a'), op_head_id('b'));
    let tui = confirm_runs_no_jj(Tui::new(app), KeyCode::Char('Z'), &recorder, "undo");
    assert!(matches!(tui.mode(), Mode::UndoRedoConfirm { .. }));
    confirm_runs_no_jj(tui, KeyCode::Enter, &recorder, "undo confirm");

    let (_env, recorder, _root, _obs, app) = recorded_repo(false);
    let tui = press(press(Tui::new(app), KeyCode::Char('o')), KeyCode::Char('R'));
    assert!(
        matches!(tui.mode(), Mode::OpRestore(_)),
        "`o`, `R` opens OpRestore"
    );
    confirm_runs_no_jj(tui, KeyCode::Enter, &recorder, "op restore");
}

/// Op-head markers in `root`'s repository.
fn op_head_markers(root: &Path) -> usize {
    std::fs::read_dir(root.join(".jj/repo/op_heads/heads"))
        .unwrap()
        .count()
}

/// Leave the repository with two op heads: an operation run at the
/// operation before the latest one.
fn diverge_op_heads(env: &TestEnv, root: &Path) {
    let before = env.jj(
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
    );
    let (one, two) = (
        format!("one-{}", &before[..12]),
        format!("two-{}", &before[..12]),
    );
    env.jj(root, &["bookmark", "create", &one, "--revision", "@"]);
    env.jj(
        root,
        &[
            &format!("--at-operation={before}"),
            "--ignore-working-copy",
            "bookmark",
            "create",
            &two,
            "--revision",
            "@",
        ],
    );
    assert_eq!(op_head_markers(root), 2, "the fixture must be divergent");
}

/// A diff save takes no baseline. With divergent op-head markers a
/// baseline read would ask jj to resolve them (`op log`); the save's own
/// calls include none. Every save kind runs `jj file list`, whose load
/// reconciles the markers, so the markers themselves cannot show this.
#[test]
fn a_diff_save_reads_no_baseline_with_divergent_markers() {
    let (env, mut app, target, effect) = stale_update_fixture(false, false);
    let recorder = record_calls(&mut app, &env);
    let PendingHandoff::UpdateWorkspaceStale { ws } = effect else {
        unreachable!("the obs fixture updates a workspace");
    };
    std::fs::write(target.join("rescued.txt"), "only on disk\n").unwrap();
    let commit_id = env.jj(
        &target,
        &[
            "log",
            "--no-graph",
            "--ignore-working-copy",
            "--revision",
            "@",
            "--template",
            "commit_id",
        ],
    );
    let root = app.ctx.root().to_path_buf();
    diverge_op_heads(&env, &root);
    let save = PendingHandoff::SaveDiff {
        ws,
        commit_id,
        kind: update_stale_dialog::DiffKind::DiskOnly,
        rel_path: "rescued.txt".to_string(),
    };
    let _out = effect::execute(save, &app.ctx);
    let calls = recorder.calls();
    assert!(
        runs(&calls, &["file", "list"]),
        "the save's own read: {calls:#?}"
    );
    assert!(
        !runs(&calls, &["op", "log"]),
        "no baseline read: {calls:#?}"
    );
    let saved = std::fs::read_dir(target.join(".ji/diffs"))
        .map(Iterator::count)
        .unwrap_or(0);
    assert_eq!(saved, 1, "the diff was saved");
}

/// A Close whose completion refresh finds `default` stale still shows its
/// remove-files prompt first; the alert follows once the prompt is answered
/// and the list is installed.
#[test]
fn a_close_completion_that_sees_default_stale_prompts_first() {
    let (env, root, linked) = jj_repo_with_workspaces(&["obs", "side"]);
    let (obs, side) = (linked[0].clone(), linked[1].clone());
    std::fs::write(obs.join("g"), "obs work\n").unwrap();
    env.jj(&obs, &["describe", "--message", "obs work"]);
    std::fs::create_dir_all(root.join(".ji")).unwrap();
    let mut app = app_over(
        &root,
        vec![
            ws_at("default", &root),
            ws_at("obs", &obs),
            ws_at("side", &side),
        ],
    );
    let _recorder = record_calls(&mut app, &env);
    app.refresh();
    let mode = race_dialog("close", &app, &obs);
    let Mode::Close(dialog) = &mode else {
        unreachable!("a Close dialog")
    };
    assert!(dialog.delete_files, "Close deletes the files by default");

    let (done, finished) = mpsc::channel();
    machine::scripted::notify_when_done(done);
    let tui = press(Tui::starting_in(app, mode), KeyCode::Enter);
    finished
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the close sends its output");
    make_stale(&env, &root, &side, "default");
    let tui = await_job(tui);
    assert!(
        matches!(tui.mode(), Mode::ConfirmRemoveFiles(_)),
        "the prompt comes first: {}",
        tui.app().status.plain_text()
    );
    assert!(
        tui.app().stale && tui.app().stale_alert_due,
        "observed and due"
    );

    let tui = await_job(press(tui, KeyCode::Char('n')));
    assert!(obs.exists(), "the files were kept");
    assert!(
        matches!(tui.mode(), Mode::StaleAlert),
        "the alert follows the list"
    );
}

/// The `workspace list` calls an approval's job makes before
/// `create::run`'s source re-check: the gate's revalidation and the
/// preflight's.
const LISTS_BEFORE_RUN: usize = 3;

/// The source replaced after persistence and before `create::run`: forgotten
/// and re-added at the same root. `run`'s re-check refuses before any
/// `workspace add`, and the approval stays persisted.
#[test]
fn a_source_replaced_after_persistence_is_refused_by_run() {
    let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
    let obs = linked[0].clone();
    let mut app = app_over(&root, vec![]);
    let recorder = record_calls(&mut app, &env);
    let (store, mut app) = create_app(&env, app, true, false);
    app.workspace_list.select_by_name("obs");
    let identity = app.approval_state.as_ref().unwrap().identity.clone();
    let tui = Tui::starting_in(app, Mode::List);
    let tui = await_job(press(fill_create(tui, "feat"), KeyCode::Enter));
    assert!(matches!(tui.mode(), Mode::ApproveHooks(_)));

    recorder.pause_before(&["workspace", "list"], LISTS_BEFORE_RUN);
    let armed = recorder.calls().len();
    let tui = press(tui, KeyCode::Enter);
    recorder.wait_paused();
    let calls = recorder.calls();
    let held = calls.len() - 1;
    assert_eq!(
        calls[..held]
            .iter()
            .rev()
            .take_while(|c| !c.windows(2).any(|w| w == ["workspace", "list"]))
            .filter(|c| c.windows(2).any(|w| w == ["util", "snapshot"]))
            .count(),
        2,
        "held after prepare's snapshots: {calls:#?}"
    );
    assert!(
        store_approves(&store, &identity),
        "persisted before the hold"
    );
    env.jj(&root, &["workspace", "forget", "obs"]);
    std::fs::remove_dir_all(&obs).unwrap();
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
    recorder.release();
    let tui = await_job(tui);

    let after = recorder.calls()[armed..].to_vec();
    assert!(
        !runs(&after, &["workspace", "add"]),
        "nothing was created: {after:#?}"
    );
    assert!(!registered_workspaces(&env, &root).contains(&"feat".to_string()));
    let status = tui.app().status.plain_text();
    assert!(
        status.contains("replaced since the Create dialog opened"),
        "{status}"
    );
}

/// Confirmations that read op heads leave a divergent set to their job: at
/// the key both markers are still there and no jj call has run. Covers the
/// op-log restore, an undo request and its confirmation.
#[test]
fn confirmations_leave_divergent_markers_to_their_job() {
    use super::scenario::Scenario;
    let confirm = |s: &mut Scenario, code: KeyCode, what: &str| {
        let root = s.root("default").to_path_buf();
        diverge_op_heads(&s.env, &root);
        let release = hold_next_job();
        let mark = s.recorder.calls().len();
        s.press(code);
        assert!(running(s.tui()).is_some(), "{what}: behind the overlay");
        assert_eq!(op_head_markers(&root), 2, "{what}: both markers remain");
        assert_eq!(
            s.recorder.calls()[mark..],
            [] as [Vec<String>; 0],
            "{what}: the key resolved nothing"
        );
        drop(release);
        s.wait_worker();
    };

    let mut s = Scenario::with(&[]).start();
    s.press(KeyCode::Char('o')).press(KeyCode::Char('R'));
    confirm(&mut s, KeyCode::Enter, "op restore");

    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'))
        .press(KeyCode::Enter)
        .wait_worker();
    confirm(&mut s, KeyCode::Char('Z'), "undo request");
    if matches!(s.mode(), Mode::UndoRedoConfirm { .. }) {
        confirm(&mut s, KeyCode::Enter, "undo confirmation");
    }
}

/// An `Unknown` probe proves nothing: a stale `default` stays recorded when
/// its probe fails for another reason.
#[test]
fn an_unknown_probe_leaves_the_stale_flags_set() {
    use super::scenario::Scenario;
    let mut s = Scenario::with(&["obs"]).default_stale().start();
    assert!(s.app().stale);
    // Valid TOML that jj rejects: every jj command now fails, staleness unsaid.
    s.env.add_config("[ui]\ncolor = 42\n");
    s.event(Event::FocusGained).tick(Tick::Frame);
    assert!(s.app().stale, "an Unknown probe changes nothing");
}
