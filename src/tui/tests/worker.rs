//! Loop and worker behaviour seen from the keys: what a running job does to
//! input, and how the stale gate treats each confirmation.

use super::scenario::Scenario;
use super::*;
use machine::StepKind;

/// Keys typed at the overlay are dropped, `q`, `y` and Ctrl-C included, and
/// focus is still noted. ji keeps running until a fresh `q`.
#[test]
fn keys_typed_while_working_are_dropped_and_a_fresh_q_quits() {
    let mut s = Scenario::with(&["obs"])
        .ahead("obs")
        .selecting("obs")
        .start();
    s.press(KeyCode::Char('x'));
    let release = hold_next_job();
    s.press(KeyCode::Enter);
    assert_eq!(running(s.tui()), Some("Closing workspace"));
    s.press(KeyCode::Char('q'))
        .press(KeyCode::Char('y'))
        .press_key(crossterm::event::KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ))
        .event(Event::FocusLost);
    assert!(s.app().action.is_none(), "`q` was dropped");
    assert!(!s.app().terminal_focused, "focus is noted");
    assert_eq!(running(s.tui()), Some("Closing workspace"), "still working");
    drop(release);
    s.wait_worker();
    assert!(
        matches!(s.mode(), Mode::ConfirmRemoveFiles(_)),
        "the dropped `y` did not answer the prompt"
    );
    assert!(s.root("obs").exists());
    s.press(KeyCode::Char('n')).wait_worker();
    assert!(s.app().action.is_none(), "still running");
    s.press(KeyCode::Char('q'));
    assert!(s.app().should_quit(), "a fresh `q` quits");
}

/// Make `default` stale from `obs` and let the session observe it through
/// a focus refresh, which never preempts the open dialog.
fn observe_default_stale(s: &mut Scenario) {
    let (root, obs) = (s.root("default").to_path_buf(), s.root("obs").to_path_buf());
    std::fs::write(root.join("f"), "v1\n").unwrap();
    s.env.jj(&root, &["status"]);
    std::fs::write(obs.join("f"), "v2\n").unwrap();
    s.env.jj(&obs, &["status"]);
    s.env
        .jj(&obs, &["restore", "--from", "@", "--into", "default@", "f"]);
    s.event(Event::FocusGained).tick(Tick::Frame);
    assert!(s.app().stale, "observed");
}

fn assert_nothing_ran(s: &Scenario, mark: usize, what: &str) {
    assert!(matches!(s.mode(), Mode::StaleAlert), "{what}: the alert");
    assert!(
        !s.tui().job_active() && s.tui().pending().is_none(),
        "{what}: queued nothing"
    );
    let calls = &s.recorder.calls()[mark..];
    for mutation in [&["new"][..], &["workspace", "forget"], &["op", "restore"]] {
        assert!(
            !calls
                .iter()
                .any(|c| c.windows(mutation.len()).any(|w| w == mutation)),
            "{what}: nothing ran: {calls:#?}"
        );
    }
}

/// While `default` is stale, each gated intent shows the alert and queues
/// nothing; each exempt one proceeds.
#[test]
fn the_stale_gate_holds_mutations_and_lets_repairs_through() {
    // Opening a mutating dialog is gated.
    for open in ['n', 's', 'x', 't', 'b', 'v'] {
        let mut s = Scenario::with(&["obs"])
            .ahead("obs")
            .selecting("obs")
            .default_stale()
            .start();
        let mark = s.recorder.calls().len();
        s.press(KeyCode::Char(open));
        assert_nothing_ran(&s, mark, &format!("`{open}`"));
    }

    // Confirmations made while stale: undo, an op-log restore, and the
    // dialogs that were opened fresh and saw staleness while open.
    let direct: [(&str, &[KeyCode]); 2] = [
        ("undo", &[KeyCode::Char('Z')]),
        (
            "op restore",
            &[KeyCode::Char('o'), KeyCode::Char('R'), KeyCode::Enter],
        ),
    ];
    for (what, keys) in direct {
        let mut s = Scenario::with(&["obs"])
            .default_stale()
            .configure(|app| {
                app.action_history
                    .record("one".to_string(), op_head_id('a'), op_head_id('b'));
            })
            .start();
        let mark = s.recorder.calls().len();
        for key in keys {
            s.press(*key);
        }
        assert_eq!(s.last_step(), Some(StepKind::StaleGated), "{what}");
        assert_nothing_ran(&s, mark, what);
    }
    for open in ['s', 'x', 't'] {
        let mut s = Scenario::with(&["obs"])
            .ahead("obs")
            .selecting("obs")
            .start();
        s.press(KeyCode::Char(open));
        assert!(
            matches!(s.mode(), Mode::Sync(_) | Mode::Close(_)),
            "`{open}`"
        );
        observe_default_stale(&mut s);
        assert!(
            matches!(s.mode(), Mode::Sync(_) | Mode::Close(_)),
            "the dialog stays"
        );
        let mark = s.recorder.calls().len();
        s.press(KeyCode::Enter);
        assert_eq!(s.last_step(), Some(StepKind::StaleGated), "`{open}` Enter");
        assert_nothing_ran(&s, mark, &format!("`{open}` Enter"));
    }

    // Exempt: Copy, Forget, and the stale alert's own repair.
    let mut s = Scenario::with(&["obs"])
        .selecting("obs")
        .default_stale()
        .start();
    s.press(KeyCode::Char('c')).press(KeyCode::Enter);
    assert_eq!(s.last_step(), Some(StepKind::Report), "copy");
    assert_eq!(s.copied().len(), 1);
    let mut s = Scenario::with(&["obs"]).default_stale().start_in(|app| {
        let obs = app
            .workspace_list
            .workspaces()
            .iter()
            .find(|w| w.name == "obs")
            .unwrap()
            .path
            .clone();
        Mode::ConfirmForget(PendingForget {
            name: "obs".to_string(),
            path: obs,
            reason: "its .jj is gone".to_string(),
        })
    });
    s.press(KeyCode::Char('y'));
    assert_eq!(s.last_step(), Some(StepKind::Run), "forget");
    s.wait_worker();
    let mut s = Scenario::with(&["obs"])
        .default_stale()
        .start_in(|_| Mode::StaleAlert);
    s.press(KeyCode::Char('r'));
    assert_eq!(s.last_step(), Some(StepKind::Run), "resolve");
    s.wait_worker();
    assert!(
        !s.app().stale && !s.app().stale_alert_due,
        "`r` clears both"
    );
}

/// A job that cannot start is refused visibly, and nothing waits behind it.
#[test]
fn a_job_that_cannot_start_is_refused_visibly() {
    // An effect.
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'));
    machine::scripted::fail_next_spawn();
    s.press(KeyCode::Enter);
    assert!(!s.tui().job_active() && s.tui().pending().is_none());
    assert!(matches!(s.mode(), Mode::List));
    assert!(
        s.shows("Syncing workspaces: could not start: zzspawn refused"),
        "{:#?}",
        s.screen()
    );

    // The diff: the dialog stays.
    let mut s = stale_obs_scenario();
    s.press(KeyCode::Char('u'));
    machine::scripted::fail_next_spawn();
    s.press(KeyCode::Char('d'));
    assert!(!s.tui().job_active());
    assert!(matches!(s.mode(), Mode::UpdateStale(u) if u.progress.is_none()));
    assert!(
        s.shows("could not start the diff: zzspawn refused"),
        "{:#?}",
        s.screen()
    );

    // The repair queued behind a cancelled diff: settled after the join.
    let mut s = stale_obs_scenario();
    s.press(KeyCode::Char('u'));
    let (_release, held) = mpsc::channel();
    machine::scripted::next_diff(held_diff(held, Arc::new(AtomicBool::new(false))));
    s.press(KeyCode::Char('d')).press(KeyCode::Char('y'));
    assert!(s.tui().pending().is_some(), "the repair waits for the join");
    machine::scripted::fail_next_spawn();
    s.wait_worker();
    assert!(!s.tui().job_active() && s.tui().pending().is_none());
    assert!(matches!(s.mode(), Mode::List));
    assert!(s.app().workspace_list.is_stale("obs"), "nothing ran");
    assert!(
        s.shows("Updating stale workspace: could not start: zzspawn refused"),
        "{:#?}",
        s.screen()
    );
}

/// A session with `obs` stale, marked by the poll.
fn stale_obs_scenario() -> Scenario {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    let (obs, root) = (s.root("obs").to_path_buf(), s.root("default").to_path_buf());
    std::fs::write(obs.join("f"), "v1\n").unwrap();
    s.env.jj(&obs, &["status"]);
    std::fs::write(root.join("f"), "v2\n").unwrap();
    s.env.jj(&root, &["status"]);
    s.env
        .jj(&root, &["restore", "--from", "@", "--into", "obs@", "f"]);
    s.tick(Tick::OpHeadsMoved);
    s
}

/// A job whose thread ends without a result is recovered like a panic: the
/// list, a refresh, and a notice.
#[test]
fn a_job_that_ends_without_a_result_is_recovered() {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'));
    machine::scripted::gate_next_job(machine::scripted::Gate::Vanish);
    s.press(KeyCode::Enter).wait_worker();
    assert!(matches!(s.mode(), Mode::List));
    assert!(
        s.shows("the operation stopped without a result"),
        "{:#?}",
        s.screen()
    );
    assert_eq!(s.app().status.marker_level(), Some(StatusLevel::Error));
    assert_eq!(s.recorder.calls_with(&["new"]), Vec::<Vec<String>>::new());
}

/// A worker panic is still reported at the first draw when the recovery's
/// refresh cannot read the op head.
#[test]
fn a_worker_panic_is_reported_when_the_recovery_refresh_fails() {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    let root = s.root("default").to_path_buf();
    s.press(KeyCode::Char('s'));
    machine::scripted::gate_next_job(machine::scripted::Gate::Panic("zzworker exploded"));
    s.press(KeyCode::Enter);
    // The job has panicked, or will; its recovery runs at the next poll.
    let saved = make_op_head_unreadable(&root);
    s.wait_worker();
    let shown = s.shows("zzworker exploded");
    let screen = s.screen();
    restore_op_heads(&root, &saved);
    assert!(shown, "{screen:#?}");
    assert!(matches!(s.mode(), Mode::List));
}

/// Configure jj's editors for a split run without a terminal: the diff
/// editor exits with `status`, the description editor keeps jj's text.
fn split_editors(s: &Scenario, status: u8) {
    s.env.add_config(&format!(
        "[ui]\ndiff-editor = [\"/bin/sh\", \"-c\", \"exit {status}\", \"sh\", \"$left\", \"$right\"]\neditor = \"true\"\n"
    ));
}

/// `default` with two new files, so its revision has something to split.
fn splittable() -> Scenario {
    let mut s = Scenario::with(&[]).start();
    let root = s.root("default").to_path_buf();
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    std::fs::write(root.join("b.txt"), "b\n").unwrap();
    s.env.jj(&root, &["status"]);
    s.tick(Tick::OpHeadsMoved);
    s
}

fn revision_count(s: &Scenario) -> usize {
    s.env
        .jj(
            s.root("default"),
            &[
                "log",
                "--no-graph",
                "--revision",
                "::@ ~ root()",
                "--template",
                "\"x\"",
            ],
        )
        .len()
}

/// The Split route through the loop: the key commits it, the loop hands the
/// terminal over, re-enters, settles the outcome, drains what was typed
/// meanwhile, and draws before reading again.
#[test]
fn a_split_runs_through_the_loops_handoff() {
    let mut s = splittable();
    split_editors(&s, 0);
    let before = revision_count(&s);
    let tui = s.take_tui();
    let log = Log::default();
    let mut terminal = LoggedTerminal::new(&log);
    let exit = run_scripted(
        tui,
        &mut terminal,
        vec![
            LoopStep::Event(Event::Key(key(KeyCode::Char('v')))),
            LoopStep::Event(Event::Key(key(KeyCode::Enter))),
            // Typed during the handoff: drained at re-entry. The `Do` marks
            // the end of what was queued then.
            LoopStep::Event(Event::Key(key(KeyCode::Char('x')))),
            LoopStep::Do(Box::new(|| {})),
            LoopStep::Event(Event::Key(key(KeyCode::Char('q')))),
        ],
        &log,
    )
    .unwrap();
    assert!(matches!(exit.action, Some(Action::Quit)));
    assert_eq!(revision_count(&s), before + 1, "the split ran");
    let log = log.borrow();
    let enter = position(&log, "read Enter", 0);
    let leave = position(&log, "leave", enter);
    let resume = position(&log, "resume", leave);
    let drained = position(&log, "read Char('x')", resume);
    let drawn = position(&log, "draw List", drained);
    let read = position(&log, "read Char('q')", drawn);
    assert!(enter < leave && drained < drawn && drawn < read, "{log:?}");
}

/// A bookmark named like a revision id could capture the split's operand, so
/// the split is refused while the terminal is still ji's: neither the handoff
/// nor an editor runs.
#[test]
fn split_refuses_an_id_named_bookmark_before_leaving_the_terminal() {
    let mut s = splittable();
    let ran = s.env.path().join("editor-ran");
    s.env.add_config(&format!(
        "[ui]\ndiff-editor = [\"/bin/sh\", \"-c\", \"touch '{0}'\"]\neditor = [\"/usr/bin/touch\", \"{0}\"]\n",
        ran.display()
    ));
    let root = s.root("default").to_path_buf();
    s.env.jj(
        &root,
        &["bookmark", "create", "--revision", "@", &"k".repeat(32)],
    );
    s.tick(Tick::OpHeadsMoved);
    let before = revision_count(&s);
    let tui = s.take_tui();
    let log = Log::default();
    let mut terminal = LoggedTerminal::new(&log);
    let steps = vec![
        LoopStep::Event(Event::Key(key(KeyCode::Char('v')))),
        LoopStep::Event(Event::Key(key(KeyCode::Enter))),
        LoopStep::Do(Box::new(|| {})),
        LoopStep::Event(Event::Key(key(KeyCode::Char('q')))),
    ];
    let exit = run_scripted(tui, &mut terminal, steps, &log).unwrap();
    assert!(matches!(exit.action, Some(Action::Quit)));
    assert_eq!(revision_count(&s), before, "nothing was split");
    assert!(!ran.exists(), "no editor ran");
    let buffer = terminal.inner.backend().buffer();
    let status: String = buffer
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(
        status.contains("split: refusing to mutate"),
        "the refusal is reported: {status}"
    );
    let log = log.borrow();
    assert!(
        !log.iter()
            .any(|entry| entry == "leave" || entry == "resume"),
        "the terminal is never handed over: {log:?}"
    );
}

/// A split that fails is reported, and the session goes on from the list.
#[test]
fn a_failed_split_is_reported_and_recovers_to_the_list() {
    let mut s = splittable();
    split_editors(&s, 1);
    let before = revision_count(&s);
    let tui = s.take_tui();
    let log = Log::default();
    let mut terminal = LoggedTerminal::new(&log);
    let steps = vec![
        LoopStep::Event(Event::Key(key(KeyCode::Char('v')))),
        LoopStep::Event(Event::Key(key(KeyCode::Enter))),
        LoopStep::Do(Box::new(|| {})),
        LoopStep::Event(Event::Key(key(KeyCode::Char('q')))),
    ];
    let exit = run_scripted(tui, &mut terminal, steps, &log).unwrap();
    assert!(matches!(exit.action, Some(Action::Quit)));
    assert_eq!(revision_count(&s), before, "nothing was split");
    let buffer = terminal.inner.backend().buffer();
    let rows: Vec<String> = buffer
        .content()
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(ratatui::buffer::Cell::symbol).collect())
        .collect();
    let status = rows.join("\n");
    assert!(status.contains("Workspaces"), "the list is drawn: {status}");
    assert!(
        status.contains("split: "),
        "the failure is reported: {status}"
    );
    let log = log.borrow();
    let resume = position(&log, "resume", 0);
    position(&log, "draw List", resume);
}

/// A typed refusal for `default` at a gate: Sync or Close opened fresh,
/// `default` made stale with no tick in between, then confirmed. The gate's
/// snapshot refuses with the typed error, the alert shows with the repair
/// text, and nothing is queued.
#[test]
fn a_stale_default_refused_at_the_gate_shows_the_alert() {
    for open in ['s', 'x'] {
        let mut s = Scenario::with(&["obs"])
            .ahead("obs")
            .selecting("obs")
            .start();
        s.press(KeyCode::Char(open));
        let (root, obs) = (s.root("default").to_path_buf(), s.root("obs").to_path_buf());
        std::fs::write(root.join("f"), "v1\n").unwrap();
        s.env.jj(&root, &["status"]);
        std::fs::write(obs.join("f"), "v2\n").unwrap();
        s.env.jj(&obs, &["status"]);
        s.env
            .jj(&obs, &["restore", "--from", "@", "--into", "default@", "f"]);
        s.press(KeyCode::Enter).wait_worker();
        assert_eq!(s.app().typed_stale_refusals, 1, "`{open}`: typed");
        assert!(matches!(s.mode(), Mode::StaleAlert), "`{open}`");
        assert!(s.tui().pending().is_none() && !s.tui().job_active());
        assert!(s.shows("update-stale"), "`{open}`: {:#?}", s.screen());
    }
}

/// Closing the current workspace: the `cd` out of it is the session's exit,
/// and it waits for the removal job behind the prompt. The loop draws the
/// overlay, joins the job, and only then leaves.
#[test]
fn a_close_cd_waits_for_the_removal_job() {
    let (_env, _root, dir, tui) = removal_prompt_closing(true);
    let log = Log::default();
    let mut terminal = LoggedTerminal::new(&log);
    let release = hold_next_job();
    let observed = dir.clone();
    let steps = vec![
        LoopStep::Event(Event::Key(key(KeyCode::Char('y')))),
        LoopStep::Do(Box::new(move || {
            assert!(observed.exists(), "held: nothing removed yet");
            drop(release);
        })),
    ];
    let exit = run_scripted(tui, &mut terminal, steps, &log).expect("the loop exits");
    assert!(matches!(exit.action, Some(Action::CloseCd { .. })));
    assert_eq!(exit.errors, Vec::<String>::new());
    assert!(!dir.exists(), "the removal ran before the exit");
    let log = log.borrow();
    let read = position(&log, "read Char('y')", 0);
    let working = position(&log, "draw Working(Removing workspace files)", read);
    position(&log, "do", working);
}

/// Forget `obs`, re-add it in the same directory under the same name, and
/// restore its original working-copy change with `jj edit`: only the new
/// `.jj` tells the two apart.
fn replace_obs_keeping_its_change(s: &Scenario) {
    let (root, obs) = (s.root("default").to_path_buf(), s.root("obs").to_path_buf());
    let commit = s.env.jj(
        &root,
        &[
            "log",
            "--no-graph",
            "--revision",
            "obs@",
            "--template",
            "commit_id",
        ],
    );
    s.env.jj(&root, &["workspace", "forget", "obs"]);
    // Emptied, not removed: the root keeps its identity.
    for entry in std::fs::read_dir(&obs).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }
    s.env.jj(
        &root,
        &[
            "workspace",
            "add",
            "--name",
            "obs",
            "--revision",
            &commit,
            obs.to_str().unwrap(),
        ],
    );
    s.env.jj(&obs, &["edit", &commit]);
    assert_eq!(
        s.env.jj(
            &root,
            &[
                "log",
                "--no-graph",
                "--revision",
                "obs@",
                "--template",
                "commit_id"
            ],
        ),
        commit,
        "the change is the original one"
    );
}

/// Create's source is captured when the dialog opens. Replaced as above it
/// is refused three ways: with no poll in between, while the approval modal
/// is open, and between the confirmation and the job's validation. Nothing
/// is created and no approval is persisted.
#[test]
fn a_create_source_replaced_with_its_change_restored_is_refused() {
    let refused = |s: &mut Scenario, what: &str| {
        assert!(matches!(s.mode(), Mode::List), "{what}");
        assert!(
            !s.registered().contains(&"feat".to_string()),
            "{what}: created"
        );
        assert_eq!(
            s.recorder.calls_with(&["workspace", "add"]),
            Vec::<Vec<String>>::new(),
            "{what}: no add"
        );
        assert!(
            s.app().status.plain_text().contains("obs"),
            "{what}: {}",
            s.app().status.plain_text()
        );
        assert_eq!(
            s.app().status.marker_level(),
            Some(StatusLevel::Error),
            "{what}"
        );
    };

    let mut s = Scenario::with(&["obs"])
        .ahead("obs")
        .selecting("obs")
        .start();
    s.press(KeyCode::Char('n')).type_text("feat");
    replace_obs_keeping_its_change(&s);
    s.press(KeyCode::Enter).wait_worker();
    refused(&mut s, "no poll");

    let mut s = Scenario::with(&["obs"])
        .ahead("obs")
        .selecting("obs")
        .with_hooks(&[("probe", "true")])
        .start();
    s.press(KeyCode::Char('n'))
        .type_text("feat")
        .press(KeyCode::Enter);
    s.wait_worker();
    assert!(matches!(s.mode(), Mode::ApproveHooks(_)));
    replace_obs_keeping_its_change(&s);
    s.press(KeyCode::Enter).wait_worker();
    refused(&mut s, "under the modal");
    let identity = s.app().approval_state.as_ref().unwrap().identity.clone();
    assert!(!store_approves(&s.store, &identity), "nothing persisted");

    let mut s = Scenario::with(&["obs"])
        .ahead("obs")
        .selecting("obs")
        .start();
    s.press(KeyCode::Char('n')).type_text("feat");
    let release = hold_next_job();
    s.press(KeyCode::Enter);
    replace_obs_keeping_its_change(&s);
    drop(release);
    s.wait_worker();
    refused(&mut s, "held");
}

/// `n`, a name, `Enter`, and the job.
fn create(s: &mut Scenario, name: &str) {
    s.press(KeyCode::Char('n'))
        .type_text(name)
        .press(KeyCode::Enter);
    s.wait_worker();
}

/// A store that cannot be read refuses; once repaired, the next Create in
/// the same session decides from the repaired store.
#[test]
fn an_unreadable_store_recovers_in_the_same_session() {
    let mut s = Scenario::with(&[]).with_hooks(&[("probe", "true")]).start();
    std::fs::write(&s.store, "not = [valid").unwrap();
    create(&mut s, "feat");
    assert!(matches!(s.mode(), Mode::List), "refused, no modal");
    assert_eq!(s.app().status.marker_level(), Some(StatusLevel::Error));
    assert!(!s.registered().contains(&"feat".to_string()));

    std::fs::remove_file(&s.store).unwrap();
    create(&mut s, "feat");
    assert!(
        matches!(s.mode(), Mode::ApproveHooks(_)),
        "decided from the repaired store"
    );
    s.press(KeyCode::Enter).wait_worker();
    assert!(s.registered().contains(&"feat".to_string()));
}

/// The store's directory made read-only: the store reads, but cannot be
/// written.
struct ReadOnlyStore(PathBuf);

impl Drop for ReadOnlyStore {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// A persistence failure is reported and creation proceeds; nothing is
/// remembered, so the next Create asks again.
#[test]
fn a_persistence_failure_is_reported_and_creation_proceeds() {
    use std::os::unix::fs::PermissionsExt as _;
    let mut s = Scenario::with(&[])
        .with_hooks(&[("probe", "true")])
        .configure(|app| {
            let state = app.approval_state.as_mut().unwrap();
            let dir = state.store.parent().unwrap().join("store");
            std::fs::create_dir_all(&dir).unwrap();
            state.store = dir.join("approvals.toml");
        })
        .start();
    let store = s.app().approval_state.as_ref().unwrap().store.clone();
    let dir = store.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let _guard = ReadOnlyStore(dir);
    create(&mut s, "feat");
    assert!(matches!(s.mode(), Mode::ApproveHooks(_)));
    s.press(KeyCode::Enter).wait_worker();
    assert!(
        s.registered().contains(&"feat".to_string()),
        "created anyway"
    );
    assert_eq!(
        s.app().status.marker_level(),
        Some(StatusLevel::Warning),
        "{}",
        s.app().status.plain_text()
    );
    assert!(!store.exists(), "nothing written");
    create(&mut s, "second");
    assert!(matches!(s.mode(), Mode::ApproveHooks(_)), "asked again");
}

/// A creation that fails after its approval was persisted does not ask
/// again at the next creation. The failure: the destination is filled while
/// `workspace add` is held.
#[test]
fn an_approval_persisted_before_a_failed_creation_is_remembered() {
    let mut s = Scenario::with(&[]).with_hooks(&[("probe", "true")]).start();
    create(&mut s, "feat");
    assert!(matches!(s.mode(), Mode::ApproveHooks(_)));
    s.recorder.pause_before(&["workspace", "add"], 0);
    s.press(KeyCode::Enter);
    s.recorder.wait_paused();
    let destination = s.env.path().join("feat");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(destination.join("squatter"), "here first\n").unwrap();
    s.recorder.release();
    s.wait_worker();
    assert!(
        !s.registered().contains(&"feat".to_string()),
        "the creation failed"
    );
    assert_eq!(
        s.app().status.marker_level(),
        Some(StatusLevel::Error),
        "{}",
        s.app().status.plain_text()
    );
    let identity = s.app().approval_state.as_ref().unwrap().identity.clone();
    assert!(
        store_approves(&s.store, &identity),
        "persisted before the failure"
    );
    // The squatted destination is the form's to fix: it comes back, and a
    // new bookmark (so a new destination) creates without asking again.
    assert!(matches!(s.mode(), Mode::Create(_)), "the form is kept");
    s.press_key(ctrl_u())
        .type_text("second")
        .press(KeyCode::Enter);
    s.wait_worker();
    assert!(matches!(s.mode(), Mode::List), "not asked again");
    assert!(s.registered().contains(&"second".to_string()));
}

/// Copy and Bookmarks carry their own subject: `obs` forgotten under the
/// open dialog, and the list rebuilt so the selection moves, they still act
/// on what they opened on.
#[test]
fn copy_and_bookmarks_keep_their_subject_after_a_forget() {
    let forget_obs = |s: &mut Scenario| {
        let root = s.root("default").to_path_buf();
        s.env.jj(&root, &["workspace", "forget", "obs"]);
        s.tick(Tick::OpHeadsMoved);
        assert_ne!(selected_name(s.tui()), "obs", "the selection moved");
    };

    let change = |s: &Scenario| {
        s.env.jj(
            s.root("default"),
            &[
                "log",
                "--no-graph",
                "--revision",
                "obs@",
                "--template",
                "change_id",
            ],
        )
    };
    let mut s = Scenario::with(&["obs"])
        .ahead("obs")
        .selecting("obs")
        .start();
    let obs = change(&s);
    s.press(KeyCode::Char('c'));
    forget_obs(&mut s);
    assert!(matches!(s.mode(), Mode::Copy(_)), "the dialog stays");
    s.press(KeyCode::Enter);
    assert_eq!(s.copied(), vec![obs], "obs's change id");

    let mut s = Scenario::with(&["obs"])
        .ahead("obs")
        .selecting("obs")
        .start();
    let head = change(&s);
    s.press(KeyCode::Char('b'))
        .press(KeyCode::Char('n'))
        .type_text("zzkept");
    forget_obs(&mut s);
    s.press(KeyCode::Enter).wait_worker();
    let at = s.env.jj(
        s.root("default"),
        &[
            "log",
            "--no-graph",
            "--revision",
            &head,
            "--template",
            "bookmarks",
        ],
    );
    assert!(
        at.contains("zzkept"),
        "the bookmark went on obs's change: {at}"
    );
}

fn op_count(s: &Scenario) -> usize {
    s.env
        .jj(
            s.root("default"),
            &["op", "log", "--no-graph", "--template", "id ++ \"\\n\""],
        )
        .lines()
        .count()
}

/// The undo question is asked at head B; another operation then makes C.
/// Confirming authorizes against what the confirmation itself observed, so
/// it restores exactly once instead of asking again.
#[test]
fn an_undo_confirmation_authorizes_at_its_own_head() {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'))
        .press(KeyCode::Enter)
        .wait_worker();
    let root = s.root("default").to_path_buf();
    s.env.jj(&root, &["describe", "--message", "external B"]);
    s.press(KeyCode::Char('Z')).wait_worker();
    assert!(matches!(s.mode(), Mode::UndoRedoConfirm { is_redo: false }));
    s.env.jj(&root, &["describe", "--message", "external C"]);
    let before = op_count(&s);
    s.press(KeyCode::Enter).wait_worker();
    assert!(
        !matches!(s.mode(), Mode::UndoRedoConfirm { .. }),
        "not asked again: {}",
        s.app().status.plain_text()
    );
    assert_eq!(op_count(&s), before + 1, "exactly one restore");
}

/// A cancelled diff whose result, a failure, was already queued when `y`
/// was handled: no attachment, no failure notice, and the queued repair runs
/// exactly once after the join.
#[test]
fn a_failed_diff_queued_before_y_is_discarded_and_the_repair_runs_once() {
    let mut s = stale_obs_scenario();
    s.press(KeyCode::Char('u'));
    let sent = Arc::new(AtomicBool::new(false));
    let flag = sent.clone();
    machine::scripted::next_diff(Box::new(move |tx, _cancel| {
        let _ = tx.send(jujutsu::StaleDiffMsg::Done(Err(anyhow::anyhow!(
            "zzdiff failed"
        ))));
        flag.store(true, Ordering::SeqCst);
    }));
    s.press(KeyCode::Char('d'));
    while !sent.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let mark = s.recorder.calls().len();
    s.press(KeyCode::Char('y'));
    s.wait_worker();
    assert!(matches!(s.mode(), Mode::List));
    assert!(
        !s.app().status.plain_text().contains("zzdiff failed"),
        "{}",
        s.app().status.plain_text()
    );
    assert!(!s.app().workspace_list.is_stale("obs"), "the repair ran");
    let repairs = s.recorder.calls()[mark..]
        .iter()
        .filter(|c| c.windows(2).any(|w| w == ["workspace", "update-stale"]))
        .count();
    assert_eq!(repairs, 1, "exactly once");
}

/// The head moves after the confirm key, while the job waits at its start
/// gate: the op-log restore refuses and the undo asks again. Nothing is
/// restored either way.
#[test]
fn a_head_moved_after_the_confirm_key_restores_nothing() {
    let description = |s: &Scenario| {
        s.env.jj(
            s.root("default"),
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                "description",
            ],
        )
    };

    let mut s = Scenario::with(&[]).start();
    let root = s.root("default").to_path_buf();
    s.env
        .jj(&root, &["describe", "--message", "to restore over"]);
    s.tick(Tick::OpHeadsMoved);
    s.press(KeyCode::Char('o'))
        .press(KeyCode::Down)
        .press(KeyCode::Char('R'));
    let release = hold_next_job();
    s.press(KeyCode::Enter);
    s.env
        .jj(&root, &["describe", "--message", "moved meanwhile"]);
    drop(release);
    s.wait_worker();
    assert_eq!(
        description(&s).trim(),
        "moved meanwhile",
        "nothing restored"
    );
    assert!(
        s.app()
            .status
            .plain_text()
            .contains("select and confirm again"),
        "{}",
        s.app().status.plain_text()
    );

    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'))
        .press(KeyCode::Enter)
        .wait_worker();
    let root = s.root("default").to_path_buf();
    s.env.jj(&root, &["describe", "--message", "external"]);
    s.press(KeyCode::Char('Z')).wait_worker();
    assert!(matches!(s.mode(), Mode::UndoRedoConfirm { .. }));
    let release = hold_next_job();
    s.press(KeyCode::Enter);
    s.env
        .jj(&root, &["describe", "--message", "moved meanwhile"]);
    let before = op_count(&s);
    drop(release);
    s.wait_worker();
    assert!(
        matches!(s.mode(), Mode::UndoRedoConfirm { .. }),
        "asked again: {}",
        s.app().status.plain_text()
    );
    assert_eq!(op_count(&s), before, "nothing restored");
}

/// Store only these templates as approved for the session's repository.
fn store_exactly(s: &Scenario, templates: &[&str]) {
    let identity = s.app().approval_state.as_ref().unwrap().identity.clone();
    let mut stored = approvals::Approvals::default();
    if !templates.is_empty() {
        stored.approve(&identity, templates.iter().map(|t| (*t).to_string()));
    }
    approvals::save(&stored, &s.store).unwrap();
}

/// An approval withdrawn while the modal is open: the modal asked about the
/// new hook only; meanwhile the old one is revoked in the store and an edit
/// is left in `default`. Confirming refuses before any snapshot: the edit is
/// still pending and nothing is persisted. The next Create in the session
/// asks about the withdrawn template too, and completes once confirmed.
#[test]
fn an_approval_withdrawn_under_the_modal_is_asked_again() {
    let mut s = Scenario::with(&[])
        .with_hooks(&[("old", "true"), ("new", "echo zznew")])
        .start();
    store_exactly(&s, &["true"]);
    create(&mut s, "feat");
    assert!(matches!(s.mode(), Mode::ApproveHooks(_)));
    assert!(s.shows("echo zznew"), "{:#?}", s.screen());

    store_exactly(&s, &[]);
    let root = s.root("default").to_path_buf();
    std::fs::write(root.join("pending.txt"), "not yet snapshotted\n").unwrap();
    let mark = s.recorder.calls().len();
    let (done, finished) = mpsc::channel();
    machine::scripted::notify_when_done(done);
    s.press(KeyCode::Enter);
    finished
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the job sends its output");
    // What the job did, before the completion's refresh probes (and so
    // snapshots) the workspaces.
    let job = s.recorder.calls()[mark..].to_vec();
    assert!(
        !job.iter()
            .any(|c| c.windows(2).any(|w| w == ["util", "snapshot"])),
        "refused before any snapshot: {job:#?}"
    );
    let tracked = s.env.jj(
        &root,
        &["--ignore-working-copy", "file", "list", "--revision", "@"],
    );
    assert!(
        !tracked.contains("pending.txt"),
        "the edit is still pending"
    );
    s.wait_worker();
    assert!(!s.registered().contains(&"feat".to_string()));
    let identity = s.app().approval_state.as_ref().unwrap().identity.clone();
    assert!(
        !approvals::load(&s.store)
            .unwrap()
            .is_approved(&identity, "echo zznew"),
        "nothing persisted"
    );

    create(&mut s, "feat");
    assert!(matches!(s.mode(), Mode::ApproveHooks(_)));
    assert!(
        s.shows("true"),
        "the withdrawn template is listed: {:#?}",
        s.screen()
    );
    s.press(KeyCode::Enter).wait_worker();
    assert!(s.registered().contains(&"feat".to_string()));
}

/// `y` cancels a running diff while a refresh is already due and another
/// `FocusGained` is queued. The settling drain reads that `FocusGained` and runs
/// no jj call; the repair's overlay is installed; nothing refreshes before or
/// during the repair's job. After the join the outcome is drawn with its
/// notice, and the deferred refresh runs once, at the next frame tick.
#[test]
fn a_deferred_refresh_waits_for_the_repair_behind_a_cancelled_diff() {
    let probes = |calls: &[Vec<String>]| {
        calls
            .iter()
            .filter(|c| {
                c.windows(3)
                    .any(|w| w == ["status", "--no-pager", "--quiet"])
            })
            .count()
    };
    let mut s = stale_obs_scenario();
    s.press(KeyCode::Char('u'));
    let (_release_diff, held) = mpsc::channel();
    machine::scripted::next_diff(held_diff(held, Arc::new(AtomicBool::new(false))));
    s.press(KeyCode::Char('d'));
    s.event(Event::FocusGained);
    assert!(s.app().refresh_due, "due, waiting for the diff");
    let mark = s.recorder.calls().len();
    s.press(KeyCode::Char('y'));
    let release = hold_next_job();
    let mut queued = ScriptedEvents([Event::FocusGained].into());
    let settled = loop {
        match s.poll(&mut queued) {
            machine::Poll::Running => std::thread::sleep(std::time::Duration::from_millis(2)),
            poll => break poll,
        }
    };
    assert!(matches!(settled, machine::Poll::Settled { .. }));
    assert!(
        queued.0.is_empty(),
        "the settling drain read the FocusGained"
    );
    assert_eq!(running(s.tui()), Some("Updating stale workspace"));
    s.tick(Tick::Frame);
    assert_eq!(
        s.recorder.calls()[mark..],
        [] as [Vec<String>; 0],
        "no refresh before or during the repair's job"
    );
    drop(release);
    s.wait_worker();
    assert!(s.app().refresh_due, "still deferred after the join");
    assert!(s.shows("obs"), "the outcome is drawn: {:#?}", s.screen());
    let before = probes(&s.recorder.calls());
    s.tick(Tick::Frame);
    assert!(
        probes(&s.recorder.calls()) > before,
        "the deferred refresh ran"
    );
    assert!(!s.app().refresh_due);
    let mark = s.recorder.calls().len();
    s.tick(Tick::Frame);
    assert_eq!(s.recorder.calls()[mark..], [] as [Vec<String>; 0], "once");
}

/// An error already on the status before the last settling is not that
/// settling's: closing the current workspace still exits cleanly.
#[test]
fn an_older_error_is_not_reported_as_the_exit_failure() {
    let (env, root, _) = jj_repo_with_workspaces(&[]);
    let mut app = app_over_env(
        &root,
        vec![],
        jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
    );
    app.set_status("zzolder failure".to_string(), StatusLevel::Error);
    let dir = env.path().join("scratch");
    std::fs::create_dir(&dir).unwrap();
    let prompt = RemovePrompt {
        name: "scratch".into(),
        dir: workspace_link::RetainedDir::capture(&dir).unwrap(),
        closes_current: true,
    };
    let tui = Tui::starting_in(app, Mode::ConfirmRemoveFiles(prompt));
    let log = Log::default();
    let mut terminal = LoggedTerminal::new(&log);
    let steps = vec![LoopStep::Event(Event::Key(key(KeyCode::Char('y'))))];
    let exit = run_scripted(tui, &mut terminal, steps, &log).expect("the loop exits");
    assert!(matches!(exit.action, Some(Action::CloseCd { .. })));
    assert!(!dir.exists(), "the removal ran");
    assert_eq!(
        exit.errors,
        Vec::<String>::new(),
        "the old error is not this exit's"
    );
}

fn ctrl_c() -> crossterm::event::KeyEvent {
    crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
}

/// While an operation runs, the first Ctrl-C says how to abandon it and does
/// nothing else; a second abandons it. A settled job disarms the first.
#[test]
fn ctrl_c_twice_abandons_the_running_operation() {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'));
    let release = hold_next_job();
    s.press(KeyCode::Enter);
    s.press_key(ctrl_c());
    assert!(s.app().action.is_none(), "the first one only arms");
    assert_eq!(running(s.tui()), Some("Syncing workspaces"));
    assert!(
        s.shows("press Ctrl-C again to abandon Syncing workspaces"),
        "{:#?}",
        s.screen()
    );
    s.press_key(ctrl_c());
    assert!(
        matches!(
            s.app().action,
            Some(Action::Abandon {
                label: "Syncing workspaces"
            })
        ),
        "the second abandons"
    );
    drop(release);

    // Armed against a job that then settled: the next job needs two again.
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'));
    let release = hold_next_job();
    s.press(KeyCode::Enter).press_key(ctrl_c());
    drop(release);
    s.wait_worker();
    s.press(KeyCode::Char('s'));
    let release = hold_next_job();
    s.press(KeyCode::Enter).press_key(ctrl_c());
    assert!(s.app().action.is_none(), "disarmed by the settle");
    drop(release);
    s.wait_worker();
}

/// The loop leaves on the abandon without joining the job, restoring the
/// terminal first.
#[test]
fn an_abandon_leaves_the_loop_without_joining_the_job() {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'));
    let release = hold_next_job();
    let tui = s.take_tui();
    let log = Log::default();
    let mut terminal = LoggedTerminal::new(&log);
    let exit = run_scripted(
        tui,
        &mut terminal,
        vec![
            LoopStep::Event(Event::Key(key(KeyCode::Enter))),
            LoopStep::Event(Event::Key(ctrl_c())),
            LoopStep::Event(Event::Key(ctrl_c())),
        ],
        &log,
    )
    .expect("the loop exits");
    assert!(matches!(exit.action, Some(Action::Abandon { .. })));
    assert!(
        log.borrow().contains(&"restore".to_string()),
        "{:?}",
        log.borrow()
    );
    // Still held: the loop returned without waiting for it.
    assert_eq!(s.recorder.calls_with(&["new"]), Vec::<Vec<String>>::new());
    drop(release);
}

/// `n` on the selected workspace, then a populated form: bookmark `feat`, the
/// revision cycled, a message, and the focus left on Message.
fn fill_create(s: &mut Scenario) {
    s.press(KeyCode::Char('n'))
        .type_text("feat")
        .press(KeyCode::Up)
        .press(KeyCode::Right)
        .press(KeyCode::Down)
        .press(KeyCode::Down)
        .type_text("a message");
}

/// The Create form as the user left it: bookmark, revision, message, the
/// focused field and the revision-cycling index.
fn form_state(s: &Scenario) -> (String, String, String, &'static str, Option<usize>) {
    let Mode::Create(form) = s.mode() else {
        panic!(
            "expected the Create form; status: {}",
            s.app().status.plain_text()
        );
    };
    let values = form.dialog.values();
    (
        values.bookmark,
        values.revision,
        values.msg,
        form.dialog.focus_label(),
        form.dialog.revision_cycle_index(),
    )
}

/// A session over `obs`, which is ahead (so Create has a revision to cycle
/// to), with one unapproved hook unless `approved`.
fn create_session(hooks: bool) -> Scenario {
    let builder = Scenario::with(&["obs"]).ahead("obs").selecting("obs");
    if hooks {
        builder.with_hooks(&[("probe", "true")]).start()
    } else {
        builder.start()
    }
}

/// A populated form at the approval modal.
fn at_the_approval_modal() -> (
    Scenario,
    (String, String, String, &'static str, Option<usize>),
) {
    let mut s = create_session(true);
    fill_create(&mut s);
    let filled = form_state(&s);
    assert_eq!(filled.3, "Message");
    assert!(filled.4.is_some(), "the revision was cycled");
    s.press(KeyCode::Enter);
    s.wait_worker();
    assert!(matches!(s.mode(), Mode::ApproveHooks(_)), "the modal");
    (s, filled)
}

#[test]
fn declining_returns_to_the_form() {
    let (mut s, filled) = at_the_approval_modal();
    s.press(KeyCode::Char('n'));
    assert_eq!(
        form_state(&s),
        filled,
        "every value, the focus and the cycle survive"
    );
    assert!(
        s.app().status.plain_text().contains("nothing was created"),
        "{}",
        s.app().status.plain_text()
    );
    assert!(!s.registered().contains(&"feat".to_string()));
    assert!(!s.store.exists(), "nothing is stored");
}

#[test]
fn escape_also_declines_to_the_form() {
    let (mut s, filled) = at_the_approval_modal();
    s.press(KeyCode::Esc);
    assert_eq!(form_state(&s), filled);
}

#[test]
fn unlisted_keys_leave_the_approval_modal_open() {
    let (mut s, filled) = at_the_approval_modal();
    for key in [
        KeyCode::Char('x'),
        KeyCode::Right,
        KeyCode::Tab,
        KeyCode::Backspace,
    ] {
        s.press(key);
        assert!(
            matches!(s.mode(), Mode::ApproveHooks(_)),
            "{key:?} is ignored"
        );
    }
    s.press(KeyCode::Char('n'));
    assert_eq!(form_state(&s), filled);
}

#[test]
fn y_after_a_decline_types_into_the_form() {
    let (mut s, _) = at_the_approval_modal();
    s.press(KeyCode::Char('n')).press(KeyCode::Char('y'));
    let (_, _, message, focus, _) = form_state(&s);
    assert_eq!((message.as_str(), focus), ("a messagey", "Message"));
    assert!(!s.registered().contains(&"feat".to_string()));
}

/// A fixable refusal leaves the populated form as it was, says why, and a
/// corrected retry creates.
fn assert_refused_to_the_form(
    s: &Scenario,
    filled: &(String, String, String, &'static str, Option<usize>),
    reason: &str,
) {
    assert_eq!(&form_state(s), filled);
    let status = s.app().status.plain_text();
    assert!(status.contains(reason), "{status}");
}

#[test]
fn a_create_whose_path_exists_returns_to_the_form() {
    let mut s = create_session(false);
    std::fs::create_dir_all(s.env.path().join("feat")).unwrap();
    fill_create(&mut s);
    let filled = form_state(&s);
    s.press(KeyCode::Enter);
    s.wait_worker();
    assert_refused_to_the_form(&s, &filled, "workspace path already exists");
    s.press(KeyCode::Up)
        .press(KeyCode::Char('2'))
        .press(KeyCode::Enter);
    s.wait_worker();
    assert!(
        s.registered().contains(&"feat2".to_string()),
        "{}",
        s.app().status.plain_text()
    );
}

#[test]
fn a_taken_workspace_name_returns_to_the_form() {
    let mut s = create_session(false);
    let elsewhere = s.env.path().join("elsewhere");
    s.env.jj(
        s.root("default"),
        &[
            "workspace",
            "add",
            "--revision",
            "@-",
            "--name",
            "feat",
            elsewhere.to_str().unwrap(),
        ],
    );
    fill_create(&mut s);
    let filled = form_state(&s);
    s.press(KeyCode::Enter);
    s.wait_worker();
    assert_refused_to_the_form(&s, &filled, "workspace 'feat' already exists");
    s.press(KeyCode::Up)
        .press(KeyCode::Char('2'))
        .press(KeyCode::Enter);
    s.wait_worker();
    assert!(
        s.registered().contains(&"feat2".to_string()),
        "{}",
        s.app().status.plain_text()
    );
}

#[test]
fn an_unresolvable_revision_returns_to_the_form() {
    let mut s = create_session(false);
    s.press(KeyCode::Char('n'))
        .type_text("feat")
        .press(KeyCode::Up);
    s.press_key(ctrl_u())
        .type_text("no-such-revision")
        .press(KeyCode::Down)
        .press(KeyCode::Down)
        .type_text("a message");
    let filled = form_state(&s);
    s.press(KeyCode::Enter);
    s.wait_worker();
    assert_refused_to_the_form(&s, &filled, "doesn't exist");
    s.press(KeyCode::Up)
        .press(KeyCode::Up)
        .press_key(ctrl_u())
        .type_text("@")
        .press(KeyCode::Enter);
    s.wait_worker();
    assert!(
        s.registered().contains(&"feat".to_string()),
        "{}",
        s.app().status.plain_text()
    );
}

/// A workspace named like the new one is registered while `workspace add`
/// waits: elsewhere, or in the very leaf ji created. jj refuses the add as a
/// taken name, which is the form's to fix.
#[test]
fn a_name_registered_in_the_window_is_destination_input() {
    for at_the_leaf in [false, true] {
        let mut s = create_session(false);
        fill_create(&mut s);
        let filled = form_state(&s);
        s.recorder.pause_before(&["workspace", "add"], 0);
        s.press(KeyCode::Enter);
        s.recorder.wait_paused();
        let other = s
            .env
            .path()
            .join(if at_the_leaf { "feat" } else { "elsewhere" });
        s.env.jj(
            s.root("default"),
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "feat",
                other.to_str().unwrap(),
            ],
        );
        s.recorder.release();
        s.wait_worker();
        assert_refused_to_the_form(&s, &filled, "already exists");
    }
}

fn ctrl_u() -> crossterm::event::KeyEvent {
    crossterm::event::KeyEvent::new(KeyCode::Char('u'), crossterm::event::KeyModifiers::CONTROL)
}

/// Run Create up to the worker's first blocked acquisition.
fn wait_for_repo_lock(s: &mut Scenario) -> commands::repo_lock::RepoLock {
    let other = commands::repo_lock::RepoLock::acquire(&s.app().ctx, true).unwrap();
    let (tx, waiting) = mpsc::channel();
    s.app().ctx.repo_wait.set(tx).unwrap();
    s.press(KeyCode::Char('n'))
        .type_text("feat")
        .press(KeyCode::Enter);
    waiting
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("worker reached the held lock");
    other
}

#[test]
fn a_source_or_approval_changed_during_the_repo_lock_wait_prevents_snapshots() {
    for move_source in [true, false] {
        let mut s = Scenario::with(&["obs"])
            .ahead("obs")
            .selecting("obs")
            .with_hooks(&[("probe", "true")])
            .with_approvals()
            .start();
        let (done, finished) = mpsc::channel();
        machine::scripted::notify_when_done(done);
        let other = wait_for_repo_lock(&mut s);
        let mark = s.recorder.calls().len();
        if move_source {
            s.env.jj(s.root("obs"), &["new"]);
        } else {
            store_exactly(&s, &[]);
        }
        drop(other);
        finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the job sends its output");
        let calls = &s.recorder.calls()[mark..];
        s.wait_worker();
        let text = s.app().status.plain_text();
        if move_source {
            assert!(text.contains("moved its working-copy change"), "{text}");
        } else {
            // The first approval check now runs after acquiring the lock.
            assert!(matches!(s.mode(), Mode::ApproveHooks(_)), "{text}");
            assert!(s.shows("true"), "{:#?}", s.screen());
        }
        assert!(!s.registered().contains(&"feat".to_string()));
        assert!(
            !calls
                .iter()
                .any(|c| c.windows(2).any(|w| w == ["util", "snapshot"])),
            "move_source={move_source}: {calls:#?}"
        );
    }
}

#[test]
fn a_change_during_a_create_hook_needs_undo_confirmation() {
    let mut s = Scenario::with(&[])
        .with_hooks(&[(
            "change",
            "jj --ignore-working-copy bookmark create --revision @ -- during",
        )])
        .with_approvals()
        .start();
    create(&mut s, "feat");
    assert!(s.registered().contains(&"feat".to_string()));
    let root = s.root("default");
    assert!(
        s.env
            .jj(
                root,
                &[
                    "--ignore-working-copy",
                    "bookmark",
                    "list",
                    "--template",
                    "name"
                ]
            )
            .contains("during")
    );
    s.press(KeyCode::Char('Z')).wait_worker();
    assert!(
        matches!(s.mode(), Mode::UndoRedoConfirm { is_redo: false }),
        "the hook moved the head"
    );
    assert!(s.registered().contains(&"feat".to_string()));
}

/// While the worker waits for another ji process to release the lock,
/// the TUI keeps drawing the creation overlay and discards input.
#[test]
fn a_creation_waits_on_the_worker_for_another_process() {
    let mut s = synced_before_creation();
    let other = wait_for_repo_lock(&mut s);

    s.tick(Tick::Frame).press(KeyCode::Char('q'));
    assert_eq!(running(s.tui()), Some("Creating workspace"));
    assert!(s.shows("Creating workspace"));
    assert_eq!(
        s.recorder.calls_with(&["workspace", "add"]),
        Vec::<Vec<String>>::new()
    );
    assert!(!s.registered().contains(&"feat".to_string()));

    let root = s.root("default");
    let sibling = s.env.path().join("sibling");
    s.env.jj(
        root,
        &[
            "workspace",
            "add",
            "--revision",
            "@-",
            sibling.to_str().unwrap(),
        ],
    );
    s.env.jj(
        &sibling,
        &["bookmark", "create", "--revision", "@", "--", "other"],
    );
    let head = jujutsu::require_single_op_head(&s.app().ctx).unwrap();
    drop(other);
    s.wait_worker();
    assert!(s.registered().contains(&"feat".to_string()));
    assert_eq!(s.app().action_history.peek_undo().unwrap().0, &head);
    s.press(KeyCode::Char('Z')).wait_worker();
    assert!(!s.registered().contains(&"feat".to_string()));
    assert!(s.registered().contains(&"sibling".to_string()));
    assert_eq!(
        s.env.jj(
            &sibling,
            &[
                "--ignore-working-copy",
                "bookmark",
                "list",
                "--template",
                "name"
            ]
        ),
        "other"
    );
    let loaded = crate::action_history::ActionHistory::load(&s.app().ctx).unwrap();
    assert_eq!(loaded.undo_gap().unwrap().1, &head);
    s.press(KeyCode::Char('Z')).wait_worker();
    assert!(matches!(s.mode(), Mode::UndoRedoConfirm { is_redo: false }));
    assert!(s.shows("Undo may revert other changes,"));
    assert!(s.shows("including saved file edits."));
    assert!(s.registered().contains(&"sibling".to_string()));
    s.press(KeyCode::Enter).wait_worker();
    assert!(!s.registered().contains(&"sibling".to_string()));
}

#[test]
fn confirmations_wait_for_the_lock_before_probing_or_snapshotting() {
    for key in ['n', 's', 'x', 't'] {
        let mut s = Scenario::with(&["obs"])
            .ahead("obs")
            .selecting("obs")
            .start();
        s.press(KeyCode::Char(key));
        if key == 'n' {
            s.type_text("feat");
            // Move the head so the creation confirmation has to probe for staleness.
            s.env
                .jj(s.root("default"), &["bookmark", "create", "elsewhere"]);
        }
        let other = commands::repo_lock::RepoLock::acquire(&s.app().ctx, true).unwrap();
        let (tx, waiting) = mpsc::channel();
        s.app().ctx.repo_wait.set(tx).unwrap();
        let mark = s.recorder.calls().len();
        s.press(KeyCode::Enter);
        waiting
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("confirmation reached the held lock");
        let calls = s.recorder.calls();
        drop(other);
        s.wait_worker();
        assert_eq!(
            &calls[mark..],
            Vec::<Vec<String>>::new(),
            "{key} ran jj before taking the lock"
        );
        assert!(
            s.app().action_history.can_undo(),
            "{key}: {}",
            s.app().status.plain_text()
        );
    }
}

fn check_saved_file_between_actions(s: &mut Scenario, path: &Path) {
    assert_eq!(
        s.app().action_history.applied_records().len(),
        2,
        "{}",
        s.app().status.plain_text()
    );
    s.press(KeyCode::Char('Z')).wait_worker();
    assert_eq!(
        s.app().action_history.applied_records().len(),
        1,
        "{}",
        s.app().status.plain_text()
    );
    assert_eq!(std::fs::read_to_string(path).as_deref().ok(), Some("saved"));
    s.press(KeyCode::Char('Z')).wait_worker();
    assert!(matches!(s.mode(), Mode::UndoRedoConfirm { is_redo: false }));
    s.press(KeyCode::Esc);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "saved");
}

#[test]
fn undo_create_keeps_a_save_before_the_action() {
    let mut s = synced_before_creation();
    let path = s.root("default").join("saved.txt");
    std::fs::write(&path, "saved").unwrap();
    create(&mut s, "feat");
    check_saved_file_between_actions(&mut s, &path);
    assert!(!s.registered().contains(&"feat".to_string()));
}

#[test]
fn undo_close_keeps_a_save_before_the_action() {
    let mut s = Scenario::with(&["obs"]).start();
    create(&mut s, "feat");
    s.select("obs")
        .press(KeyCode::Char('x'))
        .press(KeyCode::Char('d'))
        .press(KeyCode::Char('k'));
    // Detach does not use default. Its edit is picked up only by protection.
    let path = s.root("default").join("saved.txt");
    std::fs::write(&path, "saved").unwrap();
    s.press(KeyCode::Enter).wait_worker();
    assert!(!s.registered().contains(&"obs".to_string()));
    check_saved_file_between_actions(&mut s, &path);
    assert!(s.registered().contains(&"obs".to_string()));
}

#[test]
fn undo_split_keeps_a_save_before_the_action() {
    let s = splittable();
    split_editors(&s, 0);
    let root = s.root("default");
    let mut app = app_over_env(root, vec![], s.app().ctx.env().clone());
    let change_id = s.env.jj(
        root,
        &[
            "log",
            "--no-graph",
            "--revision",
            "@",
            "--template",
            "change_id",
        ],
    );
    let path = root.join("saved.txt");
    std::fs::write(&path, "saved").unwrap();
    run_effect(&mut app, PendingHandoff::Split { change_id });
    assert!(app.action_history.can_undo(), "{}", app.status.plain_text());
    let tui = await_job(press(Tui::new(app), KeyCode::Char('Z')));
    assert!(tui.app().action_history.can_redo());
    assert_eq!(
        std::fs::read_to_string(&path).as_deref().ok(),
        Some("saved")
    );
}

#[test]
fn undo_and_redo_allow_two_clean_workspaces_on_one_commit() {
    let mut s = Scenario::with(&["one", "two"]).start();
    s.env.jj(s.root("two"), &["edit", "one@"]);
    create(&mut s, "feat");
    assert!(
        s.app().action_history.can_undo(),
        "{}",
        s.app().status.plain_text()
    );
    for (key, present) in [('Z', false), ('Y', true)] {
        s.press(KeyCode::Char(key)).wait_worker();
        assert!(
            matches!(s.mode(), Mode::List),
            "{key}: {}",
            s.app().status.plain_text()
        );
        assert_eq!(
            s.registered().contains(&"feat".to_string()),
            present,
            "{key}: {}",
            s.app().status.plain_text()
        );
    }
}

fn synced_before_creation() -> Scenario {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'))
        .press(KeyCode::Enter)
        .wait_worker();
    assert!(s.app().action_history.can_undo());
    s.select("default");
    s
}

#[test]
fn undo_checks_at_most_200_operations_at_the_current_head() {
    let mut s = Scenario::with(&[]).start();
    create(&mut s, "one");
    s.env
        .jj(s.root("default"), &["describe", "--message", "external"]);
    let head = jujutsu::require_single_op_head(&s.app().ctx).unwrap();

    s.press(KeyCode::Char('Z')).wait_worker();
    assert!(matches!(s.mode(), Mode::UndoRedoConfirm { is_redo: false }));
    let scans = s
        .recorder
        .calls_with(&[&format!("--at-operation={head}"), "op", "log"]);
    assert_eq!(scans.len(), 1, "{scans:#?}");
    assert!(scans[0].windows(2).any(|args| args == ["--limit", "200"]));
}

#[test]
fn consecutive_undos_need_no_question_for_a_git_export_between_actions() {
    let mut s = Scenario::with(&[]).start();
    create(&mut s, "one");
    // This fixture is not colocated. Export the first action's bookmark
    // without doing any other work between the two creations.
    s.env.jj(s.root("default"), &["git", "export"]);
    let export = &jujutsu::op_log(&s.app().ctx, 1).unwrap()[0];
    assert_eq!(export.description, "export git refs");
    assert!(!export.is_snapshot);
    s.select("default");
    create(&mut s, "two");
    assert_eq!(s.app().action_history.applied_records().len(), 2);
    assert_eq!(s.app().action_history.peek_undo().unwrap().0, &export.id);
    for count in [1, 0] {
        s.press(KeyCode::Char('Z')).wait_worker();
        assert!(
            !matches!(s.mode(), Mode::UndoRedoConfirm { .. }),
            "undo should leave {count} actions without asking"
        );
        assert_eq!(s.app().action_history.applied_records().len(), count);
    }
}

#[test]
fn consecutive_undos_ask_only_when_a_snapshot_separates_the_actions() {
    for snapshot in [false, true] {
        let mut s = synced_before_creation();
        let before = s.app().action_history.last_op_head.clone().unwrap();
        if snapshot {
            let root = s.root("default");
            std::fs::write(root.join("snapshot.txt"), "edit").unwrap();
            s.env.jj(root, &["util", "snapshot"]);
        }
        s.press(KeyCode::Char('n'))
            .type_text("feat")
            .press(KeyCode::Enter)
            .wait_worker();
        assert_eq!(s.app().action_history.applied_records().len(), 2);
        assert_eq!(
            &before != s.app().action_history.peek_undo().unwrap().0,
            snapshot
        );
        s.press(KeyCode::Char('Z')).wait_worker();
        assert_eq!(s.app().action_history.applied_records().len(), 1);

        // A fresh session must still see the gap in the original history.
        let root = s.root("default");
        let mut app = app_over_env(root, vec![], s.app().ctx.env().clone());
        app.action_history = action_history::ActionHistory::load(&app.ctx).unwrap();
        let mut tui = await_job(press(Tui::new(app), KeyCode::Char('Z')));
        let path = root.join("snapshot.txt");
        if snapshot {
            assert!(matches!(
                tui.mode(),
                Mode::UndoRedoConfirm { is_redo: false }
            ));
            tui = press(tui, KeyCode::Esc);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "edit");
            tui = await_job(press(tui, KeyCode::Char('Z')));
            tui = await_job(press(tui, KeyCode::Enter));
        }
        assert!(!path.exists());
        assert!(tui.app().action_history.applied_records().is_empty());
    }
}

fn check_history_file_edit(is_redo: bool) {
    let mut s = Scenario::with(&[]).start();
    let path = s.root("default").join("edit.txt");
    std::fs::write(&path, "original").unwrap();
    s.env.jj(s.root("default"), &["util", "snapshot"]);
    create(&mut s, "one");
    let (key, verb) = if is_redo {
        s.press(KeyCode::Char('Z')).wait_worker();
        assert!(s.app().action_history.can_redo());
        ('Y', "Redo")
    } else {
        ('Z', "Undo")
    };
    std::fs::write(&path, "saved edit").unwrap();
    s.press(KeyCode::Char(key)).wait_worker();
    assert!(matches!(s.mode(), Mode::UndoRedoConfirm { is_redo: redo } if *redo == is_redo));
    assert!(s.shows(&format!("{verb} may revert other changes,")));
    assert!(s.shows("including saved file edits."));
    s.press(KeyCode::Esc);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "saved edit");
    // The edit is a snapshot by the second request.
    s.press(KeyCode::Char(key)).wait_worker();
    assert!(matches!(s.mode(), Mode::UndoRedoConfirm { .. }));
    s.press(KeyCode::Enter).wait_worker();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
    assert_eq!(s.app().action_history.can_undo(), is_redo);
}

#[test]
fn undo_asks_before_taking_back_pending_file_edits() {
    check_history_file_edit(false);
}

#[test]
fn redo_asks_before_taking_back_pending_file_edits() {
    check_history_file_edit(true);
}

#[test]
fn a_snapshot_is_routine_for_protection_but_not_for_history() {
    let mut s = Scenario::with(&[]).start();
    create(&mut s, "one");
    let before = s.app().action_history.last_op_head.clone().unwrap();
    std::fs::write(s.root("default").join("edit.txt"), "edit").unwrap();
    s.env.jj(s.root("default"), &["util", "snapshot"]);
    let ctx = &s.app().ctx;
    let after = jujutsu::require_single_op_head(ctx).unwrap();
    assert_ne!(before, after);
    assert!(jujutsu::only_routine_ops_since(ctx, &before, 200).unwrap());
    assert!(!jujutsu::only_git_exports_between(ctx, &before, &after, 200).unwrap());
    s.press(KeyCode::Char('Z')).wait_worker();
    assert!(matches!(s.mode(), Mode::UndoRedoConfirm { is_redo: false }));
}

#[test]
fn undo_captures_another_workspaces_edits_even_with_a_missing_or_stale_workspace() {
    let mut s = Scenario::with(&["obs", "gone", "stale"]).start();
    super::races::make_stale(&s.env, s.root("stale"), s.root("default"), "stale");
    std::fs::rename(s.root("gone"), s.env.path().join("moved")).unwrap();
    create(&mut s, "one");
    assert!(
        s.app().action_history.can_undo(),
        "{}",
        s.app().status.plain_text()
    );
    let path = s.root("obs").join("edit.txt");
    std::fs::write(&path, "other edit").unwrap();
    s.press(KeyCode::Char('Z')).wait_worker();
    assert!(matches!(s.mode(), Mode::UndoRedoConfirm { is_redo: false }));
    s.press(KeyCode::Esc);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "other edit");
    assert_eq!(
        s.env.jj(
            s.root("obs"),
            &["--ignore-working-copy", "file", "show", "edit.txt"]
        ),
        "other edit"
    );
}
