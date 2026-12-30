//! The confirm-outcome table: (dialog, precondition, key) → (how the step
//! settled, the text drawn). Every row starts from an empty status, and the
//! key's transition returns with no jj call made; any job it starts is held
//! at its start gate while that is checked.

use super::scenario::Scenario;
use super::*;
use machine::StepKind;

struct Row {
    name: &'static str,
    /// The session, with the dialog under test open.
    open: fn() -> Scenario,
    key: KeyCode,
    settles: StepKind,
    /// Text the next drawn screen shows.
    shows: &'static str,
}

/// Press `key`s in order.
fn keys(s: &mut Scenario, codes: &[KeyCode]) {
    for code in codes {
        s.press(*code);
    }
}

/// `obs` already synced with `default`, the status cleared: ji's own sync
/// is in the undo history.
fn synced() -> Scenario {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    keys(&mut s, &[KeyCode::Char('s'), KeyCode::Enter]);
    s.wait_worker();
    s.press(KeyCode::Char('P'));
    s
}

/// `even` added on `default@` with an empty working copy, so the two are in
/// sync; `even` selected and the status cleared.
fn in_sync() -> Scenario {
    let mut s = Scenario::with(&[]).start();
    let root = s.root("default").to_path_buf();
    let even = s.env.path().join("even");
    s.env.jj(
        &root,
        &[
            "workspace",
            "add",
            "--name",
            "even",
            "--revision",
            "default@",
            even.to_str().unwrap(),
        ],
    );
    s.tick(Tick::OpHeadsMoved);
    s.select("even");
    s.press(KeyCode::Char('P'));
    s
}

/// A session with `obs` stale, marked by the poll, the status cleared.
fn stale_obs() -> Scenario {
    let mut s = Scenario::with(&["obs"]).selecting("obs").start();
    let (obs, root) = (s.root("obs").to_path_buf(), s.root("default").to_path_buf());
    std::fs::write(obs.join("f"), "v1\n").unwrap();
    s.env.jj(&obs, &["status"]);
    std::fs::write(root.join("f"), "v2\n").unwrap();
    s.env.jj(&root, &["status"]);
    s.env
        .jj(&root, &["restore", "--from", "@", "--into", "obs@", "f"]);
    s.tick(Tick::OpHeadsMoved);
    s.press(KeyCode::Char('P'));
    s
}

/// The update dialog for the stale `obs`, with an empty diff delivered.
fn empty_diff_delivered() -> Scenario {
    let mut s = stale_obs();
    s.press(KeyCode::Char('u'));
    let (release, held) = mpsc::channel();
    machine::scripted::next_diff(held_diff(held, Arc::new(AtomicBool::new(false))));
    s.press(KeyCode::Char('d'));
    release.send(()).unwrap();
    s.wait_worker();
    s
}

/// The remove-files prompt for a scratch directory under the repository.
fn removal_seed(app: &App) -> Mode {
    let dir = app.ctx.root().join(".ji").join("scratch");
    std::fs::create_dir_all(&dir).unwrap();
    Mode::ConfirmRemoveFiles(RemovePrompt {
        name: "scratch".into(),
        dir: workspace_link::RetainedDir::capture(&dir).unwrap(),
        closes_current: false,
    })
}

fn rows() -> Vec<Row> {
    vec![
        Row {
            name: "Create, incomplete",
            open: || {
                let mut s = Scenario::with(&[]).start();
                s.press(KeyCode::Char('n'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Report,
            shows: "to create a workspace",
        },
        Row {
            name: "Create",
            open: || {
                let mut s = Scenario::with(&[]).start();
                s.press(KeyCode::Char('n')).type_text("feat");
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Run,
            shows: "Creating workspace",
        },
        Row {
            name: "ConfigWarning, blocking",
            open: || {
                let mut s = Scenario::with(&[])
                    .with_config_warning(hooks::WarningKind::MissingBookmark)
                    .start();
                s.press(KeyCode::Char('n'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::StayWith,
            shows: "fix the blocking configuration warning before creating a workspace",
        },
        Row {
            name: "ConfigWarning",
            open: || {
                let mut s = Scenario::with(&[])
                    .with_config_warning(hooks::WarningKind::UnknownVariable)
                    .start();
                s.press(KeyCode::Char('n'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Ask,
            shows: "Create",
        },
        Row {
            name: "ApproveHooks, approved",
            open: || {
                let mut s = Scenario::with(&[]).with_hooks(&[("probe", "true")]).start();
                s.press(KeyCode::Char('n')).type_text("feat");
                s.press(KeyCode::Enter).wait_worker();
                s
            },
            key: KeyCode::Char('y'),
            settles: StepKind::Run,
            shows: "Creating workspace",
        },
        Row {
            name: "ApproveHooks, declined",
            open: || {
                let mut s = Scenario::with(&[]).with_hooks(&[("probe", "true")]).start();
                s.press(KeyCode::Char('n')).type_text("feat");
                s.press(KeyCode::Enter).wait_worker();
                s
            },
            key: KeyCode::Char('n'),
            settles: StepKind::Report,
            shows: "hook commands were not approved, so nothing was created",
        },
        Row {
            name: "Sync",
            open: || {
                let mut s = Scenario::with(&["obs"]).selecting("obs").start();
                s.press(KeyCode::Char('s'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Run,
            shows: "Syncing workspaces",
        },
        Row {
            name: "Sync, in sync",
            open: || {
                let mut s = in_sync();
                s.press(KeyCode::Char('s'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Report,
            shows: "already in sync — nothing to do",
        },
        Row {
            name: "Close",
            open: || {
                let mut s = Scenario::with(&["obs"])
                    .ahead("obs")
                    .selecting("obs")
                    .start();
                s.press(KeyCode::Char('x'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Run,
            shows: "Closing workspace",
        },
        Row {
            name: "Transfer",
            open: || {
                let mut s = Scenario::with(&["obs"])
                    .ahead("obs")
                    .selecting("obs")
                    .start();
                s.press(KeyCode::Char('t'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Run,
            shows: "Transferring changes",
        },
        Row {
            name: "Transfer, no operation",
            open: || {
                let mut s = in_sync();
                s.press(KeyCode::Char('t'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Report,
            shows: "no operation is available for this workspace",
        },
        Row {
            name: "Transfer `c`, no operation",
            open: || {
                let mut s = in_sync();
                s.press(KeyCode::Char('t'));
                s
            },
            key: KeyCode::Char('c'),
            settles: StepKind::Report,
            shows: "no planned commands to copy",
        },
        Row {
            name: "Close `c`",
            open: || {
                let mut s = Scenario::with(&["obs"])
                    .ahead("obs")
                    .selecting("obs")
                    .start();
                s.press(KeyCode::Char('x'));
                s
            },
            key: KeyCode::Char('c'),
            settles: StepKind::Report,
            shows: "copied to clipboard",
        },
        Row {
            // Seeded: `v` opens no picker for a workspace without revisions.
            name: "Split, nothing selected",
            open: || {
                Scenario::with(&[]).start_in(|_| {
                    Mode::Split(RevisionPicker::new("default".to_string(), Vec::new()))
                })
            },
            key: KeyCode::Enter,
            settles: StepKind::Report,
            shows: "no revision is selected to split",
        },
        Row {
            name: "Copy",
            open: || {
                let mut s = Scenario::with(&["obs"]).selecting("obs").start();
                s.press(KeyCode::Char('c'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Report,
            shows: "copied",
        },
        Row {
            name: "Copy, clipboard fails",
            open: || {
                let mut s = Scenario::with(&["obs"])
                    .selecting("obs")
                    .failing_clipboard()
                    .start();
                s.press(KeyCode::Char('c'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Report,
            shows: "clipboard",
        },
        Row {
            name: "Bookmarks, nothing selected",
            open: || {
                let mut s = Scenario::with(&["obs"])
                    .ahead("obs")
                    .selecting("obs")
                    .start();
                s.press(KeyCode::Char('b'));
                s
            },
            key: KeyCode::Char('y'),
            settles: StepKind::Report,
            shows: "no bookmark is selected — Space selects one, a selects all",
        },
        Row {
            name: "Bookmarks new name, empty",
            open: || {
                let mut s = Scenario::with(&["obs"])
                    .ahead("obs")
                    .selecting("obs")
                    .start();
                keys(&mut s, &[KeyCode::Char('b'), KeyCode::Char('n')]);
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Report,
            shows: "enter a name for the new bookmark",
        },
        Row {
            name: "Bookmarks new name",
            open: || {
                let mut s = Scenario::with(&["obs"])
                    .ahead("obs")
                    .selecting("obs")
                    .start();
                keys(&mut s, &[KeyCode::Char('b'), KeyCode::Char('n')]);
                s.type_text("zzmark");
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Run,
            shows: "Creating bookmark",
        },
        Row {
            name: "Forget",
            // Seeded: reaching it by keys leaves the broken row's diagnostic
            // in the status, and the journeys own the opening.
            open: || {
                Scenario::with(&["obs"]).start_in(|app| {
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
                })
            },
            key: KeyCode::Char('y'),
            settles: StepKind::Run,
            shows: "Forgetting workspace",
        },
        Row {
            name: "ConfirmRemoveFiles `y`",
            open: || Scenario::with(&[]).start_in(removal_seed),
            key: KeyCode::Char('y'),
            settles: StepKind::Run,
            shows: "Removing workspace files",
        },
        Row {
            name: "ConfirmRemoveFiles `n`",
            open: || Scenario::with(&[]).start_in(removal_seed),
            key: KeyCode::Char('n'),
            settles: StepKind::Run,
            shows: "Refreshing workspaces",
        },
        Row {
            name: "StaleAlert `r`",
            open: || Scenario::with(&[]).start_in(|_| Mode::StaleAlert),
            key: KeyCode::Char('r'),
            settles: StepKind::Run,
            shows: "Updating",
        },
        Row {
            name: "Status `p`",
            open: || {
                let mut s = Scenario::with(&["obs"]).selecting("obs").start();
                dangle(s.root("obs"));
                s.press(KeyCode::Char('x')).press(KeyCode::Esc);
                // The broken row's diagnostic is the status `p` copies.
                s
            },
            key: KeyCode::Char('p'),
            settles: StepKind::Report,
            shows: "copied the status to the clipboard",
        },
        Row {
            name: "UpdateStale `Enter`, diff computing",
            open: || {
                let mut s = stale_obs();
                s.press(KeyCode::Char('u'));
                let (release, held) = mpsc::channel();
                std::mem::forget(release);
                machine::scripted::next_diff(held_diff(held, Arc::new(AtomicBool::new(false))));
                s.press(KeyCode::Char('d'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Report,
            shows: "the diff is still being computed",
        },
        Row {
            name: "UpdateStale `Enter`, no diff",
            open: || {
                let mut s = stale_obs();
                s.press(KeyCode::Char('u'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Report,
            shows: "press d to compute the diff first",
        },
        Row {
            name: "UpdateStale `a`, no diff",
            open: || {
                let mut s = stale_obs();
                s.press(KeyCode::Char('u'));
                s
            },
            key: KeyCode::Char('a'),
            settles: StepKind::Report,
            shows: "press d to compute the diff first",
        },
        Row {
            name: "UpdateStale `Enter`, nothing selected",
            open: empty_diff_delivered,
            key: KeyCode::Enter,
            settles: StepKind::Report,
            shows: "nothing to save: no file is selected",
        },
        Row {
            name: "UpdateStale `y`",
            open: || {
                let mut s = stale_obs();
                s.press(KeyCode::Char('u'));
                s
            },
            key: KeyCode::Char('y'),
            settles: StepKind::Run,
            shows: "Updating stale workspace",
        },
        Row {
            name: "Undo, nothing to undo",
            open: || Scenario::with(&[]).start(),
            key: KeyCode::Char('Z'),
            settles: StepKind::Report,
            shows: "nothing to undo",
        },
        Row {
            name: "Redo, nothing to redo",
            open: || Scenario::with(&[]).start(),
            key: KeyCode::Char('Y'),
            settles: StepKind::Report,
            shows: "nothing to redo",
        },
        Row {
            name: "Undo",
            open: synced,
            key: KeyCode::Char('Z'),
            settles: StepKind::Run,
            shows: "Restoring operation",
        },
        Row {
            name: "UndoRedoConfirm",
            open: || {
                let mut s = synced();
                s.env
                    .jj(s.root("default"), &["describe", "--message", "external"]);
                s.press(KeyCode::Char('Z')).wait_worker();
                s.press(KeyCode::Char('P'));
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Run,
            shows: "Restoring operation",
        },
        Row {
            name: "OpRestore",
            open: || {
                let mut s = Scenario::with(&[]).start();
                keys(&mut s, &[KeyCode::Char('o'), KeyCode::Char('R')]);
                s
            },
            key: KeyCode::Enter,
            settles: StepKind::Run,
            shows: "Restoring operation",
        },
    ]
}

#[test]
fn every_confirm_key_settles_as_the_table_says() {
    for row in rows() {
        let name = row.name;
        let mut s = (row.open)();
        // Status `p` copies the status, so its precondition is one.
        assert!(
            s.app().status.is_empty() != (name == "Status `p`"),
            "{name}: the row's starting status: {}",
            s.app().status.plain_text()
        );
        let release = hold_next_job();
        let mark = s.recorder.calls().len();
        s.press(row.key);
        assert_eq!(
            s.recorder.calls()[mark..],
            [] as [Vec<String>; 0],
            "{name}: the key ran no jj"
        );
        assert_eq!(s.last_step(), Some(row.settles), "{name}");
        assert!(s.shows(row.shows), "{name}: {:#?}", s.screen());
        drop(release);
        if s.tui().job_active() {
            if matches!(s.mode(), Mode::UpdateStale(_)) {
                // A diff still running: leaving the dialog cancels it.
                s.press(KeyCode::Esc);
            }
            s.wait_worker();
        }
    }
}
