//! The scenario harness: a real repository, a `Tui` driven only by events,
//! and the screen as a `TestBackend` draws it.
//!
//! A scenario seeds nothing but the `App` it starts from (`List`, or a mode
//! built from that `App` through [`ScenarioBuilder::start_in`]); everything
//! after that is keys, ticks and focus events. Every jj call the session
//! makes goes through a [`JjRecorder`].

use super::*;
use ji_test_support::JjRecorder;
use std::sync::Mutex;

pub(super) struct ScenarioBuilder {
    workspaces: Vec<&'static str>,
    ahead: Vec<&'static str>,
    hooks: Vec<(&'static str, &'static str)>,
    approved: bool,
    failing_clipboard: bool,
    select: Option<&'static str>,
    warnings: Vec<hooks::WarningKind>,
    configure: Option<fn(&mut App)>,
    default_stale: bool,
}

pub(super) struct Scenario {
    pub(super) env: TestEnv,
    pub(super) recorder: JjRecorder,
    pub(super) store: PathBuf,
    roots: BTreeMap<String, PathBuf>,
    copied: Arc<Mutex<Vec<String>>>,
    tui: Option<Tui>,
    terminal: Terminal<TestBackend>,
}

impl Scenario {
    /// A repository with `default` and the named secondary workspaces.
    pub(super) fn with(workspaces: &[&'static str]) -> ScenarioBuilder {
        ScenarioBuilder {
            workspaces: workspaces.to_vec(),
            ahead: Vec::new(),
            hooks: Vec::new(),
            approved: false,
            failing_clipboard: false,
            select: None,
            warnings: Vec::new(),
            configure: None,
            default_stale: false,
        }
    }
}

impl ScenarioBuilder {
    /// Give `name` a described change with a file of its own, so it is ahead
    /// of `default` (a Close then merges it rather than detaching it).
    pub(super) fn ahead(mut self, name: &'static str) -> Self {
        self.ahead.push(name);
        self
    }

    /// Configure `[pre-start]` hooks, by name and command.
    pub(super) fn with_hooks(mut self, hooks: &[(&'static str, &'static str)]) -> Self {
        self.hooks.extend_from_slice(hooks);
        self
    }

    /// Record the configured hooks as already approved in the store.
    pub(super) fn with_approvals(mut self) -> Self {
        self.approved = true;
        self
    }

    /// A clipboard whose every copy fails.
    pub(super) fn failing_clipboard(mut self) -> Self {
        self.failing_clipboard = true;
        self
    }

    /// A config warning of `kind`, as config load would collect it.
    pub(super) fn with_config_warning(mut self, kind: hooks::WarningKind) -> Self {
        self.warnings.push(kind);
        self
    }

    /// Make `default` stale before the session's first refresh, from the
    /// first secondary workspace, as launch would find it: recorded, with
    /// no alert due.
    pub(super) fn default_stale(mut self) -> Self {
        self.default_stale = true;
        self
    }

    /// Configure the `App` before it is wrapped, after its first refresh.
    pub(super) fn configure(mut self, configure: fn(&mut App)) -> Self {
        self.configure = Some(configure);
        self
    }

    /// Select `name` in the list before the session starts.
    pub(super) fn selecting(mut self, name: &'static str) -> Self {
        self.select = Some(name);
        self
    }

    /// Start on the list.
    pub(super) fn start(self) -> Scenario {
        self.start_in(|_| Mode::List)
    }

    /// Start in the mode `seed` builds from the configured `App`.
    pub(super) fn start_in(self, seed: impl FnOnce(&App) -> Mode) -> Scenario {
        let (env, root, linked) = jj_repo_with_workspaces(&self.workspaces);
        let mut roots = BTreeMap::from([("default".to_string(), root.clone())]);
        for (name, path) in self.workspaces.iter().zip(&linked) {
            roots.insert((*name).to_string(), path.clone());
        }
        for name in &self.ahead {
            let path = &roots[*name];
            std::fs::write(path.join(format!("{name}.txt")), format!("{name} work\n")).unwrap();
            env.jj(path, &["describe", "--message", &format!("{name} work")]);
        }
        std::fs::create_dir_all(root.join(".ji")).unwrap();
        if self.default_stale {
            let editor = &linked[0];
            std::fs::write(root.join("f"), "v1\n").unwrap();
            env.jj(&root, &["status"]);
            std::fs::write(editor.join("f"), "v2\n").unwrap();
            env.jj(editor, &["status"]);
            env.jj(
                editor,
                &["restore", "--from", "@", "--into", "default@", "f"],
            );
        }

        let recorder = env.jj_recorder();
        let workspaces = roots.iter().map(|(name, path)| ws_at(name, path)).collect();
        let mut app = app_over_env(
            &root,
            workspaces,
            jujutsu::JjEnv::exact(recorder.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        let copied = if self.failing_clipboard {
            app.clipboard = Box::new(clipboard::FailingClipboard);
            Arc::default()
        } else {
            let recording = clipboard::RecordingClipboard::default();
            let copied = recording.copied();
            app.clipboard = Box::new(recording);
            copied
        };
        app.config.workspace_path = format!("{}/{{{{ bookmark }}}}", env.path().display());
        let store = env.tmp_dir().join("approvals.toml");
        if !self.hooks.is_empty() {
            for (name, command) in &self.hooks {
                app.config
                    .pre_start
                    .insert((*name).to_string(), (*command).to_string());
            }
            let identity = approvals::repo_identity(&app.ctx).unwrap();
            if self.approved {
                let mut stored = approvals::Approvals::default();
                stored.approve(&identity, self.hooks.iter().map(|(_, c)| (*c).to_string()));
                approvals::save(&stored, &store).unwrap();
            }
            app.approval_state = Some(ApprovalState {
                identity,
                store: store.clone(),
                unusable: None,
            });
        }
        for kind in self.warnings {
            app.config.warnings.push(hooks::TemplateWarning {
                context: "workspace-path".to_string(),
                pattern: "{{ zz }}".to_string(),
                kind,
            });
        }
        app.refresh();
        if self.default_stale {
            assert!(app.stale, "the fixture's `default` is stale");
            app.stale_alert_due = false;
        }
        if let Some(name) = self.select {
            app.workspace_list.select_by_name(name);
        }
        if let Some(configure) = self.configure {
            configure(&mut app);
        }
        let mode = seed(&app);
        Scenario {
            env,
            recorder,
            store,
            roots,
            copied,
            tui: Some(Tui::starting_in(app, mode)),
            terminal: Terminal::new(TestBackend::new(120, 40)).unwrap(),
        }
    }
}

impl Scenario {
    fn step(&mut self, f: impl FnOnce(Tui) -> Tui) -> &mut Self {
        let tui = self.tui.take().expect("the session is running");
        self.tui = Some(f(tui));
        self
    }

    /// Hand the session to a loop test; the scenario keeps the fixture.
    pub(super) fn take_tui(&mut self) -> Tui {
        self.tui.take().expect("the session is running")
    }

    pub(super) fn tui(&self) -> &Tui {
        self.tui.as_ref().expect("the session is running")
    }

    pub(super) fn mode(&self) -> &Mode {
        self.tui().mode()
    }

    pub(super) fn app(&self) -> &App {
        self.tui().app()
    }

    /// How the last key's or tick's step settled.
    pub(super) fn last_step(&self) -> Option<machine::StepKind> {
        self.app().last_step
    }

    /// A workspace's root, by name.
    pub(super) fn root(&self, name: &str) -> &Path {
        &self.roots[name]
    }

    /// What the clipboard received, oldest first.
    pub(super) fn copied(&self) -> Vec<String> {
        self.copied.lock().unwrap().clone()
    }

    /// Move the list's selection to `name`, as the arrow keys would.
    pub(super) fn select(&mut self, name: &str) -> &mut Self {
        for _ in 0..self.app().workspace_list.workspaces().len() {
            if selected_name(self.tui()) == name {
                return self;
            }
            self.press(KeyCode::Down);
        }
        assert_eq!(selected_name(self.tui()), name, "no row named {name}");
        self
    }

    pub(super) fn press(&mut self, code: KeyCode) -> &mut Self {
        self.press_key(key(code))
    }

    pub(super) fn press_key(&mut self, key: crossterm::event::KeyEvent) -> &mut Self {
        self.step(|tui| tui.handle_event(Event::Key(key)))
    }

    pub(super) fn type_text(&mut self, text: &str) -> &mut Self {
        for c in text.chars() {
            self.press(KeyCode::Char(c));
        }
        self
    }

    pub(super) fn event(&mut self, event: Event) -> &mut Self {
        self.step(|tui| tui.handle_event(event))
    }

    pub(super) fn tick(&mut self, tick: Tick) -> &mut Self {
        self.step(|tui| tui.tick(tick))
    }

    /// One poll of the worker, reading queued input from `events`.
    pub(super) fn poll(&mut self, events: &mut impl machine::EventSource) -> machine::Poll {
        let tui = self.tui.take().expect("the session is running");
        let (tui, poll) = tui.poll_worker(events);
        self.tui = Some(tui);
        poll.expect("the poll succeeds")
    }

    /// Poll the worker until the running job is joined; at most 10 s.
    pub(super) fn wait_worker(&mut self) -> &mut Self {
        self.step(await_job)
    }

    /// The screen as the loop would draw it now, one string per row.
    pub(super) fn screen(&mut self) -> Vec<String> {
        let tui = self.tui.as_mut().expect("the session is running");
        self.terminal.draw(|frame| tui.render(frame)).unwrap();
        let buf = self.terminal.backend().buffer();
        buf.content()
            .chunks(buf.area.width as usize)
            .map(|row| row.iter().map(ratatui::buffer::Cell::symbol).collect())
            .collect()
    }

    /// Whether any drawn row contains `text`.
    pub(super) fn shows(&mut self, text: &str) -> bool {
        self.screen().iter().any(|row| row.contains(text))
    }

    /// Workspace names jj has registered.
    pub(super) fn registered(&self) -> Vec<String> {
        registered_workspaces(&self.env, self.root("default"))
    }
}

/// The harness on its own: keys reach the real dialog, the job runs, and the
/// screen and the recorder see the result.
#[test]
fn a_scenario_creates_a_workspace_from_keys() {
    let mut s = Scenario::with(&[]).start();
    s.press(KeyCode::Char('n'));
    assert_eq!(s.last_step(), Some(machine::StepKind::Stay));
    assert!(matches!(s.mode(), Mode::Create(_)));
    s.type_text("feat").press(KeyCode::Enter);
    assert_eq!(s.last_step(), Some(machine::StepKind::Run));
    s.wait_worker();
    assert!(s.registered().contains(&"feat".to_string()));
    assert!(s.shows("feat"), "{:#?}", s.screen());
    assert_ne!(
        s.recorder.calls_with(&["workspace", "add"]),
        Vec::<Vec<String>>::new()
    );
}
