//! The TUI's state machine: what is on screen ([`Mode`]), what a key did
//! ([`Step`]), what a confirmation asks for ([`Intent`]) and what it became
//! ([`Outcome`]).
//!
//! Exactly one place changes the mode: [`owner::Tui`]. Its fields are private
//! to the `owner` module, so no other code, including the rest of this module,
//! can assign, take or mutably borrow the mode. Handlers return a [`Step`], a
//! confirmation commits an [`Intent`], and `App::resolve` turns the intent into
//! an [`Outcome`] that the owner installs once. A transition that would
//! overwrite the one before it in the same event cannot be written.

use super::bookmarks_dialog::BookmarksDialog;
use super::copy_dialog::CopyDialog;
use super::revision_picker::RevisionPicker;
use super::sync_dialog::SyncDialog;
use super::transfer_close_dialog::CloseDialog;
use super::{jujutsu, workspace_link};
use crossterm::event::Event;
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// How soon a second Ctrl-C at the working overlay must follow the first to
/// abandon the running operation.
pub(super) const ABANDON_WINDOW: Duration = Duration::from_secs(3);

use super::{
    CreateForm, PendingApproval, PendingForget, PendingHandoff, RemovePrompt, SelectedOperation,
    StatusLevel, UpdateStale,
};

pub(super) use owner::{Exit, Tui};

/// What is on screen. A variant with a payload owns what it shows, captured
/// when it opened; the other dialogs' data still lives in `App` fields, and
/// their variants name which of them is showing.
// One value, moved once per event; boxing each dialog would buy nothing and
// put a deref in every match.
#[allow(clippy::large_enum_variant)]
pub(super) enum Mode {
    List,
    Create(CreateForm),
    Close(CloseDialog),
    Sync(SyncDialog),
    ConfirmRemoveFiles(RemovePrompt),
    /// Confirm dropping this repository's registration of a broken workspace;
    /// the subject is `App::pending_forget`.
    ///
    /// `jj workspace forget` never touches the directory (jj documents that
    /// explicitly), but for every state except the empty-path one there *is* a
    /// directory, and it is not always this repository's, so the prompt names
    /// what is being deregistered and why before the keystroke that does it.
    ConfirmForget(PendingForget),
    /// Confirm the repository's unapproved hook commands before creating.
    ApproveHooks(PendingApproval),
    Copy(CopyDialog),
    Bookmarks(BookmarksDialog),
    Split(RevisionPicker),
    StaleAlert,
    UpdateStale(UpdateStale),
    /// The configuration's warnings, shown before Create; `resume` is the
    /// dialog they lead to.
    ConfigWarning {
        resume: CreateForm,
    },
    OpRestore(SelectedOperation),
    /// Confirm undo/redo if the scan cannot rule out intervening work.
    UndoRedoConfirm {
        is_redo: bool,
    },
    /// A background job is finishing before `under` can be shown: the user
    /// left the update-stale dialog while its diff ran. Keys are dropped.
    Working {
        label: &'static str,
        under: Box<Self>,
    },
}

/// What one key did.
pub(super) enum Step {
    /// Navigation or editing: this mode is installed next, which may be the
    /// one already showing or a dialog that was just opened.
    Stay(Mode),
    /// Navigation refused visibly: the notice is published and the mode
    /// installed.
    StayWith(Mode, Notice),
    /// The dialog was dismissed; the list is installed.
    Cancel,
    /// A confirmation. Only `App::resolve` consumes an intent.
    Commit(Intent),
}

/// Which way the last handled step settled: a test's record of the
/// transition a key took, read through `App::last_step`.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StepKind {
    Stay,
    StayWith,
    Cancel,
    /// A gated confirmation shown the stale alert instead of resolving.
    StaleGated,
    Run,
    Load,
    Ask,
    Report,
}

/// One per confirm key, carrying its dialog where the dialog has moved out of
/// `App`.
// Carries the same payloads as `Mode`, one value per confirmation.
#[allow(clippy::large_enum_variant)]
pub(super) enum Intent {
    Create(CreateForm),
    ApproveHooks(PendingApproval),
    /// `n`/`Esc` at the approval modal: back to the form it came from.
    DeclineHooks(PendingApproval),
    AcceptConfigWarnings {
        resume: CreateForm,
    },
    Sync(SyncDialog),
    CloseOrTransfer(CloseDialog),
    CopyCommands(CloseDialog),
    Copy(CopyDialog),
    CopyStatus,
    BookmarkBatch(BookmarksDialog),
    BookmarkCreate(BookmarksDialog),
    Split(RevisionPicker),
    RemoveFiles(RemovePrompt),
    KeepFiles(RemovePrompt),
    Forget(PendingForget),
    /// `d`: the background preview, not an operation.
    StartDiff(UpdateStale),
    UpdateStale(UpdateStale),
    SaveDiff(UpdateStale),
    SaveAllDiffs(UpdateStale),
    OpRestore(SelectedOperation),
    UndoRedoRequest {
        is_redo: bool,
    },
    UndoRedoConfirm {
        is_redo: bool,
    },
    ResolveStale,
}

impl Intent {
    /// Whether this confirmation shows the stale alert instead while
    /// `default` is stale: every repository or workspace mutation. The
    /// repairs, diff saves, finishing an already-run close, Forget, the copy
    /// intents and declining hooks stay available.
    pub(super) fn is_stale_gated(&self) -> bool {
        match self {
            Self::Create(_)
            | Self::ApproveHooks(_)
            | Self::AcceptConfigWarnings { .. }
            | Self::Sync(_)
            | Self::CloseOrTransfer(_)
            | Self::Split(_)
            | Self::BookmarkBatch(_)
            | Self::BookmarkCreate(_)
            | Self::OpRestore(_)
            | Self::UndoRedoRequest { .. }
            | Self::UndoRedoConfirm { .. } => true,
            Self::DeclineHooks(_)
            | Self::CopyCommands(_)
            | Self::Copy(_)
            | Self::CopyStatus
            | Self::RemoveFiles(_)
            | Self::KeepFiles(_)
            | Self::Forget(_)
            | Self::StartDiff(_)
            | Self::UpdateStale(_)
            | Self::SaveDiff(_)
            | Self::SaveAllDiffs(_)
            | Self::ResolveStale => false,
        }
    }
}

/// What a confirmation became. There is no "nothing happened" variant: a
/// committed intent either queues an effect, asks a follow-up question, or
/// says why it did neither.
pub(super) enum Outcome {
    /// Start `effect` as a job (Split: hand it to the loop) and install `then`
    /// under its working overlay.
    Run {
        effect: Box<PendingHandoff>,
        then: Mode,
    },
    /// Start a background job and install `then`, which stays interactive
    /// while the job runs.
    Load { job: DiffLoad, then: Mode },
    /// A follow-up prompt.
    Ask(Prompt),
    /// Publish `notice` and install `then`.
    Report { notice: Notice, then: Mode },
}

/// The follow-up prompts a confirmation can ask. Never the list.
// Carries the same payloads as `Mode`, one value per confirmation.
#[allow(clippy::large_enum_variant)]
pub(super) enum Prompt {
    Create(CreateForm),
}

impl Prompt {
    fn into_mode(self) -> Mode {
        match self {
            Self::Create(form) => Mode::Create(form),
        }
    }
}

/// A status message an outcome publishes. Never empty.
pub(super) struct Notice {
    text: String,
    level: StatusLevel,
    /// Added below the status rather than replacing it.
    appended: bool,
}

impl Notice {
    /// A notice that replaces the status. Empty text is replaced rather than
    /// published as a blank line, so a notice always says something.
    pub(super) fn new(text: String, level: StatusLevel) -> Self {
        let text = if text.trim().is_empty() {
            "the operation reported no details".to_string()
        } else {
            text
        };
        Self {
            text,
            level,
            appended: false,
        }
    }

    /// A notice added below the status, for an outcome about the status
    /// itself.
    pub(super) fn appended(text: String, level: StatusLevel) -> Self {
        Self {
            appended: true,
            ..Self::new(text, level)
        }
    }
}

/// The update-stale diff as a job: what its thread runs.
pub(super) struct DiffLoad {
    run: Box<dyn FnOnce(mpsc::Sender<jujutsu::StaleDiffMsg>, Arc<AtomicBool>) + Send + 'static>,
}

impl DiffLoad {
    /// The real diff of `ws`.
    pub(super) fn of(
        ctx: workspace_link::RepoContext,
        ws: workspace_link::AssessedWorkspace,
    ) -> Self {
        #[cfg(test)]
        if let Some(script) = scripted::take() {
            return Self { run: script };
        }
        Self {
            run: Box::new(move |tx, cancel| {
                jujutsu::stale_workspace_diff_threaded(ctx, ws, tx, cancel);
            }),
        }
    }
}

/// The tests' one seam into jobs, set on the thread that starts them: a
/// stand-in for the next diff a `d` starts (a barrier-controlled body instead
/// of the real diff), and a start gate for the next effect job.
#[cfg(test)]
pub(super) mod scripted {
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, mpsc};

    pub(in crate::tui) type Script =
        Box<dyn FnOnce(mpsc::Sender<crate::jujutsu::StaleDiffMsg>, Arc<AtomicBool>) + Send>;

    /// What the next effect job does before its `execute`.
    pub(in crate::tui) enum Gate {
        /// Wait until the sender sends or is dropped. A job cancelled while
        /// it waits (its `Tui` dropped) ends without running.
        Hold(mpsc::Receiver<()>),
        /// Panic with this message instead of running.
        Panic(&'static str),
        /// End without running or sending anything, as a thread that died
        /// without unwinding would.
        Vanish,
    }

    impl Gate {
        /// Whether the job goes on to run.
        pub(super) fn pass(self, cancel: &AtomicBool) -> bool {
            match self {
                Self::Hold(release) => loop {
                    match release.recv_timeout(std::time::Duration::from_millis(2)) {
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                                return false;
                            }
                        }
                        _ => return true,
                    }
                },
                Self::Panic(message) => panic!("{message}"),
                Self::Vanish => false,
            }
        }
    }

    thread_local! {
        static NEXT: std::cell::RefCell<Option<Script>> = const { std::cell::RefCell::new(None) };
        static GATE: std::cell::RefCell<Option<Gate>> = const { std::cell::RefCell::new(None) };
    }

    /// Run `script` as the next diff started on this thread.
    pub(in crate::tui) fn next_diff(script: Script) {
        NEXT.with(|next| *next.borrow_mut() = Some(script));
    }

    pub(super) fn take() -> Option<Script> {
        NEXT.with(|next| next.borrow_mut().take())
    }

    /// Pass the next effect job started on this thread through `gate`.
    pub(in crate::tui) fn gate_next_job(gate: Gate) {
        GATE.with(|next| *next.borrow_mut() = Some(gate));
    }

    pub(super) fn take_gate() -> Option<Gate> {
        GATE.with(|next| next.borrow_mut().take())
    }

    thread_local! {
        static DONE: std::cell::RefCell<Option<mpsc::Sender<()>>> =
            const { std::cell::RefCell::new(None) };
    }

    thread_local! {
        static FAIL_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Make the next job this thread spawns, effect or diff, fail to start.
    pub(in crate::tui) fn fail_next_spawn() {
        FAIL_SPAWN.with(|next| next.set(true));
    }

    pub(super) fn take_spawn_failure() -> Option<std::io::Error> {
        FAIL_SPAWN
            .with(|next| next.replace(false))
            .then(|| std::io::Error::other("zzspawn refused"))
    }

    /// Signal `done` once the next effect job this thread starts has sent
    /// its output.
    pub(in crate::tui) fn notify_when_done(done: mpsc::Sender<()>) {
        DONE.with(|next| *next.borrow_mut() = Some(done));
    }

    pub(super) fn take_done() -> Option<mpsc::Sender<()>> {
        DONE.with(|next| next.borrow_mut().take())
    }
}

/// Where the loop reads input: crossterm in production, a script in tests.
pub(super) trait EventSource {
    /// Whether an event is ready within `timeout`.
    fn poll(&mut self, timeout: Duration) -> io::Result<bool>;
    fn read(&mut self) -> io::Result<Event>;
}

/// The terminal's own input.
pub(super) struct TerminalEvents;

impl EventSource for TerminalEvents {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        crossterm::event::poll(timeout)
    }

    fn read(&mut self) -> io::Result<Event> {
        crossterm::event::read()
    }
}

/// What a worker poll found.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Poll {
    /// No job.
    Idle,
    /// The job is still running.
    Running,
    /// The job ended, queued input was drained, and the next mode is
    /// installed; draw before reading input. `repaint` asks for a full
    /// repaint first (after a worker panic).
    Settled { repaint: bool },
}

/// Background work the event loop schedules between events.
pub(super) enum Tick {
    /// Every iteration: the op-graph debounce.
    Frame,
    /// The periodic op-head poll saw movement (or a recovery to retry).
    OpHeadsMoved,
    /// The periodic op-head poll could not read the head.
    OpHeadsUnreadable,
    /// The 60 s staleness refresh.
    Staleness,
}

/// What background work is due after an event: the loop's cadence.
pub(super) trait Ticker {
    fn ticks(&mut self, tui: &Tui) -> Vec<Tick>;
}

/// The production cadence: a frame tick every iteration, the op-head poll
/// every 10th focused iteration (about once a second), and the staleness
/// refresh every 60 s. Nothing but the frame tick while the terminal is
/// unfocused (a full refresh follows `FocusGained`, so nothing is missed), or
/// while a job runs or an effect waits.
pub(super) struct Cadence {
    /// The op heads at the last poll that moved. `OpHeads`, not `OpHeadId`:
    /// this observes whatever state the repository is in, and divergence is
    /// a legitimate observation rather than a failure.
    last_op_head: Option<jujutsu::OpHeads>,
    polls: u32,
    last_staleness: std::time::Instant,
}

impl Cadence {
    pub(super) fn new(ctx: &workspace_link::RepoContext) -> Self {
        Self {
            last_op_head: jujutsu::read_op_heads(ctx).ok(),
            polls: 0,
            last_staleness: std::time::Instant::now(),
        }
    }
}

impl Ticker for Cadence {
    fn ticks(&mut self, tui: &Tui) -> Vec<Tick> {
        let mut ticks = vec![Tick::Frame];
        if !tui.app().terminal_focused || tui.busy() {
            return ticks;
        }
        self.polls += 1;
        if self.polls.is_multiple_of(10) {
            match jujutsu::read_op_heads(&tui.app().ctx) {
                Ok(now) => {
                    if super::poll_wants_refresh(
                        tui.app().dialog_open_block,
                        &now,
                        self.last_op_head.as_ref(),
                    ) {
                        self.last_op_head = Some(now);
                        ticks.push(Tick::OpHeadsMoved);
                    }
                }
                // Keep the prior baseline and surface the failure; the next
                // poll retries. Overwriting the baseline with "unknown" would
                // make the following successful read look like movement.
                Err(_) => ticks.push(Tick::OpHeadsUnreadable),
            }
        }
        if self.last_staleness.elapsed() >= Duration::from_mins(1) {
            self.last_staleness = std::time::Instant::now();
            ticks.push(Tick::Staleness);
        }
        ticks
    }
}

/// Run the TUI until it exits. The loop draws and resizes; the owner makes
/// every state change. Each iteration draws, exits if asked to with nothing
/// running, settles a finished job (drawing before any input), runs a due
/// Split handoff, reads at most one event, and ticks.
///
/// A fatal error (draw, read, repaint, a settling drain, a handoff) is
/// handled here, holding the `Tui` in every case: the terminal is restored,
/// the error reported, and only then is the job cancelled and joined. A job
/// can block indefinitely in a hook, and the user must be able to read the
/// diagnosis meanwhile. The returned `Err` has already been reported.
pub(super) fn run_loop<T: super::HandoffTerminal>(
    mut tui: Tui,
    terminal: &mut T,
    events: &mut impl EventSource,
    ticker: &mut impl Ticker,
    restore: &mut dyn FnMut(),
    report: &mut dyn FnMut(&io::Error),
) -> io::Result<Exit> {
    let mut fatal = |tui: Tui, e: io::Error| {
        restore();
        report(&e);
        drop(tui.shutdown());
        Err(e)
    };
    loop {
        if let Err(e) = terminal.draw_tui(&mut tui) {
            return fatal(tui, e);
        }
        // An exit action set before its effect ran waits for it: the loop
        // leaves only with nothing running and nothing queued.
        if tui.should_exit() {
            return Ok(tui.shutdown());
        }
        let (next, poll) = tui.poll_worker(events);
        tui = next;
        match poll {
            Err(e) => return fatal(tui, e),
            Ok(Poll::Settled { repaint }) => {
                if repaint && let Err(e) = terminal.repaint() {
                    return fatal(tui, e);
                }
                continue;
            }
            Ok(Poll::Idle | Poll::Running) => {}
        }
        if tui.handoff_due() {
            let (next, handed) = tui.run_handoff(terminal, events);
            tui = next;
            if let Err(e) = handed {
                return fatal(tui, e);
            }
            continue;
        }
        match events.poll(Duration::from_millis(100)) {
            Ok(true) => match events.read() {
                Ok(event) => {
                    tui = tui.handle_event(event);
                    // Abandoned: leave now, restoring the terminal and
                    // leaving the job unjoined; it may never end.
                    if tui.abandoning() {
                        restore();
                        return Ok(tui.abandon());
                    }
                }
                Err(e) => return fatal(tui, e),
            },
            Ok(false) => {}
            Err(e) => return fatal(tui, e),
        }
        for tick in ticker.ticks(&tui) {
            tui = tui.tick(tick);
        }
    }
}

/// Run `body` with a panic hook that restores the terminal before the
/// report, on the thread that installed it (the UI thread). A job thread's
/// panic writes nothing: the job's join carries its message to the worker
/// recovery, which reports it on screen, and the terminal stays raw.
///
/// On a normal return the previous hook is reinstalled. On a panic it stays:
/// `set_hook` must not be called from a panicking thread, and the process is
/// exiting.
pub(super) fn with_panic_hook<R>(
    restore: impl Fn() + Send + Sync + 'static,
    body: impl FnOnce() -> R,
) -> R {
    type Hook = dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static;
    let ui = std::thread::current().id();
    let previous: Arc<Box<Hook>> = Arc::new(std::panic::take_hook());
    let chained = previous.clone();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == ui {
            restore();
            chained(info);
        }
    }));
    let result = body();
    drop(std::panic::take_hook());
    std::panic::set_hook(Box::new(move |info| previous(info)));
    result
}

mod owner {
    use super::super::effect::{self, EffectOutput};
    use super::super::{Action, App, DialogBlock, PendingHandoff, StatusLevel};
    use super::super::{HandoffTerminal, workspace_link};
    use super::{DiffLoad, EventSource, Mode, Notice, Outcome, Poll, Step, Tick};
    use crate::jujutsu::StaleDiffMsg;
    use crossterm::event::Event;
    use ratatui::Frame;
    use std::fmt::Write as _;
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread::JoinHandle;
    use std::time::Duration;

    /// What the "Finishing diff…" overlay says while a cancelled diff winds
    /// down.
    const FINISHING_DIFF: &str = "Finishing diff…";

    /// What a job reports on.
    enum Work {
        /// The update-stale diff: progress, then its result.
        Diff(mpsc::Receiver<StaleDiffMsg>),
        /// A queued effect: one message, its output.
        Effect(mpsc::Receiver<EffectOutput>),
    }

    /// A background thread the TUI started, with the channel it reports on.
    /// The one slot in [`Tui`] holds at most one.
    struct Job {
        /// An `Option` because joining consumes it; [`Self::join`] takes it.
        handle: Option<JoinHandle<()>>,
        work: Work,
        cancel: Arc<AtomicBool>,
        /// The user left the dialog the job was for; its result is discarded.
        cancelling: bool,
    }

    impl Job {
        fn spawn_diff(load: DiffLoad) -> io::Result<Self> {
            #[cfg(test)]
            if let Some(e) = super::scripted::take_spawn_failure() {
                return Err(e);
            }
            let (tx, rx) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            let flag = cancel.clone();
            let handle = std::thread::Builder::new()
                .name("ji-stale-diff".to_string())
                .spawn(move || (load.run)(tx, flag))?;
            Ok(Self {
                handle: Some(handle),
                work: Work::Diff(rx),
                cancel,
                cancelling: false,
            })
        }

        fn spawn_effect(
            effect: PendingHandoff,
            ctx: workspace_link::RepoContext,
        ) -> io::Result<Self> {
            #[cfg(test)]
            if let Some(e) = super::scripted::take_spawn_failure() {
                return Err(e);
            }
            let (tx, rx) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            #[cfg(test)]
            let (gate, flag, done) = (
                super::scripted::take_gate(),
                cancel.clone(),
                super::scripted::take_done(),
            );
            let handle = std::thread::Builder::new()
                .name("ji-effect".to_string())
                .spawn(move || {
                    #[cfg(test)]
                    if let Some(gate) = gate
                        && !gate.pass(&flag)
                    {
                        return;
                    }
                    let _ = tx.send(effect::execute(effect, &ctx));
                    #[cfg(test)]
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                })?;
            Ok(Self {
                handle: Some(handle),
                work: Work::Effect(rx),
                cancel,
                cancelling: false,
            })
        }

        fn is_diff(&self) -> bool {
            matches!(self.work, Work::Diff(_))
        }

        fn cancel(&mut self) {
            self.cancel.store(true, Ordering::SeqCst);
            self.cancelling = true;
        }

        /// Give up on the thread: ask it to stop, and drop its handle without
        /// waiting. Only an abandon, which ends the process, does this.
        fn detach(&mut self) {
            self.cancel.store(true, Ordering::SeqCst);
            drop(self.handle.take());
        }

        /// Wait for the thread; `Err` carries a panic's message.
        fn join(&mut self) -> Result<(), String> {
            let Some(handle) = self.handle.take() else {
                return Ok(());
            };
            handle.join().map_err(|payload| {
                payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "the worker panicked".to_string())
            })
        }
    }

    /// Never detached: a `Tui` dropped with a job, on a UI-thread panic or
    /// an error return, cancels it and waits.
    impl Drop for Job {
        fn drop(&mut self) {
            self.cancel.store(true, Ordering::SeqCst);
            let _ = self.join();
        }
    }

    /// The sole owner of the mode and of the queued effect.
    ///
    /// Every state change goes through a consuming entry point that applies
    /// one transition and hands the `Tui` back. Reads are immutable; drawing
    /// is the one `&mut` entry point and cannot change the mode.
    pub(in crate::tui) struct Tui {
        mode: Mode,
        pending: Option<PendingHandoff>,
        job: Option<Job>,
        app: App,
        /// The errors the last settling published, until a key is handled.
        /// When the loop exits with an exit action right after a settling,
        /// they were drawn at most once, so they are reported after the
        /// terminal is restored.
        settled_errors: Vec<String>,
    }

    /// What outlives the TUI: the post-loop action and the context it is
    /// applied in.
    pub(in crate::tui) struct Exit {
        pub(in crate::tui) action: Option<Action>,
        pub(in crate::tui) ctx: workspace_link::RepoContext,
        /// Errors to report on stderr once the terminal is restored: those
        /// of a settling the session exited straight after.
        pub(in crate::tui) errors: Vec<String>,
    }

    impl Tui {
        pub(in crate::tui) fn new(app: App) -> Self {
            Self {
                mode: Mode::List,
                pending: None,
                job: None,
                app,
                settled_errors: Vec::new(),
            }
        }

        /// The only test seed: an App configured before it is wrapped, shown
        /// in `mode`. Everything after that happens through events.
        #[cfg(test)]
        pub(in crate::tui) fn starting_in(app: App, mode: Mode) -> Self {
            Self {
                mode,
                pending: None,
                job: None,
                app,
                settled_errors: Vec::new(),
            }
        }

        #[cfg(test)]
        pub(in crate::tui) fn mode(&self) -> &Mode {
            &self.mode
        }

        pub(in crate::tui) fn app(&self) -> &App {
            &self.app
        }

        #[cfg(test)]
        pub(in crate::tui) fn pending(&self) -> Option<&PendingHandoff> {
            self.pending.as_ref()
        }

        #[cfg(test)]
        pub(in crate::tui) fn job_active(&self) -> bool {
            self.job.is_some()
        }

        /// Whether a job runs or an effect waits. Repository I/O waits while
        /// either holds, so ji never runs two of its own jj workloads at once.
        pub(in crate::tui) fn busy(&self) -> bool {
            self.job.is_some() || self.pending.is_some()
        }

        /// Whether the loop may exit: an action was requested, no queued
        /// effect would be lost by leaving, and no job is running.
        pub(in crate::tui) fn should_exit(&self) -> bool {
            self.app.should_quit() && !self.busy()
        }

        /// Whether a Split waits for the terminal and nothing runs.
        pub(in crate::tui) fn handoff_due(&self) -> bool {
            self.job.is_none()
                && self
                    .pending
                    .as_ref()
                    .is_some_and(PendingHandoff::requires_terminal_handoff)
        }

        pub(in crate::tui) fn handle_event(self, event: Event) -> Self {
            let Self {
                mode,
                mut pending,
                mut job,
                mut app,
                mut settled_errors,
            } = self;
            if matches!(event, Event::Key(_)) {
                settled_errors.clear();
            }
            let mode = match event {
                Event::Key(key) if is_ctrl_c(&key) && job.is_some() => match mode {
                    Mode::Working { label, under } => {
                        arm_or_abandon(&mut app, label);
                        Mode::Working { label, under }
                    }
                    mode => {
                        let step = app.handle_key(key, mode);
                        settle(&mut app, &mut pending, &mut job, step)
                    }
                },
                Event::Key(key) => {
                    let step = app.handle_key(key, mode);
                    settle(&mut app, &mut pending, &mut job, step)
                }
                Event::Mouse(mouse) => match mode {
                    mode @ Mode::Working { .. } => mode,
                    mode => app.handle_mouse(mouse, mode),
                },
                focus @ (Event::FocusGained | Event::FocusLost) => {
                    note_focus(&mut app, &focus);
                    mode
                }
                _ => mode,
            };
            let mode = leave_running_diff(&mut job, mode);
            let mode = raise_due_alert(&mut app, pending.is_some() || job.is_some(), mode);
            Self {
                mode,
                pending,
                job,
                app,
                settled_errors,
            }
        }

        pub(in crate::tui) fn tick(self, tick: Tick) -> Self {
            let Self {
                mode,
                pending,
                mut job,
                mut app,
                settled_errors,
            } = self;
            // Repository I/O waits for any active job, the diff included, and
            // for a queued effect: the job's completion refreshes anyway.
            let busy = job.is_some() || pending.is_some();
            let mode = match tick {
                _ if busy => mode,
                Tick::Frame => {
                    if app.refresh_due {
                        app.refresh_due = false;
                        app.refresh();
                    }
                    app.maybe_fetch_op_graph();
                    mode
                }
                // An observation never preempts what is on screen: a stale
                // `default` makes the alert due, raised from the list.
                Tick::OpHeadsMoved => {
                    app.refresh();
                    app.probe_working_copy_stale(super::super::Origin::Session);
                    mode
                }
                Tick::OpHeadsUnreadable => {
                    app.block(DialogBlock::OpHeadUnavailable);
                    mode
                }
                Tick::Staleness => {
                    app.refresh_staleness();
                    mode
                }
            };
            let mode = leave_running_diff(&mut job, mode);
            let mode = raise_due_alert(&mut app, pending.is_some() || job.is_some(), mode);
            Self {
                mode,
                pending,
                job,
                app,
                settled_errors,
            }
        }

        /// Collect what the running job reported. A finished job is joined,
        /// its outcome settled, queued input drained, and the mode it leads
        /// to installed (`Settled`); a running one is never waited for.
        /// The `Tui` comes back with a drain error so the caller always
        /// holds it.
        pub(in crate::tui) fn poll_worker(
            self,
            events: &mut impl EventSource,
        ) -> (Self, io::Result<Poll>) {
            let Self {
                mut mode,
                mut pending,
                mut job,
                mut app,
                mut settled_errors,
            } = self;
            // Exit-bearing errors are this settling's own, not older lines.
            let mark = app.status.mark();
            let Some(running) = job.as_mut() else {
                let tui = Self {
                    mode,
                    pending,
                    job,
                    app,
                    settled_errors,
                };
                return (tui, Ok(Poll::Idle));
            };
            let repaint = match &running.work {
                Work::Diff(rx) => loop {
                    match rx.try_recv() {
                        Ok(StaleDiffMsg::Total(total)) => {
                            if let Mode::UpdateStale(update) = &mut mode {
                                update.progress = Some((0, total));
                            }
                        }
                        Ok(StaleDiffMsg::Checked(checked)) => {
                            if let Mode::UpdateStale(update) = &mut mode
                                && let Some((done, _)) = &mut update.progress
                            {
                                *done = checked;
                            }
                        }
                        Ok(StaleDiffMsg::Done(result)) => {
                            let joined = running.join().map(|()| Some(result));
                            let cancelled = running.cancelling;
                            job = None;
                            let (next, repaint) =
                                finish_diff(&mut app, &mut pending, mode, cancelled, joined);
                            mode = next;
                            break repaint;
                        }
                        Err(mpsc::TryRecvError::Empty) => {
                            let tui = Self {
                                mode,
                                pending,
                                job,
                                app,
                                settled_errors,
                            };
                            return (tui, Ok(Poll::Running));
                        }
                        Err(mpsc::TryRecvError::Disconnected) => {
                            // The expected end of a cancellation; any other
                            // disconnect means the thread died early.
                            let joined = running.join().map(|()| None);
                            let cancelled = running.cancelling;
                            job = None;
                            let (next, repaint) =
                                finish_diff(&mut app, &mut pending, mode, cancelled, joined);
                            mode = next;
                            break repaint;
                        }
                    }
                },
                Work::Effect(rx) => {
                    let output = match rx.try_recv() {
                        Ok(output) => Some(output),
                        Err(mpsc::TryRecvError::Empty) => {
                            let tui = Self {
                                mode,
                                pending,
                                job,
                                app,
                                settled_errors,
                            };
                            return (tui, Ok(Poll::Running));
                        }
                        Err(mpsc::TryRecvError::Disconnected) => None,
                    };
                    let joined = running.join();
                    job = None;
                    let under = match mode {
                        Mode::Working { under, .. } => *under,
                        mode => mode,
                    };
                    match (joined, output) {
                        (Ok(()), Some(output)) => {
                            mode = effect::apply(&mut app, output).unwrap_or(under);
                            false
                        }
                        (Err(panic), _) => {
                            mode = recover(
                                &mut app,
                                &mut pending,
                                format!("the operation stopped unexpectedly: {panic}"),
                            );
                            true
                        }
                        (Ok(()), None) => {
                            mode = recover(
                                &mut app,
                                &mut pending,
                                "the operation stopped without a result".to_string(),
                            );
                            true
                        }
                    }
                }
            };
            // Keys typed while the job ran, or during its settling work, were
            // typed at a screen that is no longer the one about to be drawn.
            if let Err(e) = drain_input(&mut app, events) {
                let tui = Self {
                    mode,
                    pending,
                    job,
                    app,
                    settled_errors,
                };
                return (tui, Err(e));
            }
            // An effect queued behind a cancelled diff starts now.
            let mode = start_pending(&mut app, &mut pending, &mut job, mode);
            let mode = raise_due_alert(&mut app, pending.is_some() || job.is_some(), mode);
            settled_errors = app.status.errors_since(mark);
            // An armed abandon belonged to the job that just settled.
            app.abandon_armed = None;
            let tui = Self {
                mode,
                pending,
                job,
                app,
                settled_errors,
            };
            (tui, Ok(Poll::Settled { repaint }))
        }

        /// Run a queued Split, which surrenders the terminal, and install the
        /// mode it leads to. Nothing else is run here: every other effect is
        /// a job. The `Tui` comes back with the error so the caller always
        /// holds it.
        pub(in crate::tui) fn run_handoff(
            self,
            terminal: &mut impl HandoffTerminal,
            events: &mut impl EventSource,
        ) -> (Self, io::Result<()>) {
            let Self {
                mode,
                mut pending,
                job,
                mut app,
                mut settled_errors,
            } = self;
            // An effect waits for the job slot: it never runs alongside a job.
            let effect = match pending.take() {
                Some(effect) if job.is_none() && effect.requires_terminal_handoff() => Some(effect),
                other => {
                    pending = other;
                    None
                }
            };
            let Some(effect) = effect else {
                let tui = Self {
                    mode,
                    pending,
                    job,
                    app,
                    settled_errors,
                };
                return (tui, Ok(()));
            };
            let mark = app.status.mark();
            // Checked before the terminal is surrendered, so a refusal shows
            // where the user is looking and no editor opens for it.
            if let Err(e) = crate::mutation_rev::refuse_id_shaped_refs(&app.ctx) {
                publish(
                    &mut app,
                    Notice::new(format!("split: {e:#}"), StatusLevel::Error),
                );
                settled_errors = app.status.errors_since(mark);
                let drained = drain_input(&mut app, events);
                let tui = Self {
                    mode,
                    pending,
                    job,
                    app,
                    settled_errors,
                };
                return (tui, drained);
            }
            let result = (|| {
                terminal.leave_for_subprocess()?;
                let output = effect::execute(effect, &app.ctx);
                terminal.resume_after_subprocess()?;
                Ok(output)
            })();
            let (mode, result) = match result {
                Ok(output) => {
                    // Focus reporting was off during the handoff.
                    app.terminal_focused = true;
                    let mode = effect::apply(&mut app, output).unwrap_or(mode);
                    let mode = raise_due_alert(&mut app, pending.is_some() || job.is_some(), mode);
                    settled_errors = app.status.errors_since(mark);
                    let drained = drain_input(&mut app, events);
                    (mode, drained)
                }
                Err(e) => (mode, Err(e)),
            };
            let tui = Self {
                mode,
                pending,
                job,
                app,
                settled_errors,
            };
            (tui, result)
        }

        pub(in crate::tui) fn render(&mut self, frame: &mut Frame) {
            self.app.draw(frame, &self.mode);
        }

        /// Whether a second Ctrl-C asked to leave without the running job.
        pub(in crate::tui) fn abandoning(&self) -> bool {
            matches!(self.app.action, Some(Action::Abandon { .. }))
        }

        /// Leave with the job still running: its thread is detached, not
        /// joined, because it may never end. Only for [`Action::Abandon`],
        /// after which `run` interrupts the process group.
        pub(in crate::tui) fn abandon(mut self) -> Exit {
            if let Some(job) = self.job.as_mut() {
                job.detach();
            }
            Exit {
                action: self.app.action.take(),
                ctx: self.app.ctx.clone(),
                errors: Vec::new(),
            }
        }

        pub(in crate::tui) fn shutdown(self) -> Exit {
            // Dropping a job cancels and joins it.
            drop(self.job);
            let errors = match self.app.action {
                Some(Action::Quit) | None => Vec::new(),
                Some(_) => self.settled_errors,
            };
            Exit {
                action: self.app.action,
                ctx: self.app.ctx,
                errors,
            }
        }
    }

    /// The stale alert, when one is due, raised only from the list with
    /// nothing running or queued: it never preempts a dialog, a prompt or an
    /// operation's outcome.
    fn raise_due_alert(app: &mut App, busy: bool, mode: Mode) -> Mode {
        if matches!(mode, Mode::List) && !busy && app.stale_alert_due {
            app.stale_alert_due = false;
            return Mode::StaleAlert;
        }
        mode
    }

    /// Ctrl-C, which raw mode delivers as a key rather than a signal.
    fn is_ctrl_c(key: &crossterm::event::KeyEvent) -> bool {
        key.code == crossterm::event::KeyCode::Char('c')
            && key
                .modifiers
                .contains(crossterm::event::KeyModifiers::CONTROL)
    }

    /// A Ctrl-C at the working overlay: the first arms the abandon and says
    /// so; a second within [`super::ABANDON_WINDOW`] abandons the operation.
    fn arm_or_abandon(app: &mut App, label: &'static str) {
        let now = std::time::Instant::now();
        match app.abandon_armed {
            Some(armed) if now.duration_since(armed) <= super::ABANDON_WINDOW => {
                app.action = Some(Action::Abandon { label });
            }
            _ => {
                app.abandon_armed = Some(now);
                publish(
                    app,
                    Notice::new(
                        format!("press Ctrl-C again to abandon {label}"),
                        StatusLevel::Warning,
                    ),
                );
            }
        }
    }

    /// Focus events update `terminal_focused`; regaining focus asks for a
    /// refresh, which waits for a frame tick with nothing running.
    fn note_focus(app: &mut App, event: &Event) {
        match event {
            Event::FocusGained => {
                app.terminal_focused = true;
                app.refresh_due = true;
            }
            Event::FocusLost => app.terminal_focused = false,
            _ => {}
        }
    }

    /// Drop the input queued while a job ran: it was typed at a screen that
    /// is no longer the one about to be drawn. Focus is still noted. Nothing
    /// here runs repository work.
    fn drain_input(app: &mut App, events: &mut impl EventSource) -> io::Result<()> {
        while events.poll(Duration::ZERO)? {
            note_focus(app, &events.read()?);
        }
        Ok(())
    }

    /// The one rule for a running diff: it belongs to the update-stale
    /// dialog. Any transition that leaves the dialog cancels it, and the
    /// destination waits behind the "Finishing diff…" overlay until the job is
    /// joined, so nothing the destination does overlaps it.
    fn leave_running_diff(job: &mut Option<Job>, mode: Mode) -> Mode {
        match job {
            Some(running)
                if running.is_diff()
                    && !running.cancelling
                    && !matches!(mode, Mode::UpdateStale(_)) =>
            {
                running.cancel();
                Mode::Working {
                    label: FINISHING_DIFF,
                    under: Box::new(mode),
                }
            }
            _ => mode,
        }
    }

    /// A worker died, possibly after a partial mutation: nothing waiting
    /// behind it is started, cached state is refreshed rather than trusted,
    /// and the failure is published last.
    fn recover(app: &mut App, pending: &mut Option<PendingHandoff>, failure: String) -> Mode {
        let mut notice = failure;
        if let Some(effect) = pending.take() {
            let _ = write!(notice, "; {} was not run", effect.working_label());
        }
        app.clear_status();
        app.refresh();
        app.append_status(notice, StatusLevel::Error);
        Mode::List
    }

    /// Install what a joined diff leads to, and whether the screen needs a
    /// full repaint. `joined` is the thread's join: `Ok(Some(result))` when
    /// it reported, `Ok(None)` when it ended without reporting, `Err` with a
    /// panic's message.
    fn finish_diff(
        app: &mut App,
        pending: &mut Option<PendingHandoff>,
        mode: Mode,
        cancelled: bool,
        joined: Result<Option<anyhow::Result<crate::jujutsu::StaleDiff>>, String>,
    ) -> (Mode, bool) {
        let failure = match joined {
            Err(panic) => format!("the diff stopped unexpectedly: {panic}"),
            Ok(None) if !cancelled => "the diff stopped without a result".to_string(),
            // A cancelled job's output is discarded, success or error.
            Ok(_) if cancelled => {
                let mode = match mode {
                    Mode::Working { under, .. } => *under,
                    mode => mode,
                };
                return (mode, false);
            }
            Ok(Some(Ok(diff))) => {
                let mode = match mode {
                    Mode::UpdateStale(mut update) => {
                        update.progress = None;
                        update.diff = Some(super::super::UpdateStaleDiffDialog::new(
                            &diff,
                            &update.target,
                        ));
                        Mode::UpdateStale(update)
                    }
                    mode => mode,
                };
                return (mode, false);
            }
            Ok(Some(Err(e))) => {
                // Reported rather than dropped: the worker revalidates the
                // workspace, so silence here could swallow "this directory is
                // no longer yours".
                app.set_status(format!("Diff failed: {e:#}"), StatusLevel::Error);
                let mode = match mode {
                    Mode::UpdateStale(mut update) => {
                        update.progress = None;
                        Mode::UpdateStale(update)
                    }
                    mode => mode,
                };
                return (mode, false);
            }
            Ok(None) => unreachable!("covered by the guarded arms above"),
        };
        (recover(app, pending, failure), true)
    }

    /// Start the queued effect as a job when the slot is free, behind its
    /// working overlay. A Split is left for the loop's handoff step. A spawn
    /// failure is reported and the effect dropped.
    fn start_pending(
        app: &mut App,
        pending: &mut Option<PendingHandoff>,
        job: &mut Option<Job>,
        mode: Mode,
    ) -> Mode {
        if job.is_some() {
            return mode;
        }
        match pending.take() {
            None => mode,
            Some(effect) if effect.requires_terminal_handoff() => {
                *pending = Some(effect);
                mode
            }
            // A gated effect waiting behind a job is dropped if `default`
            // went stale meanwhile.
            Some(effect) if app.stale && effect.is_stale_gated() => {
                publish(
                    app,
                    Notice::new(
                        format!(
                            "{} was not run: the default workspace is stale",
                            effect.working_label()
                        ),
                        StatusLevel::Warning,
                    ),
                );
                app.stale_alert_due = false;
                Mode::StaleAlert
            }
            Some(effect) => {
                let label = effect.working_label();
                match Job::spawn_effect(effect, app.ctx.clone()) {
                    Ok(started) => {
                        *job = Some(started);
                        Mode::Working {
                            label,
                            under: Box::new(mode),
                        }
                    }
                    Err(e) => {
                        publish(
                            app,
                            Notice::new(
                                format!("{label}: could not start: {e}"),
                                StatusLevel::Error,
                            ),
                        );
                        mode
                    }
                }
            }
        }
    }

    /// Turn one step into the next mode, starting its effect or publishing
    /// its notice on the way.
    fn settle(
        app: &mut App,
        pending: &mut Option<PendingHandoff>,
        job: &mut Option<Job>,
        step: Step,
    ) -> Mode {
        match step {
            Step::Stay(mode) => {
                #[cfg(test)]
                record(app, super::StepKind::Stay);
                mode
            }
            Step::StayWith(mode, notice) => {
                #[cfg(test)]
                record(app, super::StepKind::StayWith);
                publish(app, notice);
                mode
            }
            Step::Cancel => {
                #[cfg(test)]
                record(app, super::StepKind::Cancel);
                Mode::List
            }
            // A gated confirmation while `default` is stale shows the alert.
            Step::Commit(intent) if app.stale && intent.is_stale_gated() => {
                #[cfg(test)]
                record(app, super::StepKind::StaleGated);
                Mode::StaleAlert
            }
            Step::Commit(intent) => match app.resolve(intent) {
                Outcome::Run { effect, then } => {
                    #[cfg(test)]
                    record(app, super::StepKind::Run);
                    // An effect waits only behind a job, and while a job runs
                    // the mode is the dialog that owns it or `Working`,
                    // neither of which can commit another effect.
                    debug_assert!(pending.is_none(), "an effect is already queued");
                    // Unreachable today; in a release build a second effect
                    // is refused visibly rather than replacing the first.
                    if let Some(queued) = pending.as_ref() {
                        publish(
                            app,
                            Notice::new(
                                format!(
                                    "{} was not started: {} is still waiting to run",
                                    effect.working_label(),
                                    queued.working_label()
                                ),
                                StatusLevel::Error,
                            ),
                        );
                        return then;
                    }
                    *pending = Some(*effect);
                    start_pending(app, pending, job, then)
                }
                Outcome::Load { job: load, then } => {
                    #[cfg(test)]
                    record(app, super::StepKind::Load);
                    debug_assert!(job.is_none(), "a job is already running");
                    // Unreachable today; in a release build the diff is
                    // refused visibly rather than cancelling and joining the
                    // running job on the UI thread.
                    if job.is_some() {
                        publish(
                            app,
                            Notice::new(
                                "the diff was not started: another operation is running"
                                    .to_string(),
                                StatusLevel::Error,
                            ),
                        );
                        return then;
                    }
                    match Job::spawn_diff(load) {
                        Ok(started) => {
                            *job = Some(started);
                            match then {
                                Mode::UpdateStale(mut update) => {
                                    update.progress = Some((0, 0));
                                    Mode::UpdateStale(update)
                                }
                                mode => mode,
                            }
                        }
                        Err(e) => {
                            publish(
                                app,
                                Notice::new(
                                    format!("could not start the diff: {e}"),
                                    StatusLevel::Error,
                                ),
                            );
                            then
                        }
                    }
                }
                Outcome::Ask(prompt) => {
                    #[cfg(test)]
                    record(app, super::StepKind::Ask);
                    prompt.into_mode()
                }
                Outcome::Report { notice, then } => {
                    #[cfg(test)]
                    record(app, super::StepKind::Report);
                    publish(app, notice);
                    then
                }
            },
        }
    }

    #[cfg(test)]
    fn record(app: &mut App, kind: super::StepKind) {
        app.last_step = Some(kind);
    }

    fn publish(app: &mut App, notice: Notice) {
        if notice.appended {
            app.append_status(notice.text, notice.level);
        } else {
            app.set_status(notice.text, notice.level);
        }
    }
}
