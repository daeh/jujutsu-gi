//! Dialog journeys: every dialog reached by keys from its real predecessor,
//! then edited or selected and confirmed; a second journey cancels it and
//! checks its own cancel destination and post-TUI action.

use super::scenario::Scenario;
use super::*;
use machine::StepKind;

#[test]
fn create_journey() {
    let mut s = Scenario::with(&[]).start();
    s.press(KeyCode::Char('n')).type_text("feat");
    assert!(matches!(s.mode(), Mode::Create(_)));
    s.press(KeyCode::Enter);
    assert_eq!(s.last_step(), Some(StepKind::Run));
    s.wait_worker();
    assert!(matches!(s.mode(), Mode::List));
    assert!(s.registered().contains(&"feat".to_string()));

    let mut s = Scenario::with(&[]).start();
    s.press(KeyCode::Char('n'))
        .type_text("feat")
        .press(KeyCode::Esc);
    assert_eq!(s.last_step(), Some(StepKind::Cancel));
    assert!(matches!(s.mode(), Mode::List));
    assert!(s.app().action.is_none());
    assert!(!s.registered().contains(&"feat".to_string()));
}

#[test]
fn config_warning_journey() {
    let mut s = Scenario::with(&[])
        .with_config_warning(hooks::WarningKind::UnknownVariable)
        .start();
    s.press(KeyCode::Char('n'));
    assert!(matches!(s.mode(), Mode::ConfigWarning { .. }));
    assert!(s.shows("zz"), "{:#?}", s.screen());
    s.press(KeyCode::Enter);
    assert_eq!(s.last_step(), Some(StepKind::Ask));
    assert!(matches!(s.mode(), Mode::Create(_)), "Enter resumes Create");
    s.type_text("feat").press(KeyCode::Enter).wait_worker();
    assert!(s.registered().contains(&"feat".to_string()));

    // A blocking warning: Enter stays, Esc returns to the list.
    let mut s = Scenario::with(&[])
        .with_config_warning(hooks::WarningKind::MissingBookmark)
        .start();
    s.press(KeyCode::Char('n')).press(KeyCode::Enter);
    assert!(
        matches!(s.mode(), Mode::ConfigWarning { .. }),
        "Enter stays"
    );
    s.press(KeyCode::Esc);
    assert_eq!(s.last_step(), Some(StepKind::Cancel));
    assert!(matches!(s.mode(), Mode::List));
}

#[test]
fn approve_hooks_journey() {
    for approve in [KeyCode::Enter, KeyCode::Char('y')] {
        let mut s = Scenario::with(&[]).with_hooks(&[("probe", "true")]).start();
        s.press(KeyCode::Char('n'))
            .type_text("feat")
            .press(KeyCode::Enter);
        s.wait_worker();
        assert!(
            matches!(s.mode(), Mode::ApproveHooks(_)),
            "Create's job asks"
        );
        assert!(
            s.shows("true"),
            "the modal lists the hook: {:#?}",
            s.screen()
        );
        s.press(approve).wait_worker();
        assert!(matches!(s.mode(), Mode::List), "{approve:?}");
        assert!(s.registered().contains(&"feat".to_string()), "{approve:?}");
        let identity = s.app().approval_state.as_ref().unwrap().identity.clone();
        assert!(
            store_approves(&s.store, &identity),
            "{approve:?}: remembered"
        );
    }

    // Already approved: no modal.
    let mut s = Scenario::with(&[])
        .with_hooks(&[("probe", "true")])
        .with_approvals()
        .start();
    s.press(KeyCode::Char('n'))
        .type_text("feat")
        .press(KeyCode::Enter);
    s.wait_worker();
    assert!(matches!(s.mode(), Mode::List), "no question");
    assert!(s.registered().contains(&"feat".to_string()));

    // `Esc` declines back to the form: nothing is created, and the status
    // says why; a second `Esc` leaves the form.
    let mut s = Scenario::with(&[]).with_hooks(&[("probe", "true")]).start();
    s.press(KeyCode::Char('n'))
        .type_text("feat")
        .press(KeyCode::Enter);
    s.wait_worker().press(KeyCode::Esc);
    assert_eq!(s.last_step(), Some(StepKind::Report));
    assert!(matches!(s.mode(), Mode::Create(_)));
    assert!(!s.registered().contains(&"feat".to_string()));
    assert!(
        s.shows("hook commands were not approved"),
        "{:#?}",
        s.screen()
    );
    s.press(KeyCode::Esc);
    assert!(matches!(s.mode(), Mode::List));
}

#[test]
fn sync_journey() {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'));
    assert!(matches!(s.mode(), Mode::Sync(_)));
    s.press(KeyCode::Enter);
    assert_eq!(s.last_step(), Some(StepKind::Run));
    s.wait_worker();
    assert!(matches!(s.mode(), Mode::List));
    assert!(!s.recorder.calls_with(&["new"]).is_empty(), "the sync ran");

    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s')).press(KeyCode::Esc);
    assert_eq!(s.last_step(), Some(StepKind::Cancel));
    assert!(matches!(s.mode(), Mode::List));
    assert_eq!(s.recorder.calls_with(&["new"]), Vec::<Vec<String>>::new());
}

#[test]
fn close_journey_chains_into_the_remove_files_prompt() {
    let mut s = Scenario::with(&["obs"])
        .ahead("obs")
        .selecting("obs")
        .start();
    let obs = s.root("obs").to_path_buf();
    s.press(KeyCode::Char('x'));
    assert!(matches!(s.mode(), Mode::Close(_)));
    s.press(KeyCode::Enter).wait_worker();
    assert!(matches!(s.mode(), Mode::ConfirmRemoveFiles(_)));
    assert!(!s.registered().contains(&"obs".to_string()), "closed");
    s.press(KeyCode::Char('y')).wait_worker();
    assert!(matches!(s.mode(), Mode::List));
    assert!(!obs.exists(), "`y` removes the files");

    // `n` (or `Esc`) at the prompt keeps the files and finishes the close.
    let mut s = Scenario::with(&["obs"])
        .ahead("obs")
        .selecting("obs")
        .start();
    let obs = s.root("obs").to_path_buf();
    s.press(KeyCode::Char('x'))
        .press(KeyCode::Enter)
        .wait_worker();
    s.press(KeyCode::Char('n')).wait_worker();
    assert!(matches!(s.mode(), Mode::List));
    assert!(obs.exists(), "the files are kept");
    assert!(
        s.app().action.is_none(),
        "obs was not the current workspace"
    );

    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('x')).press(KeyCode::Esc);
    assert_eq!(s.last_step(), Some(StepKind::Cancel));
    assert!(matches!(s.mode(), Mode::List));
    assert!(s.registered().contains(&"obs".to_string()));
}

#[test]
fn transfer_journey() {
    let mut s = Scenario::with(&["obs"])
        .ahead("obs")
        .selecting("obs")
        .start();
    s.press(KeyCode::Char('t'));
    assert!(
        matches!(s.mode(), Mode::Close(_)),
        "Transfer shares the dialog"
    );
    s.press(KeyCode::Enter);
    assert_eq!(s.last_step(), Some(StepKind::Run));
    s.wait_worker();
    assert!(matches!(s.mode(), Mode::List));
    assert!(
        s.registered().contains(&"obs".to_string()),
        "transfer keeps obs"
    );
    assert!(!s.recorder.calls_with(&["new"]).is_empty(), "it ran");

    let mut s = Scenario::with(&["obs"])
        .ahead("obs")
        .selecting("obs")
        .start();
    s.press(KeyCode::Char('t')).press(KeyCode::Esc);
    assert_eq!(s.last_step(), Some(StepKind::Cancel));
    assert!(matches!(s.mode(), Mode::List));
}

#[test]
fn copy_journey() {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('c'));
    assert!(matches!(s.mode(), Mode::Copy(_)));
    s.press(KeyCode::Enter);
    assert_eq!(s.copied().len(), 1, "one copy");
    assert!(!s.app().status.is_empty(), "the copy is reported");

    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('c')).press(KeyCode::Esc);
    assert_eq!(s.last_step(), Some(StepKind::Cancel));
    assert!(matches!(s.mode(), Mode::List));
    assert_eq!(s.copied(), Vec::<String>::new());

    let mut s = Scenario::with(&["obs"])
        .selecting("obs")
        .failing_clipboard()
        .start();
    s.press(KeyCode::Char('c')).press(KeyCode::Enter);
    assert_eq!(s.app().status.marker_level(), Some(StatusLevel::Error));
}

#[test]
fn forget_journey() {
    for (confirm, forgotten) in [(KeyCode::Char('y'), true), (KeyCode::Esc, false)] {
        let mut s = Scenario::with(&["obs"]).selecting("obs").start();
        dangle(s.root("obs"));
        s.press(KeyCode::Char('x'));
        assert!(
            matches!(s.mode(), Mode::ConfirmForget(_)),
            "`x` on a broken row"
        );
        s.press(confirm);
        if forgotten {
            assert_eq!(s.last_step(), Some(StepKind::Run));
            s.wait_worker();
        } else {
            assert_eq!(s.last_step(), Some(StepKind::Cancel));
        }
        assert!(matches!(s.mode(), Mode::List), "{confirm:?}");
        assert_eq!(
            !s.registered().contains(&"obs".to_string()),
            forgotten,
            "{confirm:?}"
        );
    }
}

/// Bookmarks of `name`, as jj lists them.
fn bookmarks_at(s: &Scenario, revset: &str) -> String {
    s.env.jj(
        s.root("default"),
        &[
            "log",
            "--no-graph",
            "--revision",
            revset,
            "--template",
            "bookmarks",
        ],
    )
}

#[test]
fn bookmarks_journey() {
    // The new-name popup: `b`, `n`, a name, `Enter`.
    let mut s = Scenario::with(&["obs"])
        .ahead("obs")
        .selecting("obs")
        .start();
    s.press(KeyCode::Char('b'));
    assert!(matches!(s.mode(), Mode::Bookmarks(_)));
    s.press(KeyCode::Char('n')).type_text("zzmark");
    assert!(s.shows("zzmark"), "{:#?}", s.screen());
    s.press(KeyCode::Enter);
    assert_eq!(s.last_step(), Some(StepKind::Run));
    s.wait_worker();
    assert!(bookmarks_at(&s, "obs@").contains("zzmark"));

    // A batch: toggle the bookmark and delete it with `y`.
    s.press(KeyCode::Esc);
    assert!(matches!(s.mode(), Mode::List));
    s.press(KeyCode::Char('b'))
        .press(KeyCode::Char('x'))
        .press(KeyCode::Char(' '))
        .press(KeyCode::Char('y'));
    assert_eq!(s.last_step(), Some(StepKind::Run));
    s.wait_worker();
    assert!(!bookmarks_at(&s, "obs@").contains("zzmark"), "deleted");

    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('b')).press(KeyCode::Esc);
    assert_eq!(s.last_step(), Some(StepKind::Cancel));
    assert!(matches!(s.mode(), Mode::List));
}

/// A session with `obs` stale and its row marked so, by the poll.
fn stale_obs() -> Scenario {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    let (obs, root) = (s.root("obs").to_path_buf(), s.root("default").to_path_buf());
    std::fs::write(obs.join("f"), "v1\n").unwrap();
    s.env.jj(&obs, &["status"]);
    std::fs::write(root.join("f"), "v2\n").unwrap();
    s.env.jj(&root, &["status"]);
    s.env
        .jj(&root, &["restore", "--from", "@", "--into", "obs@", "f"]);
    std::fs::write(obs.join("rescue.txt"), "only on disk\n").unwrap();
    s.tick(Tick::OpHeadsMoved);
    assert!(s.app().workspace_list.is_stale("obs"), "the poll marks obs");
    s
}

#[test]
fn update_stale_journey() {
    // `d` starts the diff; after delivery `Enter` saves the selected entry
    // and `a` saves them all; `y` repairs.
    let mut s = stale_obs();
    s.press(KeyCode::Char('u'));
    assert!(matches!(s.mode(), Mode::UpdateStale(_)));
    s.press(KeyCode::Char('d'));
    assert_eq!(s.last_step(), Some(StepKind::Load));
    s.wait_worker();
    assert!(matches!(s.mode(), Mode::UpdateStale(u) if u.diff.is_some()));
    s.press(KeyCode::Enter).wait_worker();
    assert!(
        s.app().status.plain_text().contains("Saved"),
        "{}",
        s.app().status.plain_text()
    );
    s.press(KeyCode::Char('a')).wait_worker();
    assert!(
        matches!(s.mode(), Mode::UpdateStale(_)),
        "saving keeps the dialog"
    );
    s.press(KeyCode::Char('y')).wait_worker();
    assert!(matches!(s.mode(), Mode::List));
    assert!(!s.app().workspace_list.is_stale("obs"), "repaired");

    // `y` and `Esc` act while the diff still runs.
    for leave in [KeyCode::Char('y'), KeyCode::Esc] {
        let mut s = stale_obs();
        s.press(KeyCode::Char('u'));
        let (release, held) = mpsc::channel();
        machine::scripted::next_diff(held_diff(held, Arc::new(AtomicBool::new(false))));
        s.press(KeyCode::Char('d'));
        assert!(s.tui().job_active());
        s.press(leave);
        assert!(
            running(s.tui()).is_some_and(|label| label.starts_with("Finishing diff")),
            "{leave:?}: waits behind Finishing diff"
        );
        s.wait_worker();
        drop(release);
        if leave == KeyCode::Char('y') {
            s.wait_worker();
            assert!(!s.app().workspace_list.is_stale("obs"), "the repair ran");
        }
        assert!(matches!(s.mode(), Mode::List), "{leave:?}");
    }

    let mut s = stale_obs();
    s.press(KeyCode::Char('u')).press(KeyCode::Esc);
    assert_eq!(s.last_step(), Some(StepKind::Cancel));
    assert!(matches!(s.mode(), Mode::List));
    assert!(s.app().workspace_list.is_stale("obs"));
}

/// How many operations the repository's op log holds.
fn op_count(s: &Scenario) -> usize {
    s.env
        .jj(
            s.root("default"),
            &["op", "log", "--no-graph", "--template", "id ++ \"\\n\""],
        )
        .lines()
        .count()
}

#[test]
fn op_restore_journey() {
    let mut s = Scenario::with(&["obs"]).start();
    s.env.jj(
        s.root("default"),
        &["describe", "--message", "to restore over"],
    );
    s.tick(Tick::OpHeadsMoved);
    let before = op_count(&s);
    s.press(KeyCode::Char('o'))
        .press(KeyCode::Down)
        .press(KeyCode::Char('R'));
    assert!(matches!(s.mode(), Mode::OpRestore(_)), "`o`, a move, `R`");
    s.press(KeyCode::Enter);
    assert_eq!(s.last_step(), Some(StepKind::Run));
    s.wait_worker();
    assert_eq!(op_count(&s), before + 1, "one restore operation");
    let description = s.env.jj(
        s.root("default"),
        &[
            "log",
            "--no-graph",
            "--revision",
            "@",
            "--template",
            "description",
        ],
    );
    assert!(!description.contains("to restore over"), "{description}");

    let mut s = Scenario::with(&["obs"]).start();
    let before = op_count(&s);
    s.press(KeyCode::Char('o'))
        .press(KeyCode::Char('R'))
        .press(KeyCode::Esc);
    assert_eq!(s.last_step(), Some(StepKind::Cancel));
    assert_eq!(op_count(&s), before, "nothing restored");
}

#[test]
fn undo_and_redo_journeys() {
    // Directly: ji's own sync, then `Z` and `Y`.
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'))
        .press(KeyCode::Enter)
        .wait_worker();
    let synced = op_count(&s);
    s.press(KeyCode::Char('Z')).wait_worker();
    assert!(matches!(s.mode(), Mode::List), "undone without asking");
    assert_eq!(op_count(&s), synced + 1);
    s.press(KeyCode::Char('Y')).wait_worker();
    assert!(matches!(s.mode(), Mode::List), "redone without asking");
    assert_eq!(op_count(&s), synced + 2);

    // Through UndoRedoConfirm after an external operation.
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'))
        .press(KeyCode::Enter)
        .wait_worker();
    s.env
        .jj(s.root("default"), &["describe", "--message", "external"]);
    s.press(KeyCode::Char('Z')).wait_worker();
    assert!(matches!(s.mode(), Mode::UndoRedoConfirm { is_redo: false }));
    let asked = op_count(&s);
    s.press(KeyCode::Esc);
    assert_eq!(s.last_step(), Some(StepKind::Cancel));
    assert_eq!(op_count(&s), asked, "cancelling restores nothing");
    s.press(KeyCode::Char('Z')).wait_worker();
    s.press(KeyCode::Enter).wait_worker();
    assert_eq!(op_count(&s), asked + 1, "confirmed: one restore");

    // From the op log.
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    s.press(KeyCode::Char('s'))
        .press(KeyCode::Enter)
        .wait_worker();
    let synced = op_count(&s);
    s.press(KeyCode::Char('o'))
        .press(KeyCode::Char('Z'))
        .wait_worker();
    assert_eq!(op_count(&s), synced + 1, "undone from the op log");
}

#[test]
fn stale_alert_journey() {
    // Create sees staleness while open; `Esc` shows the alert.
    let mut s = Scenario::with(&["obs"]).start();
    s.press(KeyCode::Char('n')).type_text("feat");
    let (root, obs) = (s.root("default").to_path_buf(), s.root("obs").to_path_buf());
    std::fs::write(root.join("f"), "v1\n").unwrap();
    s.env.jj(&root, &["status"]);
    std::fs::write(obs.join("f"), "v2\n").unwrap();
    s.env.jj(&obs, &["status"]);
    s.env
        .jj(&obs, &["restore", "--from", "@", "--into", "default@", "f"]);
    s.event(Event::FocusGained).tick(Tick::Frame);
    assert!(matches!(s.mode(), Mode::Create(_)), "the dialog stays");
    s.press(KeyCode::Esc);
    assert!(matches!(s.mode(), Mode::StaleAlert));
    assert!(s.shows("Working Copy Stale"), "{:#?}", s.screen());
    for quit in [KeyCode::Esc, KeyCode::Char('q')] {
        let mut s = Scenario::with(&[]).start_in(|_| Mode::StaleAlert);
        s.press(quit);
        assert!(s.app().should_quit(), "{quit:?} quits");
    }
}
