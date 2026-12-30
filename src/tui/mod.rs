mod bookmarks_dialog;
mod clipboard;
mod cmd_spans;
mod copy_dialog;
mod create_dialog;
mod dialog_common;
mod dialog_info;
mod effect;
mod field_view;
mod graph_pane;
mod key_hints;
mod line_edit;
mod machine;
mod op_log_pane;
mod revision_picker;
mod status;
mod sync_dialog;
mod transfer_close_dialog;
mod update_stale_dialog;
mod workspace_list;

use crate::jujutsu::{OpHeadId, OpHeads};
use crate::{
    action_history, approvals, commands, config, hooks, jj_utils, jujutsu, shell, workspace_link,
};
use anyhow::{Context, Result};
use crossterm::event::{
    DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture, KeyCode,
    KeyEventKind, MouseButton, MouseEventKind,
};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use dialog_common::{Footer, FooterKey, TargetWorkspace};
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use transfer_close_dialog::{CloseDialog, DialogIntent, Operation};

use bookmarks_dialog::{BookmarksDialog, BookmarksSubject};
use clipboard::Clipboard;
use copy_dialog::CopyDialog;
use create_dialog::CreateDialog;
use graph_pane::GraphPane;
use machine::{Intent, Mode, Notice, Outcome, Prompt, Step, Tui};
use revision_picker::RevisionPicker;
use status::{StatusLevel, StatusStack};
use sync_dialog::SyncDialog;
use update_stale_dialog::UpdateStaleDiffDialog;
use workspace_list::WorkspaceList;

/// Build a position annotation for a bookmark based on its `change_id`.
///
/// - `@`  if at the workspace working copy
/// - `@-` if at the parent of the working copy (next revision in the chain)
/// - `^`  if at the head of the revision chain (`revisions[0]`)
///
/// Fixed-width 4-char annotation: `^@  `, `^   `, ` @  `, ` @- `, `    `.
fn bookmark_annotation(
    bm_change_id: &str,
    is_at_head: bool,
    ws_change_id: &str,
    revisions: &[jujutsu::RevisionInfo],
) -> String {
    let head_char = if is_at_head { "^" } else { " " };

    let wc_part = if ws_change_id == bm_change_id {
        "@"
    } else {
        let wc_idx = revisions.iter().position(|r| ws_change_id == r.change_id);
        if let Some(idx) = wc_idx
            && idx + 1 < revisions.len()
            && bm_change_id == revisions[idx + 1].change_id
        {
            "@-"
        } else {
            ""
        }
    };

    format!("{head_char}{wc_part:<3}")
}

/// Where this repository's hook approvals live: the repository identity and
/// the store path, resolved once at startup. The store itself is read by each
/// Create confirmation's job, so an approval persisted earlier in the session
/// is not asked for again, a withdrawn one is, and a repaired store is read.
/// `None` when the repository configures no hooks: identity is resolved
/// lazily, and a repository with no hooks never needs one.
#[derive(Clone)]
struct ApprovalState {
    identity: String,
    store: PathBuf,
    /// Why the identity or the store path could not be resolved: creation
    /// with hooks fails closed rather than running them unapproved.
    unusable: Option<String>,
}

/// The broken workspace `Mode::ConfirmForget` is asking about, captured when
/// the prompt opened.
struct PendingForget {
    name: String,
    /// Empty exactly when jj could not resolve the root.
    path: PathBuf,
    /// The one-line reason, as rendered in the list.
    reason: String,
}

/// What `Mode::ConfirmRemoveFiles` asks about once a close has run.
struct RemovePrompt {
    name: String,
    /// The workspace directory, retained by close before it forgot the
    /// workspace. The prompt sits between the decision and the deletion, so
    /// what is held has to be able to prove the pathname still leads to the
    /// same directory.
    dir: workspace_link::RetainedDir,
    /// Close's pre-forget decision that it needs a follow-up `cd`.
    closes_current: bool,
}

/// The Create dialog and the source it creates from, captured when it
/// opened. The source is never re-read from the list selection, which a
/// background rebuild can move while the dialog is open.
struct CreateForm {
    dialog: CreateDialog,
    source: commands::create::SourceExpectation,
}

/// The operation `Mode::OpRestore` asks about, captured when `R` was pressed
/// on it in the op log.
struct SelectedOperation {
    id: OpHeadId,
    description: String,
}

/// The update-stale dialog: the workspace it updates, its diff's progress
/// while one runs, and the diff once delivered.
///
/// The target is the assessed handle rather than a name and a path: the
/// actions it feeds are deferred to the drain, and every one of them reads or
/// writes inside that workspace. The running diff's channel belongs to its
/// job, not to the dialog.
struct UpdateStale {
    target: workspace_link::AssessedWorkspace,
    progress: Option<(usize, usize)>,
    diff: Option<UpdateStaleDiffDialog>,
}

/// A creation waiting on the approval modal.
struct PendingApproval {
    params: commands::create::CreateParamsOwned,
    /// Exactly the templates shown on screen: deduplicated by template, since
    /// the same command under two names is one question.
    unapproved: Vec<approvals::HookCommand>,
    /// The form the creation came from, handed back when the user declines.
    /// Boxed: it would otherwise dominate the size of every enum carrying this.
    form: Box<CreateForm>,
}

#[derive(PartialEq)]
enum Focus {
    Workspaces,
    Graph,
}

#[derive(Debug, PartialEq)]
enum LeftPanel {
    Workspaces,
    OpLog,
}

/// Why mutating dialogs are refused to open (their list-derived data may be
/// pre-snapshot). Carries its own severity so the status line colors the
/// "— retry" message correctly.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DialogBlock {
    /// The staleness probe loop hit its cap while the repo changed rapidly: a
    /// transient, retryable condition.
    ProbeIncomplete,
    /// `list_workspaces` failed (a pre-execution failure).
    WorkspaceListUnavailable,
    /// Whether some workspace is attached to this repository could not be
    /// determined (an I/O error that is neither absence nor a non-directory).
    ///
    /// Not the same thing as broken: a broken workspace is positively
    /// established and gets a marker, while this one is unknown, so it is
    /// unmarked and fails closed instead.
    AttachmentUndetermined,
    /// The repository's operation head could not be established.
    ///
    /// Outranks every other block, including `AttachmentUndetermined`, because
    /// the op head is the baseline each of the others is *measured against*: a
    /// dialog opened without one has no freshness gate at all, so there is
    /// nothing for a lower-priority finding to qualify.
    OpHeadUnavailable,
}

/// What a list rebuild achieved.
///
/// A rebuild installs *two* things, the workspace list and the freshness
/// baseline derived from the op head read just before the list query, and the
/// two can fail independently. A `bool` would report an unreadable op head as
/// a list problem, under the same block as a condition that does not
/// invalidate the baseline.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RebuildOutcome {
    /// Both halves installed.
    Rebuilt,
    /// `list_workspaces` failed; the prior list stands.
    ListUnavailable,
    /// The op head could not be read, so neither half was installed. The
    /// previous list *and* the previous baseline both stay.
    OpHeadUnavailable,
}

impl DialogBlock {
    fn reason(self) -> &'static str {
        match self {
            Self::ProbeIncomplete => "workspace probe incomplete (repo changing rapidly)",
            Self::WorkspaceListUnavailable => "workspace list unavailable",
            Self::AttachmentUndetermined => {
                "could not determine whether every workspace belongs to this repository"
            }
            Self::OpHeadUnavailable => {
                "could not read this repository's operation head — the freshness baseline \
                 every check is measured against"
            }
        }
    }

    fn level(self) -> StatusLevel {
        match self {
            Self::ProbeIncomplete => StatusLevel::Warning,
            Self::WorkspaceListUnavailable
            | Self::AttachmentUndetermined
            | Self::OpHeadUnavailable => StatusLevel::Error,
        }
    }

    /// Which block survives when several conditions hold at once.
    ///
    /// A single `Option<DialogBlock>` needs a defined precedence or the last
    /// writer wins: `refresh` sets `ProbeIncomplete`/`WorkspaceListUnavailable`
    /// *after* the assessment that can raise `AttachmentUndetermined`, and
    /// erasing an unresolved identity question with a transient probe notice
    /// would let a mutating dialog open against a workspace ji cannot vouch for.
    fn priority(self) -> u8 {
        match self {
            Self::OpHeadUnavailable => 3,
            Self::AttachmentUndetermined => 2,
            Self::WorkspaceListUnavailable => 1,
            Self::ProbeIncomplete => 0,
        }
    }
}

/// The status lines the last assessment installed, plus the whole stack right
/// after installing them. Both halves are needed: the lines say whether the
/// findings changed, the stack says whether the message is still the only thing
/// on screen.
struct AssessmentStatus {
    lines: String,
    stack: String,
}

/// What one staleness-probe pass established.
///
/// Three outcomes rather than one list of stale names, because the probe
/// assesses each root first and the two non-stale answers are not the same:
/// `broken` is positive proof that a workspace is not this repository's, while
/// `undetermined` is an unanswerable question that must fail closed.
#[derive(Default)]
struct ProbeOutcome {
    stale: Vec<String>,
    broken: Vec<(String, workspace_link::WorkspaceIssue)>,
    /// Workspace name → why its attachment could not be decided.
    undetermined: BTreeMap<String, String>,
    /// What the default workspace's probe found, when it ran.
    default_observed: Option<jujutsu::StaleProbe>,
}

/// Where a staleness observation came from. Launch records it without
/// making the alert due: the alert's only exits are update and quit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Launch,
    Session,
}

struct App {
    focus: Focus,
    workspace_list: WorkspaceList,
    graph_pane: GraphPane,
    /// Where the hook approvals live. See [`ApprovalState`].
    approval_state: Option<ApprovalState>,
    /// Where Copy, status `p` and Close's `c` copy to. Injected, so tests
    /// never touch the host's clipboard.
    clipboard: Box<dyn Clipboard>,
    config: config::Config,
    /// Anchored once, before raw mode, and threaded into every command this
    /// session runs. Re-anchoring at each dispatch would let one session's
    /// commands act on different repositories.
    ///
    /// It is also the sole provider of the repo root: `ctx.root()`, never a
    /// `repo_root` field beside it. A second copy would let one part of a
    /// session assess against the context and another act on the field.
    ctx: workspace_link::RepoContext,
    /// The two directories the post-close `cd` acts on, retained before raw
    /// mode and therefore before this session mutated anything. See
    /// [`CloseCdDirs`].
    close_cd: CloseCdDirs,
    repo_name: String,
    action: Option<Action>,
    /// Whether the working copy is currently stale.
    stale: bool,
    /// A session observation found `default` stale and the alert has not been
    /// raised for it yet. Raised from the list, with nothing running.
    stale_alert_due: bool,
    /// How many job outputs `effect::apply` received carrying the typed
    /// refusal for a stale `default`: what tests read to tell that refusal
    /// from the follow-up refresh's own observation of the same staleness.
    #[cfg(test)]
    typed_stale_refusals: usize,
    /// When a Ctrl-C at the working overlay armed the abandon: a second one
    /// within [`machine::ABANDON_WINDOW`] abandons the operation.
    abandon_armed: Option<std::time::Instant>,
    /// How the last step a key or tick produced settled.
    #[cfg(test)]
    last_step: Option<machine::StepKind>,
    /// Reason `refresh` could not guarantee post-snapshot workspace-list data
    /// (probe-loop cap hit, or the list rebuild failed). While `Some`,
    /// mutating dialogs (sync/close/transfer) refuse to open and surface the
    /// reason, because their list-derived data could be stale/pre-snapshot.
    dialog_open_block: Option<DialogBlock>,
    /// Workspaces positively established as not usable as workspaces of this
    /// repository, keyed by name. Rebuilt wholesale by
    /// [`App::reassess_workspaces`], so a repaired workspace leaves it.
    ///
    /// This is the authoritative copy; `WorkspaceList` keeps a rendered
    /// one-line projection of it. An *indeterminate* assessment never lands
    /// here; it raises `DialogBlock::AttachmentUndetermined`.
    broken: HashMap<String, workspace_link::WorkspaceIssue>,
    /// Workspace name → why its attachment could not be decided, from the most
    /// recent assessment. Kept rather than reported on the spot so the status
    /// line can be recomposed idempotently ([`App::assessment_status`]) and so
    /// [`App::ws_probe_paths`] can keep an unclassifiable root away from the
    /// live probe.
    undetermined: BTreeMap<String, String>,
    /// Why the last default-workspace staleness probe was refused, if it was.
    /// Composed into the assessment status rather than appended where it
    /// happens, because that site runs on every op-head change and would
    /// otherwise stack the same refusal forever.
    wc_probe_refusal: Option<String>,
    /// What the last assessment put on the status line, and the whole stack as
    /// it stood immediately afterwards. See [`App::sync_assessment_status`]:
    /// the pair distinguishes "still on screen, unchanged" from "something
    /// replaced it", so the status is neither restated nor trampled.
    assessment_status: Option<AssessmentStatus>,
    /// Op head captured at the end of the most recent `refresh()`, after its
    /// probe-loop snapshot and final list rebuild and before the open handlers
    /// read any list-derived dialog data. Used as the dialog freshness baseline so
    /// the execute gate's op-head comparison represents the list data's
    /// freshness (baseline <= data freshness ⇒ an external op in the dialog-open
    /// window is detected by the gate, never masked).
    /// `None` when the read failed, which is *not* the same as an unchanged
    /// repository.
    fresh_op_head: Option<OpHeadId>,
    /// Op head at the last staleness probe (the `refresh()` loop or
    /// `refresh_staleness`). `refresh_staleness` skips its live (snapshotting)
    /// probe when the head has not moved since: a workspace can only become
    /// jj-stale via an operation, and every operation moves the op head, so an
    /// unchanged head means no new staleness is possible. Keeps the periodic /
    /// selection polls from snapshotting an idle repo's pending edits.
    /// `OpHeads`, not `OpHeadId`: this gate asks "has the repository moved since
    /// the last probe", which a divergent head set answers as well as a singular
    /// one. A singular type would make every poll fall through and run the
    /// live, snapshotting probe for as long as divergence persisted.
    last_stale_probe_op_head: Option<OpHeads>,
    /// Error message from a failed update-stale attempt.
    stale_error: Option<String>,
    /// Transient status/error messages with severity (rendered as stacked
    /// lines; the STATUS marker follows the most-severe level present).
    status: StatusStack,
    /// Whether the help pane is shown instead of the graph.
    show_help: bool,
    /// Last time staleness was polled due to selection change.
    last_selection_stale_poll: std::time::Instant,
    /// Whether the terminal window has focus.
    terminal_focused: bool,
    /// A refresh was asked for (the terminal regained focus) while a job ran
    /// or before its outcome was drawn; it runs at the next frame tick with
    /// no job active and nothing queued.
    refresh_due: bool,
    /// Cached height of the graph pane for scroll calculations.
    graph_visible_height: u16,
    /// Cached terminal size for mouse hit-testing in dialogs.
    terminal_area: Rect,
    /// The area above the status lines, as last drawn: where the Create
    /// dialog draws and hit-tests, so a refusal's reason stays readable.
    content_area: Rect,
    /// Cached panel areas for mouse hit-testing.
    workspace_area: Rect,
    graph_area: Rect,
    /// Index into the selected workspace's `revisions` vec, if browsing individual revisions.
    /// None = whole-workspace mode. 0 = head, 1 = parent of head, etc.
    revision_cursor: Option<usize>,
    /// When true, the description area shows modified files instead of the message.
    show_files: bool,
    /// Cache of `change_id` → diff summary, to avoid re-fetching.
    cached_files: HashMap<String, jujutsu::DiffSummary>,
    /// Undo/redo stack for compound ji actions.
    action_history: action_history::ActionHistory,
    /// Which panel is shown on the left.
    left_panel: LeftPanel,
    /// Op log pane (created on first open).
    op_log_pane: Option<op_log_pane::OpLogPane>,
    /// Debounce timer for graph-at-operation fetches.
    op_graph_debounce: std::time::Instant,
    /// The operation ID whose graph is currently displayed.
    op_graph_current_id: Option<jujutsu::OpHeadId>,
}

enum Action {
    /// A user-initiated switch: cd is the operation (non-zero if it can't cd).
    ///
    /// Carries the destination rather than a bare path: this route does not
    /// run as an effect, so "re-assess when the effect runs" names a boundary
    /// that does not exist for it. The `cd` is applied after the event
    /// loop exits, an unbounded interval later, and the retained identity lets
    /// that moment tell an intact destination from a replaced one.
    SwitchTo(workspace_link::SwitchTarget),
    /// cd to safety after closing the workspace the user was standing in. `origin`
    /// is the launch cwd; on cd-unavailable it's a rescue (loud + non-zero) iff
    /// `origin` no longer exists, else a benign hint (exit 0).
    ///
    /// Both are retained directories rather than paths: this action is applied
    /// after the event loop exits, an unbounded interval after close decided on
    /// it, and `shell::apply_close_cd` proves each is still the directory that
    /// was verified before emitting anything.
    CloseCd {
        origin: workspace_link::RetainedDir,
        safety: workspace_link::RetainedDir,
    },
    Quit,
    /// Ctrl-C twice while an operation runs: leave without waiting for it.
    /// The loop restores the terminal and does not join the job; `run` then
    /// interrupts ji's process group, the job's hooks and jj included, as a
    /// Ctrl-C at a cooked terminal would.
    Abandon {
        label: &'static str,
    },
}

/// The two directories the post-close `cd` needs, retained before this session
/// mutated anything.
///
/// Captured in `run()` ahead of raw mode rather than when the action is built:
/// by then close has already forgotten the workspace and possibly deleted the
/// launch directory, and a capture that fails there would leave the guard
/// unavailable exactly when it is needed.
#[derive(Clone, Debug)]
struct CloseCdDirs {
    /// The directory `ji` was launched from. It may be a subdirectory of the
    /// workspace being closed, which is why rescue keys on it rather than on
    /// the workspace root.
    origin: workspace_link::RetainedDir,
    /// Where the shell is sent: the repo root.
    safety: workspace_link::RetainedDir,
}

/// Build the post-close cd action, keyed to the launch cwd (`origin`) rather than
/// the workspace root (`ji` may run from a subdirectory). Factored out so the
/// origin-is-cwd wiring is unit-testable.
fn post_close_action(dirs: &CloseCdDirs) -> Action {
    Action::CloseCd {
        origin: dirs.origin.clone(),
        safety: dirs.safety.clone(),
    }
}

/// A jj subprocess (or file-write side effect) a confirmation asked for. The
/// owner ([`Tui`]) holds at most one, queued by an [`Outcome::Run`], and runs
/// it as a job on a worker thread behind the working overlay
/// ([`effect::execute`], then [`effect::apply`] on the UI thread). Split, the
/// one interactive variant, runs on the UI thread with the terminal handed
/// over.
///
/// Coverage: every mutating jj or file-write site in the TUI event
/// loop is deferred via this enum. Clipboard copies are not: they run in
/// process (`clipboard::ArboardClipboard`), return at once and write nothing
/// to the terminal.
///
/// Variants hold owned data only: the value moves to the worker thread, and
/// `execute` consumes it (`match effect { … }`).
// At most one exists at a time, moved a handful of times between the key and
// the worker; boxing the creation's parameters would buy nothing.
#[allow(clippy::large_enum_variant)]
enum PendingHandoff {
    /// `jj split <change_id>`: interactive, needs raw-mode exit.
    Split { change_id: String },
    /// `jj op restore <op_id>`: undo/redo from the action-history stack.
    ///
    /// Carries the redo direction so the status message can be customised, and
    /// what the selection is *authorized against*. The job resolves that to a
    /// head first, then re-runs the check against it immediately before the
    /// restore rather than trusting that it still holds.
    OpRestore {
        op_id: jujutsu::OpHeadId,
        label: String,
        is_redo: bool,
        authorize: Authorize,
    },
    /// Guarded recursive directory deletion, invoked after the user confirms
    /// `Mode::ConfirmRemoveFiles` with 'y'. Carries the directory close
    /// retained before its own mutations, so the delete can prove the pathname
    /// still leads there rather than trusting it across the confirmation.
    /// Records nothing in action history (directory deletion isn't a jj op).
    RemoveDirAll { dir: workspace_link::RetainedDir },
    /// Save the currently-selected file's diff to `.ji/diffs/`. Invokes
    /// `update_stale_dialog::save_diff_inline`, which shells out to
    /// `jj file show` and writes a unified diff.
    SaveDiff {
        ws: workspace_link::AssessedWorkspace,
        commit_id: String,
        kind: update_stale_dialog::DiffKind,
        rel_path: String,
    },
    /// Save diffs for every item in the update-stale dialog.
    SaveAllDiffs {
        ws: workspace_link::AssessedWorkspace,
        commit_id: String,
        items: Vec<(update_stale_dialog::DiffKind, String)>,
        skipped_directories: Vec<jujutsu::SkippedDirectory>,
    },
    /// `jj workspace forget <name>`: orphan-workspace cleanup, after its
    /// job revalidates the confirmed subject against the registry. Records
    /// nothing in action history.
    WorkspaceForget { pending: PendingForget },
    /// The refresh after a close whose files are kept. Nothing else.
    KeepFiles,
    /// `jj bookmark create --revision <change_id> -- <name>`. Records
    /// `"bookmark create {name}"` in action history.
    BookmarkCreate { name: String, change_id: String },
    /// Update the default workspace and report jj's preserved working copy.
    /// Triggered from `Mode::StaleAlert` + 'r'. The context guards its root at
    /// dispatch, after the key handler has yielded to the drain.
    UpdateStaleSequence,
    /// Per-workspace counterpart of `UpdateStaleSequence`. Triggered from
    /// `Mode::UpdateStale` + 'y'.
    UpdateWorkspaceStale {
        ws: workspace_link::AssessedWorkspace,
    },
    /// `jj op restore <op_id>` invoked from the op-log pane UI (distinct
    /// from `OpRestore` which is the action-history-driven undo/redo path).
    /// Records nothing in action history; afterward transitions to
    /// `Mode::List` and re-enters the op-log pane.
    ///
    /// Carries the op head markers the confirmation observed; the job
    /// resolves them to the head it requires to be *exactly* unchanged. This route refuses where
    /// the action-history route re-prompts. An undo is an action the user
    /// described and can still want after intervening work, whereas an
    /// operation picked out of a log is a selection made against a rendering of
    /// repository state; once that state has moved, the selection is about
    /// something the user has not seen.
    OpRestoreFromLog {
        op_id: jujutsu::OpHeadId,
        observed: OpHeads,
    },
    /// Loop `jj bookmark set <name> --revision <head_id>` over a Vec of
    /// bookmark names (multi-select from `bookmarks_dialog`). Records
    /// one combined history entry `"bookmark tug <names.join(", ")>"`.
    /// Dialog rebuilds after refresh (stays open on the freshly-refreshed
    /// workspace state).
    BookmarkTug {
        names: Vec<String>,
        head_id: String,
        subject: BookmarksSubject,
    },
    /// Loop `jj bookmark delete <name>` over a Vec of bookmark names.
    /// Symmetric with `BookmarkTug`.
    BookmarkDelete {
        names: Vec<String>,
        subject: BookmarksSubject,
    },
    /// A confirmed Create form: its job runs the staleness probe, the source
    /// check and the approval gate against a fresh read of the store, then
    /// either asks about unapproved hooks or runs the `Create` below.
    ConfirmCreate(Box<ConfirmCreate>),
    /// A confirmed Sync dialog: its job runs the freshness gate, then builds
    /// and runs the `Sync` below. `blocked` is the dialog-open block at the
    /// key, which refreshes the dialog as a retry.
    ConfirmSync(Box<ConfirmSync>),
    /// A confirmed Close/Transfer dialog, likewise.
    ConfirmClose(Box<ConfirmClose>),
    /// `commands::sync::sync_with_info`: workspace sync orchestration.
    /// `label` is pre-computed at deferral time (e.g. "sync src → tgt").
    Sync {
        params: commands::sync::SyncParamsOwned,
        label: String,
    },
    /// `commands::create::create`: workspace creation. No pre-computed label;
    /// the drain arm builds `"create {result.workspace_name}"` after the call
    /// returns, then sets the `workspace_list` selection to the new name.
    Create {
        params: commands::create::CreateParamsOwned,
        /// The form it came from, handed back when the creation is refused
        /// over a value the form can change.
        form: Box<CreateForm>,
    },
    /// `commands::close::close_with_info`: workspace close orchestration.
    /// `info` is the resolved `SyncModeInfo` (either captured from the dialog
    /// or freshly computed for Detach/Abandon at deferral time).
    Close {
        params: commands::close::CloseParamsOwned,
        info: commands::types::SyncModeInfo,
        label: String,
    },
    /// `commands::transfer::transfer_with_info`: workspace transfer orchestration.
    Transfer {
        params: commands::transfer::TransferParamsOwned,
        info: commands::types::SyncModeInfo,
        label: String,
    },
}

struct ConfirmCreate {
    form: CreateForm,
    config: config::Config,
    repo_name: String,
    approval: Option<ApprovalState>,
    probe: ProbeRequest,
}

/// The staleness probe a confirmation's job runs, as `refresh_staleness`
/// does: gated on op-head movement since `last`, over `paths`.
struct ProbeRequest {
    last: Option<OpHeads>,
    paths: Vec<(String, PathBuf)>,
}

/// What a job's staleness probe read, for `apply` to record first.
enum StaleRead {
    /// The op heads could not be read; nothing was probed.
    Unreadable,
    /// The head has not moved since the last probe; nothing was probed.
    Unmoved,
    Probed {
        outcome: ProbeOutcome,
        /// The head after the probe, which may itself have snapshotted.
        head: Option<OpHeads>,
    },
}

impl ProbeRequest {
    fn run(self, ctx: &workspace_link::RepoContext) -> StaleRead {
        let Ok(current) = jujutsu::read_op_heads(ctx) else {
            return StaleRead::Unreadable;
        };
        if Some(&current) == self.last.as_ref() {
            return StaleRead::Unmoved;
        }
        let mut probed = HashSet::new();
        let outcome = App::probe_staleness(ctx, self.paths, &mut probed);
        StaleRead::Probed {
            outcome,
            head: jujutsu::read_op_heads(ctx).ok(),
        }
    }
}

struct ConfirmSync {
    dialog: SyncDialog,
    settings: RunSettings,
    blocked: bool,
    label: String,
}

struct ConfirmClose {
    dialog: CloseDialog,
    op: Operation,
    settings: RunSettings,
    blocked: bool,
    label: String,
}

/// What an op restore is authorized against: what the confirming key could
/// observe without running jj. The job turns it into one head.
enum Authorize {
    /// The undo/redo request: authorized at `expected` (the history's last
    /// recorded head) when the head the job resolves equals it or only
    /// Git exports intervened. Undo applies the same rule to
    /// any gap between the selected action and the one already undone.
    History {
        expected: OpHeadId,
        gap: Option<(OpHeadId, OpHeadId)>,
    },
    /// A confirmation, at the head markers read from the op-heads directory
    /// at the key. One marker is that head. With several, the head the job
    /// resolves must be one of them: then jj only removed stale ancestor
    /// markers. Anything else is a merge the user never saw.
    Observed(OpHeads),
}

impl PendingHandoff {
    /// Whether running this surrenders the terminal. Only Split does: jj hands
    /// the tty to an interactive diff editor. Everything else runs on a worker
    /// while the TUI stays drawn.
    fn requires_terminal_handoff(&self) -> bool {
        matches!(self, Self::Split { .. })
    }

    /// Whether running this changes the repository.
    ///
    /// Decides whether an unreadable op head blocks the handoff. A mutating one
    /// must not run without a baseline: the drain is the last gate, so there is
    /// nothing afterwards that could notice the operation had executed against a
    /// repository whose state ji could not establish. The read-only handoffs
    /// keep running: `SaveDiff`/`SaveAllDiffs` are how a user rescues work from
    /// a repository that has gone wrong, so refusing to *save a diff* over an
    /// unreadable op head would be a false refusal.
    ///
    /// `RemoveDirAll` counts as mutating even though it makes no jj call: it
    /// deletes a workspace's files, which is the least reversible thing here.
    fn mutates_repository(&self) -> bool {
        match self {
            Self::SaveDiff { .. } | Self::SaveAllDiffs { .. } | Self::KeepFiles => false,
            Self::Split { .. }
            | Self::OpRestore { .. }
            | Self::OpRestoreFromLog { .. }
            | Self::RemoveDirAll { .. }
            | Self::WorkspaceForget { .. }
            | Self::BookmarkCreate { .. }
            | Self::BookmarkTug { .. }
            | Self::BookmarkDelete { .. }
            | Self::UpdateStaleSequence
            | Self::UpdateWorkspaceStale { .. }
            | Self::Sync { .. }
            | Self::ConfirmSync(_)
            | Self::ConfirmClose(_)
            | Self::ConfirmCreate(_)
            | Self::Create { .. }
            | Self::Close { .. }
            | Self::Transfer { .. } => true,
        }
    }

    /// Whether this effect is dropped for the stale alert when `default`
    /// went stale while it waited. The same split as
    /// [`machine::Intent::is_stale_gated`].
    fn is_stale_gated(&self) -> bool {
        match self {
            Self::Split { .. }
            | Self::OpRestore { .. }
            | Self::OpRestoreFromLog { .. }
            | Self::BookmarkCreate { .. }
            | Self::BookmarkTug { .. }
            | Self::BookmarkDelete { .. }
            | Self::Sync { .. }
            | Self::ConfirmSync(_)
            | Self::ConfirmClose(_)
            | Self::ConfirmCreate(_)
            | Self::Create { .. }
            | Self::Close { .. }
            | Self::Transfer { .. } => true,
            Self::RemoveDirAll { .. }
            | Self::SaveDiff { .. }
            | Self::SaveAllDiffs { .. }
            | Self::WorkspaceForget { .. }
            | Self::KeepFiles
            | Self::UpdateStaleSequence
            | Self::UpdateWorkspaceStale { .. } => false,
        }
    }

    fn working_label(&self) -> &'static str {
        match self {
            Self::Split { .. } => "Splitting revision",
            Self::OpRestore { .. } | Self::OpRestoreFromLog { .. } => "Restoring operation",
            Self::RemoveDirAll { .. } => "Removing workspace files",
            Self::SaveDiff { .. } => "Saving diff",
            Self::SaveAllDiffs { .. } => "Saving diffs",
            Self::WorkspaceForget { .. } => "Forgetting workspace",
            Self::KeepFiles => "Refreshing workspaces",
            Self::BookmarkCreate { .. } => "Creating bookmark",
            Self::UpdateStaleSequence | Self::UpdateWorkspaceStale { .. } => {
                "Updating stale workspace"
            }
            Self::BookmarkTug { .. } => "Moving bookmark",
            Self::BookmarkDelete { .. } => "Deleting bookmark",
            Self::Sync { .. } | Self::ConfirmSync(_) => "Syncing workspaces",
            Self::ConfirmClose(confirm) => match confirm.dialog.intent {
                DialogIntent::Close => "Closing workspace",
                DialogIntent::Transfer => "Transferring changes",
            },
            Self::Create { .. } | Self::ConfirmCreate(_) => "Creating workspace",
            Self::Close { .. } => "Closing workspace",
            Self::Transfer { .. } => "Transferring changes",
        }
    }
}

impl App {
    #[allow(clippy::too_many_arguments)]
    fn new(
        workspaces: Vec<jujutsu::Workspace>,
        config: config::Config,
        ctx: workspace_link::RepoContext,
        close_cd: CloseCdDirs,
        repo_name: String,
        graph_output: &str,
        line_heads: Vec<Option<String>>,
        action_history: action_history::ActionHistory,
        clipboard: Box<dyn Clipboard>,
    ) -> Self {
        let current_name: Option<String> = workspaces
            .iter()
            .find(|w| w.is_current)
            .map(|w| w.name.clone());
        // Where the approvals live, resolved once; the store is read by each
        // Create confirmation's job. Resolution is lazy: a repository with no
        // configured hooks needs neither an identity nor a store.
        let approval_state = if approvals::configured_hooks(&config).is_empty() {
            None
        } else {
            match (approvals::repo_identity(&ctx), approvals::store_path()) {
                (Ok(identity), Ok(store)) => Some(ApprovalState {
                    identity,
                    store,
                    unusable: None,
                }),
                // Neither can be recovered from here, and both must block
                // creation rather than silently allowing hooks to run.
                (Err(e), _) | (_, Err(e)) => Some(ApprovalState {
                    identity: String::new(),
                    store: PathBuf::new(),
                    unusable: Some(format!("{e:#}")),
                }),
            }
        };
        Self {
            ctx,
            focus: Focus::Workspaces,
            workspace_list: WorkspaceList::new(
                workspaces,
                current_name.as_deref(),
                workspace_list::SortOrder::LogOrder,
                &line_heads,
            ),
            graph_pane: GraphPane::new(graph_output, line_heads),
            approval_state,
            refresh_due: false,
            stale_alert_due: false,
            #[cfg(test)]
            typed_stale_refusals: 0,
            abandon_armed: None,
            #[cfg(test)]
            last_step: None,
            clipboard,
            config,
            close_cd,
            repo_name,
            action: None,
            stale: false,
            dialog_open_block: None,
            broken: HashMap::new(),
            undetermined: BTreeMap::new(),
            wc_probe_refusal: None,
            assessment_status: None,
            fresh_op_head: None,
            last_stale_probe_op_head: None,
            stale_error: None,
            status: StatusStack::default(),
            show_help: false,
            last_selection_stale_poll: std::time::Instant::now(),
            terminal_focused: true,
            graph_visible_height: 0,
            terminal_area: Rect::ZERO,
            content_area: Rect::ZERO,
            workspace_area: Rect::ZERO,
            graph_area: Rect::ZERO,
            revision_cursor: None,
            show_files: false,
            cached_files: HashMap::new(),
            action_history,
            left_panel: LeftPanel::Workspaces,
            op_log_pane: None,
            op_graph_debounce: std::time::Instant::now(),
            op_graph_current_id: None,
        }
    }

    /// Sync the graph pane scroll position and highlighting to the currently selected workspace.
    fn sync_graph_to_selection(&mut self) {
        let Some(ws) = self.workspace_list.selected_workspace() else {
            return;
        };
        let change_id = ws.change_id.clone();
        let is_default = ws.name == "default";

        // Collect the active set: change_ids that should stay bright.
        // Everything else gets dimmed (dim_matched = false).
        let active: HashSet<String> = if is_default {
            // Default owns ::default@ minus revisions owned by other workspaces.
            let mut owned: HashSet<String> = jujutsu::ancestor_ids(&self.ctx, &change_id)
                .unwrap_or_default()
                .into_iter()
                .collect();
            for other in self.workspace_list.workspaces() {
                if other.name == "default" {
                    continue;
                }
                for rev in &other.revisions {
                    owned.remove(&rev.change_id);
                }
            }
            owned
        } else {
            // Non-default owns ::ws@ ~ ::default@ (its unique revisions).
            ws.revisions.iter().map(|r| r.change_id.clone()).collect()
        };

        self.graph_pane
            .scroll_to_change_id(&change_id, self.graph_visible_height);
        let id_refs: HashSet<&str> = active.iter().map(String::as_str).collect();
        self.graph_pane.highlight(&id_refs, false);
    }

    /// Sync graph to highlight a single revision selected by the revision cursor.
    fn sync_graph_to_revision(&mut self) {
        let Some(ws) = self.workspace_list.selected_workspace() else {
            return;
        };
        let Some(cursor) = self.revision_cursor else {
            return;
        };
        let Some(rev) = ws.revisions.get(cursor) else {
            return;
        };

        let change_id = rev.change_id.clone();
        self.graph_pane
            .scroll_to_change_id(&change_id, self.graph_visible_height);
        let ids: HashSet<&str> = HashSet::from([change_id.as_str()]);
        self.graph_pane.highlight(&ids, false);
    }

    /// Sync the graph highlight to either the focused revision or the workspace selection,
    /// depending on whether `revision_cursor` is set.
    fn sync_graph_to_cursor(&mut self) {
        if self.revision_cursor.is_some() {
            self.sync_graph_to_revision();
        } else {
            self.sync_graph_to_selection();
        }
    }

    fn move_revision_cursor_right(&mut self) -> bool {
        if let Some(ws) = self.workspace_list.selected_workspace()
            && !ws.revisions.is_empty()
        {
            let max = ws.revisions.len() - 1;
            self.revision_cursor = Some(match self.revision_cursor {
                None => 0,
                Some(i) if i < max => i + 1,
                Some(i) => i,
            });
            self.workspace_list.reset_desc_scroll();
            self.sync_graph_to_revision();
            if self.show_files {
                self.ensure_files_cached();
            }
            return true;
        }
        false
    }

    fn move_revision_cursor_left(&mut self) -> bool {
        if self.revision_cursor.is_some() {
            self.revision_cursor = match self.revision_cursor {
                Some(0) => None,
                Some(i) => Some(i - 1),
                None => None,
            };
            self.sync_graph_to_cursor();
            self.workspace_list.reset_desc_scroll();
            if self.show_files {
                self.ensure_files_cached();
            }
            return true;
        }
        false
    }

    /// Scroll the graph to one revision and highlight it alone.
    fn highlight_revision(&mut self, change_id: &str) {
        self.graph_pane
            .scroll_to_change_id(change_id, self.graph_visible_height);
        let ids: HashSet<&str> = HashSet::from([change_id]);
        self.graph_pane.highlight(&ids, false);
    }

    /// Copy `text`, reporting what was copied as `copied`, or why the copy
    /// failed. `keep_status` adds the report below the status instead of
    /// replacing it, for a copy of the status itself.
    fn copy_reporting(
        &mut self,
        text: &str,
        copied: String,
        keep_status: bool,
        then: Mode,
    ) -> Outcome {
        let (text, level) = match self.clipboard.copy(text) {
            Ok(()) => (copied, StatusLevel::Info),
            Err(e) => (format!("{e:#}"), StatusLevel::Error),
        };
        let notice = if keep_status {
            Notice::appended(text, level)
        } else {
            Notice::new(text, level)
        };
        Outcome::Report { notice, then }
    }

    /// Handle a left-click on a revision line in the graph pane.
    /// Called only when the graph is already focused (second click).
    fn click_graph_revision(&mut self, row: u16) {
        if self.left_panel != LeftPanel::Workspaces {
            return;
        }
        if self.graph_area.height < 3 {
            return;
        }
        if row <= self.graph_area.y || row >= self.graph_area.y + self.graph_area.height - 1 {
            return; // border click
        }
        let visual_row = row - self.graph_area.y - 1;
        let Some(clicked_id) = self
            .graph_pane
            .change_id_at_row(visual_row)
            .map(str::to_owned)
        else {
            return;
        };

        // Find the workspace + revision that owns this change_id.
        // Check non-default workspaces first: the default workspace's ancestry overlaps
        // with non-default revisions, so checking default first would claim the wrong match.
        let workspaces = self.workspace_list.workspaces();
        let matched = workspaces
            .iter()
            .enumerate()
            .filter(|(_, ws)| ws.name != "default")
            .chain(
                workspaces
                    .iter()
                    .enumerate()
                    .filter(|(_, ws)| ws.name == "default"),
            )
            .find_map(|(ws_idx, ws)| {
                if let Some(rev_idx) = ws.revisions.iter().position(|r| r.change_id == clicked_id) {
                    Some((ws_idx, Some(rev_idx)))
                } else if ws.change_id == clicked_id {
                    Some((ws_idx, None))
                } else {
                    None
                }
            });

        let Some((ws_idx, rev_idx)) = matched else {
            return;
        };

        self.workspace_list.select_index(ws_idx);
        self.revision_cursor = rev_idx;
        self.workspace_list.reset_desc_scroll();
        self.sync_graph_to_cursor();
        if self.last_selection_stale_poll.elapsed() >= std::time::Duration::from_secs(5) {
            self.last_selection_stale_poll = std::time::Instant::now();
            self.refresh_staleness();
        }
        if self.show_files {
            self.ensure_files_cached();
        }
    }

    /// Highlight revisions for both source and target workspaces in the graph.
    fn sync_graph_to_pair(&mut self, source_name: &str, target_name: &str) {
        let workspaces = self.workspace_list.workspaces();

        let src_ws = workspaces.iter().find(|ws| ws.name == source_name);
        let tgt_ws = workspaces.iter().find(|ws| ws.name == target_name);

        let mut active: HashSet<String> = src_ws
            .map(|ws| ws.revisions.iter().map(|r| r.change_id.clone()).collect())
            .unwrap_or_default();

        if let Some(ws) = tgt_ws {
            for rev in &ws.revisions {
                active.insert(rev.change_id.clone());
            }
        }

        // Also include both workspace @ change_ids themselves.
        if let Some(ws) = src_ws {
            active.insert(ws.change_id.clone());
        }
        if let Some(ws) = tgt_ws {
            active.insert(ws.change_id.clone());
        }

        let id_refs: HashSet<&str> = active.iter().map(String::as_str).collect();
        self.graph_pane.highlight(&id_refs, false);
    }

    fn sync_graph_to_sync(&mut self, dialog: &SyncDialog) {
        let Some(target) = dialog.selected_target() else {
            return;
        };
        let src = dialog.source_name.clone();
        let tgt = target.name.clone();
        self.sync_graph_to_pair(&src, &tgt);
    }

    fn sync_graph_to_close(&mut self, dialog: &CloseDialog) {
        let Some(target) = dialog.selected_target() else {
            return;
        };
        let src = dialog.workspace_name.clone();
        let tgt = target.name.clone();
        self.sync_graph_to_pair(&src, &tgt);
    }

    fn clear_status(&mut self) {
        self.status.clear();
        self.assessment_status = None;
    }

    /// Replace all status messages with a single message at `level`.
    fn set_status(&mut self, msg: String, level: StatusLevel) {
        self.status.set(msg, level);
        self.assessment_status = None;
    }

    /// Append a status message at `level` (stacks with existing messages).
    ///
    /// Does not clear `assessment_status`: appending leaves the
    /// assessment's own message on screen, so restating it would duplicate a
    /// line rather than refresh one.
    fn append_status(&mut self, msg: String, level: StatusLevel) {
        self.status.append(msg, level);
    }

    /// [`Self::append_status`] for a message that may list many lines: a
    /// long one is drawn shortened, and `p` still copies all of it.
    fn append_status_shortened(&mut self, msg: String, level: StatusLevel) {
        self.status.append_shortened(msg, level);
    }

    /// Rebuild the bookmarks dialog after a bookmark batch, for the workspace
    /// it was opened on, re-found by name and root in the refreshed list.
    /// `read_head` reads that workspace's effective head.
    ///
    /// The workspace is re-found rather than taken from the selection: a
    /// background rebuild can move the selection while the dialog is open,
    /// and the reopened dialog is what a *subsequent* tug moves bookmarks
    /// from. A workspace that is gone, or a head that cannot be read, closes
    /// the dialog with a reason rather than reopening it around a substitute.
    fn rebuild_bookmarks_dialog(
        &mut self,
        subject: &BookmarksSubject,
        read_head: impl FnOnce(&str) -> Result<String>,
    ) -> Mode {
        let name = approvals::render_line(&subject.name);
        let found = self
            .workspace_list
            .workspaces()
            .iter()
            .find(|ws| ws.name == subject.name);
        let refusal = match found {
            None => format!("workspace {name} is no longer registered"),
            Some(ws) if ws.path != subject.root => format!(
                "workspace {name} is no longer at {}",
                approvals::render_path(&subject.root)
            ),
            Some(ws) => match read_head(&ws.name) {
                Ok(eff) => return Mode::Bookmarks(BookmarksDialog::new(ws, eff)),
                Err(e) => format!("{e:#}"),
            },
        };
        self.set_status(format!("bookmarks closed: {refusal}"), StatusLevel::Error);
        Mode::List
    }

    /// Save action history to disk.
    ///
    /// Every failure is reported and none aborts the event loop: a history file
    /// is a convenience, and losing an undo entry must not end a session. A
    /// *repository identity* failure is reported too, not discarded: it means
    /// this session is no longer looking at the repository it anchored to.
    fn save_history(&mut self) {
        if let Err(e) = self.action_history.save(&self.ctx) {
            self.append_status(
                format!("could not save undo history: {e:#}"),
                StatusLevel::Warning,
            );
        }
    }

    /// Run the undo or redo, as `authorize` allows.
    fn execute_undo_redo(&self, is_redo: bool, authorize: Authorize) -> Outcome {
        // Peeked, not taken: the cursor moves only after the restore actually
        // succeeds, in the drain.
        let selected = if is_redo {
            self.action_history.peek_redo()
        } else {
            self.action_history.peek_undo()
        };
        let Some((op_id, label)) = selected.map(|(id, l)| (id.clone(), l.to_string())) else {
            // The handler checked `can_undo`/`can_redo`, and nothing between
            // that key and this one changes the stack.
            let verb = if is_redo { "redo" } else { "undo" };
            return Outcome::Report {
                notice: Notice::new(format!("nothing to {verb}"), StatusLevel::Info),
                then: Mode::List,
            };
        };
        // Defer to the run_tui drain block so the subprocess runs with the
        // terminal restored. Post-action work (status, history update, refresh,
        // op-log re-entry) is dispatched after the drain block completes.
        Outcome::Run {
            effect: Box::new(PendingHandoff::OpRestore {
                op_id,
                label,
                is_redo,
                authorize,
            }),
            then: Mode::List,
        }
    }

    /// Why a save cannot run yet: the diff has not been computed, or is
    /// still being computed. `None` once it is delivered.
    fn diff_missing(update: &UpdateStale) -> Option<&'static str> {
        match (&update.diff, update.progress) {
            (Some(_), _) => None,
            (None, Some(_)) => Some("the diff is still being computed"),
            (None, None) => Some("press d to compute the diff first"),
        }
    }

    /// Whether there is anything to undo or redo.
    fn can_undo_redo(&self, is_redo: bool) -> bool {
        if is_redo {
            self.action_history.can_redo()
        } else {
            self.action_history.can_undo()
        }
    }

    /// Run the undo or redo under the history rule, which its job applies.
    fn try_undo_redo(&self, is_redo: bool) -> Outcome {
        // No legitimate state reaches here without a head. `can_undo`/
        // `can_redo`, checked first, are false when the stack is empty, so a
        // fresh history never does; records with no `last_op_head` mean
        // inconsistent persisted state, which the load boundary rejects.
        // Reaching it is an invariant failure, so it blocks with a message.
        let Some(expected) = self.action_history.last_op_head.clone() else {
            return Outcome::Report {
                notice: Notice::new(
                    "undo history is inconsistent (actions recorded with no operation head); \
                     it will not be replayed"
                        .to_string(),
                    StatusLevel::Error,
                ),
                then: Mode::List,
            };
        };
        let gap = if is_redo {
            None
        } else {
            self.action_history
                .undo_gap()
                .map(|(a, b)| (a.clone(), b.clone()))
        };
        self.execute_undo_redo(is_redo, Authorize::History { expected, gap })
    }

    /// Refresh all data from the repo (called when op head changes).
    fn refresh(&mut self) {
        const STALE_PROBE_MAX_ROUNDS: usize = 3; // extra probe-and-rebuild rounds; see the loop below

        self.cached_files.clear();
        // Capture the focused revision identity before rebuilding so we can restore it.
        let focused = self.revision_cursor.and_then(|i| {
            self.workspace_list.selected_workspace().and_then(|ws| {
                ws.revisions
                    .get(i)
                    .map(|r| (ws.name.clone(), r.change_id.clone()))
            })
        });

        // Fail closed for mutating dialogs if the list rebuild can't be
        // guaranteed post-snapshot (set below). Cleared before the assessment,
        // not after it: `reassess_workspaces` can raise
        // `AttachmentUndetermined`, and clearing afterwards would erase it.
        self.clear_blocks();
        self.reassess_workspaces();

        // The op head is read *before* the probe loop. Those probes are live
        // and snapshotting, so running them without a baseline would mutate the
        // repository while the primitive every freshness gate is measured
        // against is unavailable, and nothing could later validate that work.
        // On failure nothing below this line runs: the previous list and the
        // previous baseline both stay, so the pair is never half-updated.
        if let Err(e) = jujutsu::require_single_op_head(&self.ctx) {
            self.block(DialogBlock::OpHeadUnavailable);
            self.set_status(format!("{e:#}"), StatusLevel::Error);
            return;
        }

        // Freshness invariant (load-bearing): probe staleness over the prior
        // workspace list first. `is_workspace_stale` runs a live `jj status`,
        // which snapshots pending working-copy edits, so every list-derived
        // value read below (revisions, bookmarks, change ids) is
        // post-snapshot. Mutating dialogs (sync/close/transfer) depend on
        // this ordering for their open-time freshness; do not move the probe
        // after the list rebuild or switch it to --ignore-working-copy.
        let mut probed: HashSet<PathBuf> = HashSet::new();
        let mut stale_names =
            self.probe_and_record(self.ws_probe_paths(), &mut probed, Origin::Session);

        let mut rebuilt = self.rebuild_lists(focused.as_ref());
        self.reassess_workspaces();

        // Workspaces discovered by the rebuild (created externally, or the
        // very first refresh where the prior list is empty) were not probed
        // above, so their list data may be pre-snapshot. Probe them and rebuild
        // until no new paths appear (typically 0 extra rounds). Fail closed
        // at the cap.
        for round in 0..=STALE_PROBE_MAX_ROUNDS {
            let unprobed: Vec<(String, PathBuf)> = self
                .ws_probe_paths()
                .into_iter()
                .filter(|(_, p)| !probed.contains(p))
                .collect();
            if unprobed.is_empty() {
                break;
            }
            if round == STALE_PROBE_MAX_ROUNDS {
                self.block(DialogBlock::ProbeIncomplete);
                break;
            }
            stale_names.extend(self.probe_and_record(unprobed, &mut probed, Origin::Session));
            rebuilt = self.rebuild_lists(focused.as_ref());
            self.reassess_workspaces();
            // Stop discovering against a baseline that no longer exists: the
            // loop's next round would probe live again, which is the one thing
            // an unavailable op head must not permit.
            if rebuilt == RebuildOutcome::OpHeadUnavailable {
                break;
            }
        }
        // A failed final rebuild leaves stale (possibly pre-snapshot) list
        // data, so refuse to open mutating dialogs against it, and say which half
        // failed. An unreadable op head is not a list problem and outranks one.
        match rebuilt {
            RebuildOutcome::Rebuilt => {}
            RebuildOutcome::ListUnavailable => {
                self.block(DialogBlock::WorkspaceListUnavailable);
            }
            RebuildOutcome::OpHeadUnavailable => {
                self.block(DialogBlock::OpHeadUnavailable);
            }
        }
        self.workspace_list.set_stale_names(stale_names);
        // The dialog baseline and the poll gate ask different questions, so
        // they are read separately rather than one copied from the other:
        // `fresh_op_head` must name a single operation, while this only has to
        // detect movement and so keeps whatever head set exists. The read is
        // filesystem-only, so the second one costs no jj call. refresh() has
        // just probed every workspace's staleness (the live probe snapshots),
        // which is why the gate is re-baselined here at all.
        self.last_stale_probe_op_head = jujutsu::read_op_heads(&self.ctx).ok();
        if self.show_files {
            self.ensure_files_cached();
        }
    }

    /// Set `block` unless a higher-priority one is already in force.
    fn block(&mut self, block: DialogBlock) {
        if self
            .dialog_open_block
            .is_none_or(|current| block.priority() > current.priority())
        {
            self.dialog_open_block = Some(block);
        }
    }

    /// Drop every block, so the next assessment/probe/rebuild pass decides
    /// afresh. The targeted counterpart to [`Self::block`].
    fn clear_blocks(&mut self) {
        self.dialog_open_block = None;
    }

    /// Re-classify every workspace in the current list against the anchored
    /// repository context, rebuilding [`Self::broken`] wholesale so a repaired
    /// workspace leaves it.
    ///
    /// Pure filesystem I/O (no jj call, no snapshot), which makes it cheap
    /// enough to run before every probe pass and after every list
    /// rebuild. It is the *coarse* pass: `probe_and_record` re-assesses each
    /// workspace immediately before its own live probe, because a root
    /// repointed between the two would otherwise be snapshotted as a workspace
    /// of a repository it no longer belongs to.
    ///
    /// An indeterminate assessment is not brokenness: it raises
    /// `AttachmentUndetermined` and the row renders normally.
    fn reassess_workspaces(&mut self) {
        let mut broken: HashMap<String, workspace_link::WorkspaceIssue> = HashMap::new();
        let mut undetermined: BTreeMap<String, String> = BTreeMap::new();
        for ws in self.workspace_list.workspaces() {
            match ws.root_state().and_then(|root| self.ctx.assess(root)) {
                Ok(workspace_link::WorkspaceAssessment::Attached(_)) => {}
                Ok(workspace_link::WorkspaceAssessment::Issue(issue)) => {
                    broken.insert(ws.name.clone(), issue);
                }
                Err(e) => {
                    undetermined.insert(ws.name.clone(), format!("{e:#}"));
                }
            }
        }
        self.install_broken(broken);
        // Wholesale, like `broken`: this pass covers every workspace, so a
        // question answered since the last one stops being open. The block it
        // raised is retracted with it; otherwise repairing a pointer would leave
        // every mutating dialog refused until some unrelated operation happened
        // to trigger a full `refresh`.
        //
        // Retracting can drop a lower-priority block that this one was masking.
        // That is safe: `refresh` clears and re-derives every block from
        // scratch, and each mutating dialog runs `refresh` before consulting
        // one, so a masked block is re-raised before it could matter.
        self.undetermined = undetermined;
        if self.undetermined.is_empty() && self.dialog_open_block == Some(Self::UNDETERMINED_BLOCK)
        {
            self.clear_blocks();
        }
        self.record_undetermined();
        self.sync_assessment_status();
    }

    const UNDETERMINED_BLOCK: DialogBlock = DialogBlock::AttachmentUndetermined;

    /// Establish that this is still the anchored repository, before a
    /// dialog-open path borrows the selected row.
    ///
    /// It has to happen *here* rather than at the query that needs it: the
    /// suggested default target comes from a repo-root query made while the
    /// selected row is borrowed from `self`, and reporting a refusal needs
    /// `&mut self`, which that borrow forbids. So the identity question is
    /// asked one statement earlier and answered loudly; the query itself keeps
    /// its fail-soft result, because a missing suggestion is a preselected
    /// index rather than an authority. The split weakens nothing: the
    /// command builder re-checks identity immediately before it dispatches, so
    /// a repository that changes in between still cannot be read.
    #[must_use]
    fn repository_still_ours(&mut self) -> bool {
        match self.ctx.ensure_current() {
            Ok(()) => true,
            Err(e) => {
                self.block(Self::UNDETERMINED_BLOCK);
                self.set_status(
                    format!("could not confirm this repository: {e:#}"),
                    StatusLevel::Error,
                );
                false
            }
        }
    }

    /// Publish `broken` to `self` and to the list's rendered projection.
    fn install_broken(&mut self, broken: HashMap<String, workspace_link::WorkspaceIssue>) {
        self.workspace_list.set_broken(
            broken
                .iter()
                .map(|(name, issue)| (name.clone(), issue.to_string()))
                .collect(),
        );
        self.broken = broken;
    }

    /// Raise the block while anything is undetermined. Only the wholesale pass
    /// in [`Self::reassess_workspaces`] may retract it; the per-probe pass sees
    /// a subset, so it can open a question but never close one.
    fn record_undetermined(&mut self) {
        if !self.undetermined.is_empty() {
            self.block(Self::UNDETERMINED_BLOCK);
        }
    }

    /// Put the assessment's findings on the status line: the selected broken
    /// row's diagnostic and reason-specific repair guidance (the same text the
    /// CLI advisory prints), plus anything left undetermined or refused.
    ///
    /// Runs on a 1 Hz poll, so it must be idempotent *and* must not trample
    /// messages it does not own. It therefore remembers both its own lines and
    /// the whole stack as it stood immediately after installing them:
    ///
    /// - stack unchanged and the findings unchanged ⇒ do nothing, so a 1 Hz
    ///   poll costs nothing;
    /// - stack unchanged, findings changed ⇒ replace it, so a condition that
    ///   persists across polls stays a single line;
    /// - stack changed ⇒ something else wrote it, so append rather than destroy
    ///   it. From then on the combined stack counts as ours, and a later change
    ///   replaces the whole thing: `StatusStack` has no surgical removal, so the
    ///   choice is between losing one foreign line and growing forever, and this
    ///   picks the bounded one;
    /// - nothing left to say ⇒ retract, but only while the stack is still
    ///   exactly ours, since clearing is all-or-nothing.
    fn sync_assessment_status(&mut self) {
        let mut messages: Vec<(String, StatusLevel)> = Vec::new();
        if let Some(guidance) = self.selected_broken_guidance() {
            messages.push((guidance, StatusLevel::Warning));
        }
        if !self.undetermined.is_empty() {
            let detail: Vec<String> = self
                .undetermined
                .iter()
                .map(|(name, error)| format!("{}: {error}", approvals::render_line(name)))
                .collect();
            messages.push((
                format!(
                    "{}: {}",
                    Self::UNDETERMINED_BLOCK.reason(),
                    detail.join("; ")
                ),
                Self::UNDETERMINED_BLOCK.level(),
            ));
        }
        if let Some(refusal) = &self.wc_probe_refusal {
            messages.push((refusal.clone(), StatusLevel::Error));
        }

        let shown = self.status.plain_text();
        let owned = self
            .assessment_status
            .as_ref()
            .is_some_and(|prior| prior.stack == shown);
        let lines = messages
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if owned
            && self
                .assessment_status
                .as_ref()
                .is_some_and(|prior| prior.lines == lines)
        {
            return;
        }
        if messages.is_empty() {
            if owned {
                self.clear_status();
            }
            self.assessment_status = None;
            return;
        }
        let mut messages = messages.into_iter();
        if owned || shown.is_empty() {
            // Ours is all that is on screen, so replace it and keep a condition
            // that persists across polls to a single line.
            let (text, level) = messages.next().expect("checked non-empty");
            self.set_status(text, level);
        }
        for (text, level) in messages {
            self.append_status(text, level);
        }
        self.assessment_status = Some(AssessmentStatus {
            lines,
            stack: self.status.plain_text(),
        });
    }

    /// The full advisory for the selected row, when it is broken.
    fn selected_broken_guidance(&self) -> Option<String> {
        let ws = self.workspace_list.selected_workspace()?;
        let issue = self.broken.get(&ws.name)?;
        let at = if ws.path.as_os_str().is_empty() {
            String::new()
        } else {
            format!(" at {}", approvals::render_path(&ws.path))
        };
        Some(format!(
            "workspace {}{at} is not usable as a workspace of this repository, because {issue}. {}",
            approvals::render_line(&ws.name),
            workspace_link::repair_advice(&ws.name, issue)
        ))
    }

    /// Workspace (name, path) pairs eligible for the staleness probe, from the
    /// current `workspace_list`.
    ///
    /// Excludes every workspace the last assessment could not vouch for (both
    /// the positively broken and the indeterminate), so a live probe never runs
    /// in one: `jj status` there would either fail or, for `DifferentRepoDir`,
    /// succeed *against the other repository*. A root that is not there
    /// assesses as `MissingRoot`, so missing paths are excluded as well.
    ///
    /// Excluding the indeterminate ones also lets `refresh`'s discovery loop
    /// terminate: `probe_staleness` refuses them, so they never
    /// enter `probed`, and a filter that still offered them would spin the loop
    /// to its cap on every refresh.
    fn ws_probe_paths(&self) -> Vec<(String, PathBuf)> {
        self.workspace_list
            .workspaces()
            .iter()
            .filter(|w| {
                !w.path.as_os_str().is_empty()
                    && !self.broken.contains_key(&w.name)
                    && !self.undetermined.contains_key(&w.name)
            })
            .map(|w| (w.name.clone(), w.path.clone()))
            .collect()
    }

    /// Record what a job's staleness probe read, as `refresh_staleness`
    /// records its own.
    fn record_stale_read(&mut self, read: StaleRead) {
        match read {
            StaleRead::Unreadable => self.block(DialogBlock::OpHeadUnavailable),
            StaleRead::Unmoved => {}
            StaleRead::Probed { outcome, head } => {
                let stale_names = self.record_probe(outcome, Origin::Session);
                self.workspace_list.set_stale_names(stale_names);
                self.last_stale_probe_op_head = head;
            }
        }
    }

    /// [`Self::probe_staleness`] with its findings folded back into `self`.
    fn probe_and_record(
        &mut self,
        pairs: Vec<(String, PathBuf)>,
        probed: &mut HashSet<PathBuf>,
        origin: Origin,
    ) -> Vec<String> {
        let outcome = Self::probe_staleness(&self.ctx, pairs, probed);
        self.record_probe(outcome, origin)
    }

    /// Fold a probe's findings into `self`; the stale names come back.
    fn record_probe(&mut self, outcome: ProbeOutcome, origin: Origin) -> Vec<String> {
        self.record_default_stale(outcome.default_observed, origin);
        if !outcome.broken.is_empty() {
            let mut broken = std::mem::take(&mut self.broken);
            broken.extend(outcome.broken);
            self.install_broken(broken);
        }
        // Additive, unlike the wholesale pass: this one saw only the workspaces
        // it was handed, so it can add an open question but never close one.
        self.undetermined.extend(outcome.undetermined);
        self.record_undetermined();
        self.sync_assessment_status();
        outcome.stale
    }

    /// Probe the given workspaces for jj-staleness (live `jj status`, which
    /// also snapshots pending edits; see the invariant note in `refresh`).
    ///
    /// Each root is assessed immediately before its own probe, not once when
    /// the list was collected, so a root repointed in between is not probed.
    ///
    /// A path enters `probed` only when the live probe actually ran. `probed`
    /// records "this workspace's list data is post-snapshot", and a refused
    /// probe snapshots nothing. Marking it anyway would let a workspace that
    /// was broken at probe time and repaired before the rebuild slip through
    /// `refresh`'s discovery loop with pre-snapshot data, which that loop
    /// exists to prevent.
    fn probe_staleness(
        ctx: &workspace_link::RepoContext,
        pairs: Vec<(String, PathBuf)>,
        probed: &mut HashSet<PathBuf>,
    ) -> ProbeOutcome {
        let mut outcome = ProbeOutcome::default();
        for (name, path) in pairs {
            // `assess_workspace` rather than `assess`: the probe below runs a
            // live `jj status` *inside* this root, so it needs the handle, and
            // the handle is exactly the assessment promoted.
            match ctx.assess_workspace(&name, jujutsu::WorkspaceRoot::Resolved(&path)) {
                Ok(Ok(workspace)) => {
                    // `probed` is entered only when the probe actually ran,
                    // and an unreadable workspace did not run one, so it
                    // stays out, and the refusal rides the same channel as an
                    // indeterminate assessment rather than reading as clean.
                    match jujutsu::is_workspace_stale(ctx, &workspace) {
                        Ok(probe) => {
                            probed.insert(path);
                            if name == jujutsu::ANCHOR_WORKSPACE {
                                outcome.default_observed = Some(probe);
                            }
                            // Only `Stale` marks the list; `Unknown` is no
                            // evidence either way.
                            if probe == jujutsu::StaleProbe::Stale {
                                outcome.stale.push(name);
                            }
                        }
                        Err(e) => {
                            outcome.undetermined.insert(name, format!("{e:#}"));
                        }
                    }
                }
                Ok(Err(issue)) => {
                    outcome.broken.push((name, issue));
                }
                Err(e) => {
                    outcome.undetermined.insert(name, format!("{e:#}"));
                }
            }
        }
        outcome
    }

    /// Rebuild the workspace list and graph pane from current jj state,
    /// restoring selection and the focused revision. Separate from `refresh`
    /// so the discovery loop can re-run it after late probes.
    ///
    /// On any failure the prior list is left in place (stale), so the caller
    /// must fail closed for mutating dialogs.
    fn rebuild_lists(&mut self, focused: Option<&(String, String)>) -> RebuildOutcome {
        // Op head captured before the list query, so the dialog baseline derived
        // from the rebuilt list is <= the list's freshness: an external op
        // landing after this point yields current != baseline at the execute
        // gate (Changed/refresh), never a masked stale plan. The probe-loop
        // snapshot that precedes this rebuild already moved the head, so this is
        // the post-snapshot, pre-list-read head.
        // `refresh` can read a head, run live probes that move it, and then fail
        // to read the new one. Then nothing is installed: the list and the
        // baseline are updated together or not at all.
        let Ok(pre_query_op) = jujutsu::require_single_op_head(&self.ctx) else {
            return RebuildOutcome::OpHeadUnavailable;
        };
        if let Ok(mut workspaces) = jujutsu::list_workspaces(&self.ctx) {
            let selected_name = self
                .workspace_list
                .selected_workspace()
                .map(|ws| ws.name.clone());
            let sort_order = self.workspace_list.sort_order();
            // Collected rather than swallowed: a conflicted or ambiguous singular
            // bookmark must be visible, not read as "this workspace has none".
            let mut bookmark_lookup_errors: Vec<String> = Vec::new();
            let current = self
                .ctx
                .match_current_root(workspaces.iter().map(|ws| ws.path.as_path()));
            for (index, ws) in workspaces.iter_mut().enumerate() {
                ws.is_current = current == workspace_link::CurrentMatch::One(index);
                // Add bookmark derived from workspace name if not already found
                // by the chain-based search.
                match jj_utils::identify_singular_bookmark(
                    &self.ctx,
                    &self.config.workspace_path,
                    &self.repo_name,
                    &ws.name,
                ) {
                    Ok(Some(bm)) => {
                        let already = ws
                            .bookmarks_at_head
                            .iter()
                            .chain(ws.bookmarks_behind.iter())
                            .any(|(name, _)| name == &bm.name);
                        if !already {
                            ws.classify_bookmark(bm.name, bm.change_id);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => bookmark_lookup_errors.push(format!("{}: {e:#}", ws.name)),
                }
            }
            if !bookmark_lookup_errors.is_empty() {
                self.set_status(
                    format!("bookmark lookup: {}", bookmark_lookup_errors.join("; ")),
                    StatusLevel::Warning,
                );
            }
            let heads_for_sort: Vec<Option<String>>;
            if let Ok((graph, heads)) =
                jujutsu::log_graph_with_heads(&self.ctx, self.config.log_template.as_deref())
            {
                sort_revisions_by_graph(&heads, &mut workspaces);
                heads_for_sort = heads.clone();
                self.graph_pane = GraphPane::new(&graph, heads);
            } else {
                heads_for_sort = Vec::new();
            }
            self.workspace_list = WorkspaceList::new(
                workspaces,
                selected_name.as_deref(),
                sort_order,
                &heads_for_sort,
            );
            // Restore cursor by change_id if the same workspace+revision still exists.
            if let Some((ws_name, cid)) = focused {
                self.revision_cursor = self
                    .workspace_list
                    .selected_workspace()
                    .filter(|ws| ws.name == *ws_name)
                    .and_then(|ws| ws.revisions.iter().position(|r| r.change_id == *cid));
            }
            self.sync_graph_to_cursor();
            self.fresh_op_head = Some(pre_query_op);
            RebuildOutcome::Rebuilt
        } else {
            if let Ok((graph, heads)) =
                jujutsu::log_graph_with_heads(&self.ctx, self.config.log_template.as_deref())
            {
                self.graph_pane = GraphPane::new(&graph, heads);
                self.sync_graph_to_cursor();
            }
            RebuildOutcome::ListUnavailable
        }
    }

    /// Query all workspaces for staleness and update the visual indicators.
    ///
    /// Indicator-only variant used by periodic / selection polls; the probe is
    /// live (snapshot side effect) so it is gated on op-head movement: a
    /// workspace can only become jj-stale via an operation, and every operation
    /// moves the op head, so an unchanged head means no new staleness is
    /// possible; skip, leaving an idle repo's pending edits un-snapshotted.
    /// (`refresh` runs its own probe-first loop for the load-bearing dialog-open
    /// snapshot; this variant only maintains the indicators.)
    fn refresh_staleness(&mut self) {
        self.refresh_staleness_from(Origin::Session);
    }

    /// [`Self::refresh_staleness`], recording its observations as `origin`.
    fn refresh_staleness_from(&mut self, origin: Origin) {
        // Assessment runs *before* the op-head gate, and must: editing a
        // `.jj/repo` pointer or swapping a directory moves no op head, so
        // assessing after the early return would strand both the broken marker
        // and the `AttachmentUndetermined` block until some unrelated operation
        // happened to move the head. It is filesystem-only, so running it on
        // every poll costs no jj call and snapshots nothing.
        self.reassess_workspaces();
        // The read has three outcomes. A failed read is neither "unchanged",
        // which would skip silently and hide the failure, nor a reason to fall
        // through, which would run the live, snapshotting probe with no
        // baseline. It refuses, and the block reports the refusal to the user.
        let Ok(current) = jujutsu::read_op_heads(&self.ctx) else {
            self.block(DialogBlock::OpHeadUnavailable);
            return;
        };
        if Some(&current) == self.last_stale_probe_op_head.as_ref() {
            return;
        }
        // Same filter and the same per-probe assessment as `refresh`'s
        // dialog-open pass.
        let mut probed: HashSet<PathBuf> = HashSet::new();
        let stale_names = self.probe_and_record(self.ws_probe_paths(), &mut probed, origin);
        self.workspace_list.set_stale_names(stale_names);
        // The probe may have snapshotted (moving the head); re-read so the next
        // poll compares against the post-probe head and skips until real change.
        self.last_stale_probe_op_head = jujutsu::read_op_heads(&self.ctx).ok();
    }

    /// The initial staleness check. The poll probes the default workspace only
    /// when the op head moves, so a default workspace already stale at launch
    /// would otherwise go unreported until some unrelated operation. Launch
    /// sets `stale`, which gates the actions the alert guards, but does not
    /// open the alert: its only exits are update and quit, and opening it here
    /// would leave the TUI unusable until the default workspace was updated.
    fn check_staleness_at_launch(&mut self) {
        self.refresh_staleness_from(Origin::Launch);
        self.probe_working_copy_stale(Origin::Launch);
    }

    /// The fourth live probe: a `jj status` against the default workspace,
    /// gated on that workspace still being this repository's.
    ///
    /// The other three run through `probe_staleness`, which assesses each root
    /// itself; this one has no entry in the workspace list to carry it, so the
    /// gate is the anchored context's own re-check. A refusal blocks mutating
    /// dialogs and leaves `stale` as it was, since it is not evidence either way.
    ///
    /// There is no separate `ensure_current()` here: the probe's own command
    /// builder re-establishes the repository and refuses before spawning
    /// anything, and a second check could drift from it. `Err` therefore means
    /// exactly "not this repository"; a jj invocation that runs and fails reads
    /// as "not stale".
    ///
    /// Records the result in `stale` and returns it; a refusal returns `false`.
    fn probe_working_copy_stale(&mut self, origin: Origin) -> bool {
        match jujutsu::is_working_copy_stale(&self.ctx) {
            Ok(probe) => {
                // `Unknown` keeps `stale` and says why in the advisory.
                self.wc_probe_refusal = (probe == jujutsu::StaleProbe::Unknown).then(|| {
                    "could not tell whether the default workspace is stale: jj status failed"
                        .to_string()
                });
                self.sync_assessment_status();
                self.record_default_stale(Some(probe), origin);
                self.stale
            }
            Err(e) => {
                self.block(Self::UNDETERMINED_BLOCK);
                // Recorded rather than appended: this runs on every op-head
                // change, and a persistent refusal appended each time would grow
                // the status area until it squeezed the panes off screen.
                self.wc_probe_refusal =
                    Some(format!("skipped the working-copy staleness check: {e:#}"));
                self.sync_assessment_status();
                false
            }
        }
    }

    /// Whether the actions the stale alert guards open it instead. A set
    /// `stale` is re-probed first: with the alert closed it can outlive the
    /// staleness it reported, because an update outside ji can resolve it
    /// without moving the op head, which is all the poll watches.
    fn stale_gate(&mut self) -> bool {
        if self.stale {
            self.probe_working_copy_stale(Origin::Session);
        }
        self.stale
    }

    /// Record an observation of the default workspace: `Stale` sets
    /// `stale`, and outside launch makes the alert due; `Fresh` clears both;
    /// `Unknown` or no observation changes nothing.
    fn record_default_stale(&mut self, observed: Option<jujutsu::StaleProbe>, origin: Origin) {
        if let Some(probe) = observed {
            crate::subprocess_log::log_observation(match probe {
                jujutsu::StaleProbe::Stale => "default=stale",
                jujutsu::StaleProbe::Fresh => "default=fresh",
                jujutsu::StaleProbe::Unknown => "default=unknown",
            });
        }
        match observed {
            Some(jujutsu::StaleProbe::Stale) => {
                self.stale = true;
                self.stale_error = None;
                if origin == Origin::Session {
                    self.stale_alert_due = true;
                }
            }
            Some(jujutsu::StaleProbe::Fresh) => {
                self.stale = false;
                self.stale_alert_due = false;
            }
            Some(jujutsu::StaleProbe::Unknown) | None => {}
        }
    }

    /// Called when the user changes the selected workspace. Syncs the graph
    /// and triggers a deferred staleness poll (at most once per 5 seconds).
    fn on_selection_changed(&mut self) {
        self.revision_cursor = None;
        self.workspace_list.reset_desc_scroll();
        self.sync_graph_to_selection();
        // Reads the precomputed map only; the assessment that fills it runs in
        // `reassess_workspaces`, which the poll below may or may not reach.
        self.sync_assessment_status();
        if self.last_selection_stale_poll.elapsed() >= std::time::Duration::from_secs(5) {
            self.last_selection_stale_poll = std::time::Instant::now();
            self.refresh_staleness();
        }
    }

    /// Return the change ID of the currently focused revision (cursor or workspace head).
    fn focused_change_id(&self) -> Option<String> {
        let ws = self.workspace_list.selected_workspace()?;
        if let Some(i) = self.revision_cursor {
            ws.revisions.get(i).map(|r| r.change_id.clone())
        } else {
            Some(ws.change_id.clone())
        }
    }

    /// Fetch and cache the diff summary for the currently focused revision.
    fn ensure_files_cached(&mut self) {
        let Some(change_id) = self.focused_change_id() else {
            return;
        };
        if self.cached_files.contains_key(&change_id) {
            return;
        }
        if let Ok(files) = jujutsu::revision_diff_summary(&self.ctx, &change_id) {
            self.cached_files.insert(change_id, files);
        }
    }

    /// The settings a confirmed sync or close/transfer runs with.
    fn run_settings(&self) -> RunSettings {
        RunSettings {
            workspace_path: self.config.workspace_path.clone(),
            repo_name: self.repo_name.clone(),
            author: self.config.ji_author.clone(),
            preserve_finder_xattrs: self.config.preserve_finder_xattrs,
        }
    }

    /// What closing `source` with Abandon would take, from the listed workspaces.
    fn abandonable_revisions(&self, source: &str) -> Vec<jujutsu::RevisionInfo> {
        commands::close::abandonable_revisions(
            source,
            self.workspace_list
                .workspaces()
                .iter()
                .map(|ws| (ws.name.as_str(), ws.revisions.as_slice())),
        )
    }

    /// Build the list of target workspaces for the sync/close dialog.
    fn build_target_list(&self, source_name: &str) -> Vec<TargetWorkspace> {
        self.workspace_list
            .workspaces()
            .iter()
            .filter(|ws| ws.name != source_name)
            .map(|ws| TargetWorkspace {
                name: ws.name.clone(),
                change_id: ws.change_id.clone(),
                path: ws.path.clone(),
            })
            .collect()
    }

    // -----------------------------------------------------------------------
    // Inline execution (runs jj commands while TUI stays open)
    // -----------------------------------------------------------------------

    /// In-place stale refresh of the sync dialog: full list refresh
    /// (probe-first, see `refresh`), executable-input re-resolution by name,
    /// recompute, and the warning banner. User selections survive.
    fn stale_refresh_sync_dialog(&mut self, dialog: &mut SyncDialog) {
        self.refresh();
        // If the refresh could not produce reliable list data, do not
        // re-resolve the dialog from the stale list. Leave the prior plan,
        // surface the reason, and let the gate refuse the next Enter.
        if let Some(block) = self.dialog_open_block {
            dialog.notice = vec![format!("{} — retry", block.reason())];
            return;
        }
        let src_name = dialog.source_name.clone();
        let source_path = self
            .workspace_list
            .workspaces()
            .iter()
            .find(|w| w.name == src_name)
            .map(|w| w.path.clone());
        let targets = self.build_target_list(&src_name);
        // Baseline = op head as of the refresh() above (captured before this
        // re-read of list-derived data, so an external op in the refresh window
        // is caught by the next gate, not masked); see fresh_op_head.
        let baseline = self.fresh_op_head.clone();
        let notices = vec![
            "repo state changed — review the refreshed plan and press Enter to proceed".to_string(),
        ];
        let mut notices = notices;
        notices.extend(dialog.refresh_entries(source_path, targets));
        dialog.recompute();
        dialog.set_freshness_baseline(baseline);
        dialog.notice = notices;
        self.sync_graph_to_sync(dialog);
    }

    /// In-place stale refresh of the close/transfer dialog: full list
    /// refresh (probe-first), re-resolution of every executable input by
    /// name (source path, revisions, bookmarks, target entries), selected-
    /// operation restore by identity, and the warning banner. User
    /// selections (operation, toggles, target-by-name) survive.
    fn stale_refresh_close_dialog(&mut self, dialog: &mut CloseDialog, op: Operation) {
        self.refresh();
        // If the refresh could not produce reliable list data, do not
        // re-resolve from the stale list. Leave the prior plan, surface the
        // reason, and let the gate refuse the next Enter.
        if let Some(block) = self.dialog_open_block {
            dialog.notice = vec![format!("{} — retry", block.reason())];
            return;
        }
        let src_name = dialog.workspace_name.clone();
        let intent = dialog.intent;
        let prev_target = dialog.selected_target().map(|t| t.name.clone());

        let mut notices = vec![
            "repo state changed — review the refreshed plan and press Enter to proceed".to_string(),
        ];

        // Re-resolve the source entry and its bookmark context from the
        // refreshed list (same construction as the open handlers).
        let mut bm_notice: Option<String> = None;
        let singular = match jj_utils::identify_singular_bookmark(
            &self.ctx,
            &self.config.workspace_path,
            &self.repo_name,
            &src_name,
        ) {
            Ok(found) => found.map(|bm| bm.name),
            Err(e) => {
                bm_notice = Some(format!("bookmark lookup failed: {e:#}"));
                None
            }
        };
        let src_entry = self
            .workspace_list
            .workspaces()
            .iter()
            .find(|w| w.name == src_name)
            .map(|ws| {
                let bookmarks: Vec<String> = ws
                    .bookmarks_at_head
                    .iter()
                    .chain(ws.bookmarks_behind.iter())
                    .filter(|(name, _)| singular.as_ref() != Some(name))
                    .map(|(name, _)| name.clone())
                    .collect();
                (ws.path.clone(), ws.revisions.clone(), bookmarks)
            });
        let targets = self.build_target_list(&src_name);
        // Baseline = op head as of the refresh() above (captured before this
        // re-read of list-derived data, so an external op in the refresh window
        // is caught by the next gate, not masked); see fresh_op_head.
        let baseline = self.fresh_op_head.clone();

        if let Some(msg) = bm_notice {
            dialog.notice.push(msg);
        }
        match src_entry {
            Some((path, revisions, bookmarks)) => {
                dialog.workspace_path = path;
                dialog.revisions = revisions;
                dialog.abandon_revisions = self.abandonable_revisions(&src_name);
                if intent == DialogIntent::Close {
                    dialog.bookmarks = bookmarks;
                }
                dialog.source_missing = false;
            }
            None => {
                notices.push(format!("source workspace {src_name} no longer exists"));
                dialog.source_missing = true;
            }
        }

        // Target entries: preserve selection by name; a vanished selection
        // disables target-consuming ops (disposal ops stay available) until
        // the user explicitly reselects.
        dialog.targets = targets;
        dialog.target_unavailable = None;
        match prev_target
            .as_deref()
            .and_then(|n| dialog.targets.iter().position(|t| t.name == n))
        {
            Some(idx) => dialog.target_index = idx,
            None => {
                dialog.target_index = 0;
                if prev_target.is_some() {
                    notices.push(
                        "previous target no longer exists — target operations disabled until \
                         you reselect"
                            .to_string(),
                    );
                    dialog.target_unavailable =
                        Some("previous target no longer exists".to_string());
                }
            }
        }

        dialog.recompute_close_mode();
        dialog.set_freshness_baseline(baseline);

        // Restore the selected operation by identity; clamp if it vanished.
        dialog.jump_to(op);
        if dialog.selected_op() != Some(op) {
            let len = dialog.all_operations().len();
            dialog.selected_index = dialog.selected_index.min(len.saturating_sub(1));
            notices.push("previously selected operation is no longer available".to_string());
        }
        dialog.notice = notices;
        self.sync_graph_to_close(dialog);
    }

    /// The selected workspace as the source a Create dialog opens on, or why
    /// it cannot be one.
    fn capture_create_source(&mut self) -> Result<commands::create::SourceExpectation, String> {
        let Some(ws) = self.workspace_list.selected_workspace() else {
            return Err("cannot create: no workspace is selected".to_string());
        };
        let (name, root, change_id) = (ws.name.clone(), ws.path.clone(), ws.change_id.clone());
        // Assessed through `root_state()`, not through the bare path: a row jj
        // could not resolve has an *empty* path plus a diagnostic, and
        // assessing the empty path would relabel that diagnostic as
        // `MissingRoot { root: "" }`, which names no real path and would
        // replace the only explanation the user has.
        let assessment = ws.root_state().and_then(|state| self.ctx.assess(state));
        if let Err(refusal) = create_roots_refusal(&self.ctx, &name, &root, assessment) {
            if refusal.undetermined {
                self.block(Self::UNDETERMINED_BLOCK);
            }
            return Err(refusal.text);
        }
        commands::create::SourceExpectation::capture(&name, &root, &change_id).map_err(|e| {
            format!(
                "cannot create from the source workspace at {}: {e:#}",
                approvals::render_path(&root)
            )
        })
    }

    /// Approve the pending hook batch and release the deferred creation.
    ///
    /// The templates confirmed here ride along on the gate result: the
    /// post-raw-mode revalidation accepts them without a second look, because
    /// the user read them a moment ago.
    fn confirm_hook_approval(pending: PendingApproval) -> Outcome {
        let PendingApproval {
            mut params,
            unapproved,
            form,
        } = pending;
        params.gate.just_confirmed = unapproved.into_iter().map(|c| c.template).collect();
        Outcome::Run {
            effect: Box::new(PendingHandoff::Create { params, form }),
            then: Mode::List,
        }
    }

    // -----------------------------------------------------------------------
    // Event handling
    // -----------------------------------------------------------------------

    /// Mouse input scrolls, selects and edits a dialog's payload; it never
    /// changes which mode is showing.
    fn handle_mouse(&mut self, mouse: crossterm::event::MouseEvent, mode: Mode) -> Mode {
        match mode {
            Mode::Bookmarks(mut dialog) => {
                self.handle_mouse_bookmarks(mouse, &mut dialog);
                Mode::Bookmarks(dialog)
            }
            Mode::UpdateStale(mut update) => {
                if let Some(dlg) = &mut update.diff {
                    match mouse.kind {
                        MouseEventKind::ScrollUp => dlg.handle_key(KeyCode::Up),
                        MouseEventKind::ScrollDown => dlg.handle_key(KeyCode::Down),
                        _ => {}
                    }
                }
                Mode::UpdateStale(update)
            }
            Mode::Create(mut form) => {
                let area = self.content_area;
                let hit = form.dialog.hit_test(area, mouse.column, mouse.row);
                match (mouse.kind, hit) {
                    (MouseEventKind::Down(MouseButton::Left), Some((fi, off))) => {
                        form.dialog.click_at(fi, off);
                    }
                    (MouseEventKind::Drag(MouseButton::Left), Some((fi, off))) => {
                        form.dialog.drag_to(fi, off);
                    }
                    _ => {}
                }
                Mode::Create(form)
            }
            mode => {
                self.handle_mouse_panes(mouse, &mode);
                mode
            }
        }
    }

    fn handle_mouse_bookmarks(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        dialog: &mut BookmarksDialog,
    ) {
        let pos = Position::new(mouse.column, mouse.row);
        if dialog.new_popup.is_some() {
            return;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(zone) = dialog.hit_test(self.workspace_area, mouse.column, mouse.row) {
                    match zone {
                        bookmarks_dialog::HitZone::NewBookmark => {
                            dialog.open_new_popup();
                        }
                        bookmarks_dialog::HitZone::ToggleTug => {
                            dialog.action = bookmarks_dialog::BookmarkAction::Tug;
                        }
                        bookmarks_dialog::HitZone::ToggleDelete => {
                            dialog.action = bookmarks_dialog::BookmarkAction::Delete;
                        }
                        bookmarks_dialog::HitZone::BookmarkEntry(idx) => {
                            dialog.click_entry(idx);
                        }
                    }
                }
            }
            MouseEventKind::ScrollUp => {
                if self.graph_area.contains(pos) && !self.show_help {
                    self.graph_pane.scroll_up();
                } else {
                    dialog.move_up();
                }
            }
            MouseEventKind::ScrollDown => {
                if self.graph_area.contains(pos) && !self.show_help {
                    self.graph_pane.scroll_down(self.graph_visible_height);
                } else {
                    dialog.move_down();
                }
            }
            _ => {}
        }
    }

    /// Mouse input for every mode whose payload, if any, the mouse leaves
    /// alone.
    fn handle_mouse_panes(&mut self, mouse: crossterm::event::MouseEvent, mode: &Mode) {
        if matches!(mode, Mode::List) {
            let pos = Position::new(mouse.column, mouse.row);
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    if self.workspace_area.contains(pos) {
                        self.focus = Focus::Workspaces;
                        if self.left_panel == LeftPanel::Workspaces {
                            let inner_y =
                                (mouse.row.saturating_sub(self.workspace_area.y + 2)) as usize;
                            self.workspace_list.select_index(inner_y);
                            self.on_selection_changed();
                            if self.show_files {
                                self.ensure_files_cached();
                            }
                        } else if self.left_panel == LeftPanel::OpLog
                            && let Some(pane) = &self.op_log_pane
                        {
                            let la = pane.list_area();
                            if la.contains(pos) {
                                // +2: skip border + header row
                                let inner_y = (mouse.row.saturating_sub(la.y + 2)) as usize;
                                if let Some(pane) = &mut self.op_log_pane {
                                    pane.select_visual_row(inner_y);
                                    self.op_graph_debounce = std::time::Instant::now();
                                }
                            }
                        }
                    } else if self.graph_area.contains(pos) && !self.show_help {
                        if self.focus == Focus::Graph {
                            self.click_graph_revision(mouse.row);
                        } else {
                            self.focus = Focus::Graph;
                        }
                    }
                }
                MouseEventKind::ScrollUp => {
                    if self.left_panel == LeftPanel::OpLog {
                        if let Some(pane) = &self.op_log_pane {
                            if pane.list_area().contains(pos) {
                                if let Some(pane) = &mut self.op_log_pane {
                                    pane.scroll_list_up();
                                    self.op_graph_debounce = std::time::Instant::now();
                                }
                            } else if pane.detail_area().contains(pos) {
                                if let Some(pane) = &mut self.op_log_pane {
                                    pane.scroll_detail_up();
                                }
                            } else if self.graph_area.contains(pos) && !self.show_help {
                                self.graph_pane.scroll_up();
                            }
                        }
                    } else if self.workspace_list.desc_area().contains(pos) {
                        self.workspace_list.scroll_desc_up();
                    } else if self.graph_area.contains(pos) && !self.show_help {
                        self.graph_pane.scroll_up();
                    }
                }
                MouseEventKind::ScrollDown => {
                    if self.left_panel == LeftPanel::OpLog {
                        if let Some(pane) = &self.op_log_pane {
                            if pane.list_area().contains(pos) {
                                if let Some(pane) = &mut self.op_log_pane {
                                    pane.scroll_list_down();
                                    self.op_graph_debounce = std::time::Instant::now();
                                }
                            } else if pane.detail_area().contains(pos) {
                                if let Some(pane) = &mut self.op_log_pane {
                                    pane.scroll_detail_down();
                                }
                            } else if self.graph_area.contains(pos) && !self.show_help {
                                self.graph_pane.scroll_down(self.graph_visible_height);
                            }
                        }
                    } else if self.workspace_list.desc_area().contains(pos) {
                        self.workspace_list.scroll_desc_down();
                    } else if self.graph_area.contains(pos) && !self.show_help {
                        self.graph_pane.scroll_down(self.graph_visible_height);
                    }
                }
                _ => {}
            }
        }
    }

    /// Route a key to the handler of the mode it was typed into. The mode
    /// comes in by value and the next one goes out in the returned [`Step`].
    fn handle_key(&mut self, key: crossterm::event::KeyEvent, mode: Mode) -> Step {
        if key.kind != KeyEventKind::Press {
            return Step::Stay(mode);
        }
        match mode {
            Mode::List if self.left_panel == LeftPanel::OpLog => self.handle_key_op_log(key),
            Mode::List => self.handle_key_list(key),
            Mode::ApproveHooks(pending) => self.handle_key_approve_hooks(key, pending),
            Mode::Copy(dialog) => self.handle_key_copy(key, dialog),
            Mode::Bookmarks(dialog) => self.handle_key_bookmarks(key, dialog),
            Mode::Sync(dialog) => self.handle_key_sync(key, dialog),
            Mode::Create(form) => self.handle_key_create(key, form),
            Mode::Close(dialog) => self.handle_key_close(key, dialog),
            Mode::ConfirmRemoveFiles(prompt) => self.handle_key_confirm_remove_files(key, prompt),
            Mode::ConfirmForget(pending) => self.handle_key_confirm_forget(key, pending),
            Mode::Split(picker) => self.handle_key_split(key, picker),
            Mode::StaleAlert => self.handle_key_stale_alert(key),
            Mode::UpdateStale(update) => self.handle_key_update_stale_dialog(key, update),
            // An operation is finishing; keys are dropped as they arrive.
            mode @ Mode::Working { .. } => Step::Stay(mode),
            Mode::ConfigWarning { resume } => self.handle_key_config_warning(key, resume),
            Mode::OpRestore(op) => Self::handle_key_op_restore(key, op),
            Mode::UndoRedoConfirm { is_redo } => self.handle_key_undo_redo_confirm(key, is_redo),
        }
    }

    /// Turn a committed intent into its outcome. Exhaustive: every
    /// confirmation ends in a queued effect, a follow-up prompt, or a notice.
    fn resolve(&mut self, intent: Intent) -> Outcome {
        // A confirmation that cannot proceed says why and keeps its dialog,
        // so the user can fix what is missing and confirm again.
        let refuse = |text: &str, level: StatusLevel, then: Mode| Outcome::Report {
            notice: Notice::new(text.to_string(), level),
            then,
        };
        match intent {
            Intent::Create(mut form) => {
                if let Some(what) = form.dialog.mark_missing() {
                    let text = format!("enter {what} to create a workspace");
                    return refuse(&text, StatusLevel::Warning, Mode::Create(form));
                }
                // Filesystem-only, so it runs here; the probe it gates, the
                // source check and the approval store run in the job.
                self.reassess_workspaces();
                Outcome::Run {
                    effect: Box::new(PendingHandoff::ConfirmCreate(Box::new(ConfirmCreate {
                        form,
                        config: self.config.clone(),
                        repo_name: self.repo_name.clone(),
                        approval: self.approval_state.clone(),
                        probe: ProbeRequest {
                            last: self.last_stale_probe_op_head.clone(),
                            paths: self.ws_probe_paths(),
                        },
                    }))),
                    then: Mode::List,
                }
            }
            Intent::ApproveHooks(pending) => Self::confirm_hook_approval(pending),
            // Back to the form as the user left it: declining is as often
            // "change something first" as "not this".
            Intent::DeclineHooks(pending) => Outcome::Report {
                notice: Notice::new(
                    "hook commands were not approved, so nothing was created".to_string(),
                    StatusLevel::Warning,
                ),
                then: Mode::Create(*pending.form),
            },
            Intent::AcceptConfigWarnings { resume } => {
                self.config.warnings.clear();
                Outcome::Ask(Prompt::Create(resume))
            }
            Intent::Sync(dialog) => {
                if !dialog.has_operation() {
                    let (text, level) = match dialog.sync_info().map(|info| &info.mode) {
                        Some(commands::types::SyncMode::InSync) => (
                            "already in sync — nothing to do".to_string(),
                            StatusLevel::Info,
                        ),
                        Some(commands::types::SyncMode::Error(e)) => {
                            (format!("cannot sync: {e}"), StatusLevel::Error)
                        }
                        _ => ("sync mode not detected".to_string(), StatusLevel::Error),
                    };
                    return refuse(&text, level, Mode::Sync(dialog));
                }
                let label = format!(
                    "sync {} → {}",
                    dialog.source_name,
                    dialog
                        .selected_target()
                        .map(|t| t.name.as_str())
                        .unwrap_or("?")
                );
                Outcome::Run {
                    effect: Box::new(PendingHandoff::ConfirmSync(Box::new(ConfirmSync {
                        dialog,
                        settings: self.run_settings(),
                        blocked: self.dialog_open_block.is_some(),
                        label,
                    }))),
                    then: Mode::List,
                }
            }
            Intent::CloseOrTransfer(dialog) => {
                let Some(op) = dialog.selected_op() else {
                    return refuse(
                        "no operation is available for this workspace",
                        StatusLevel::Warning,
                        Mode::Close(dialog),
                    );
                };
                let label = match dialog.intent {
                    DialogIntent::Close => format!("close {}", dialog.workspace_name),
                    DialogIntent::Transfer => {
                        let tgt = dialog
                            .selected_target()
                            .map(|t| t.name.as_str())
                            .unwrap_or("?");
                        format!("transfer {} → {tgt}", dialog.workspace_name)
                    }
                };
                // The gate and the plan's remaining reads run in the job; a
                // close that leaves files asks about them afterwards.
                Outcome::Run {
                    effect: Box::new(PendingHandoff::ConfirmClose(Box::new(ConfirmClose {
                        dialog,
                        op,
                        settings: self.run_settings(),
                        blocked: self.dialog_open_block.is_some(),
                        label,
                    }))),
                    then: Mode::List,
                }
            }
            Intent::CopyCommands(dialog) => {
                let text = dialog
                    .selected_op()
                    .map(|op| cmd_spans::lines_to_plain(&dialog.planned_commands(op)));
                let Some(text) = text.filter(|text| !text.is_empty()) else {
                    return refuse(
                        "no planned commands to copy",
                        StatusLevel::Warning,
                        Mode::Close(dialog),
                    );
                };
                // The dialog stays open, so the commands can still be run.
                self.copy_reporting(
                    &text,
                    "copied to clipboard".to_string(),
                    false,
                    Mode::Close(dialog),
                )
            }
            Intent::Copy(dialog) => {
                let Some(value) = dialog.selected_value() else {
                    return refuse(
                        "nothing is selected to copy",
                        StatusLevel::Warning,
                        Mode::Copy(dialog),
                    );
                };
                let copied = format!("copied {}", approvals::render_line(value));
                let value = value.to_string();
                self.copy_reporting(&value, copied, false, Mode::List)
            }
            Intent::CopyStatus => {
                let text = self.status.plain_text();
                self.copy_reporting(
                    &text,
                    "copied the status to the clipboard".to_string(),
                    true,
                    Mode::List,
                )
            }
            Intent::BookmarkBatch(dialog) => {
                if !dialog.has_selection() {
                    return refuse(
                        "no bookmark is selected — Space selects one, a selects all",
                        StatusLevel::Warning,
                        Mode::Bookmarks(dialog),
                    );
                }
                let names = dialog.selected_bookmark_names();
                let subject = dialog.subject().clone();
                let effect = match dialog.action {
                    bookmarks_dialog::BookmarkAction::Tug => PendingHandoff::BookmarkTug {
                        names,
                        head_id: dialog.head_id.clone(),
                        subject,
                    },
                    bookmarks_dialog::BookmarkAction::Delete => {
                        PendingHandoff::BookmarkDelete { names, subject }
                    }
                };
                // The dialog stays open and is rebuilt after the batch.
                Outcome::Run {
                    effect: Box::new(effect),
                    then: Mode::Bookmarks(dialog),
                }
            }
            Intent::BookmarkCreate(dialog) => {
                let Some((name, change_id)) = dialog.confirm_new_popup() else {
                    return refuse(
                        "enter a name for the new bookmark",
                        StatusLevel::Warning,
                        Mode::Bookmarks(dialog),
                    );
                };
                Outcome::Run {
                    effect: Box::new(PendingHandoff::BookmarkCreate { name, change_id }),
                    then: Mode::List,
                }
            }
            Intent::Split(picker) => {
                let picked = picker.selected_revision().map(|rev| rev.change_id.clone());
                match picked {
                    Some(change_id) => Outcome::Run {
                        effect: Box::new(PendingHandoff::Split { change_id }),
                        then: Mode::List,
                    },
                    None => refuse(
                        "no revision is selected to split",
                        StatusLevel::Warning,
                        Mode::Split(picker),
                    ),
                }
            }
            Intent::RemoveFiles(RemovePrompt {
                dir,
                closes_current,
                ..
            }) => {
                if closes_current {
                    self.action = Some(post_close_action(&self.close_cd));
                }
                // The deletion is deferred to the drain; the list is what the
                // next render shows, not a prompt for a path already taken.
                Outcome::Run {
                    effect: Box::new(PendingHandoff::RemoveDirAll { dir }),
                    then: Mode::List,
                }
            }
            // Revalidated in the job, before the forget.
            Intent::Forget(pending) => Outcome::Run {
                effect: Box::new(PendingHandoff::WorkspaceForget { pending }),
                then: Mode::List,
            },
            Intent::KeepFiles(RemovePrompt { closes_current, .. }) => {
                if closes_current {
                    self.action = Some(post_close_action(&self.close_cd));
                }
                Outcome::Run {
                    effect: Box::new(PendingHandoff::KeepFiles),
                    then: Mode::List,
                }
            }
            Intent::StartDiff(update) => Outcome::Load {
                job: machine::DiffLoad::of(self.ctx.clone(), update.target.clone()),
                then: Mode::UpdateStale(update),
            },
            Intent::UpdateStale(update) => Outcome::Run {
                effect: Box::new(PendingHandoff::UpdateWorkspaceStale { ws: update.target }),
                then: Mode::List,
            },
            Intent::SaveDiff(update) => {
                if let Some(text) = Self::diff_missing(&update) {
                    return refuse(text, StatusLevel::Warning, Mode::UpdateStale(update));
                }
                let args = update
                    .diff
                    .as_ref()
                    .and_then(UpdateStaleDiffDialog::save_diff_args);
                match args {
                    Some((ws, commit_id, kind, rel_path)) => Outcome::Run {
                        effect: Box::new(PendingHandoff::SaveDiff {
                            ws,
                            commit_id,
                            kind,
                            rel_path,
                        }),
                        then: Mode::UpdateStale(update),
                    },
                    None => refuse(
                        "nothing to save: no file is selected",
                        StatusLevel::Warning,
                        Mode::UpdateStale(update),
                    ),
                }
            }
            Intent::SaveAllDiffs(update) => {
                if let Some(text) = Self::diff_missing(&update) {
                    return refuse(text, StatusLevel::Warning, Mode::UpdateStale(update));
                }
                let Some(dlg) = &update.diff else {
                    unreachable!("diff_missing refuses a dialog with no diff");
                };
                let update_stale_dialog::SaveAllDiffsArgs {
                    ws,
                    commit_id,
                    items,
                    skipped_directories,
                } = dlg.save_all_diffs_args();
                Outcome::Run {
                    effect: Box::new(PendingHandoff::SaveAllDiffs {
                        ws,
                        commit_id,
                        items,
                        skipped_directories,
                    }),
                    then: Mode::UpdateStale(update),
                }
            }
            Intent::OpRestore(SelectedOperation { id: op_id, .. }) => {
                // Confirmation captures the head as it reads now, and the job
                // requires it to be unchanged. The operation was chosen against
                // a log the user was looking at, and the restore happens an
                // unbounded interval later, so without this the selection
                // authorizes a rewrite of a repository state nobody inspected.
                //
                // The markers are read, not resolved: resolving several asks
                // jj, which is the job's work.
                match self.observed_op_heads() {
                    Ok(observed) => Outcome::Run {
                        effect: Box::new(PendingHandoff::OpRestoreFromLog { op_id, observed }),
                        then: Mode::List,
                    },
                    Err(e) => Outcome::Report {
                        notice: Notice::new(
                            format!("cannot restore that operation: {e:#}"),
                            StatusLevel::Error,
                        ),
                        then: Mode::List,
                    },
                }
            }
            Intent::UndoRedoRequest { is_redo } => {
                if !self.can_undo_redo(is_redo) {
                    let verb = if is_redo { "redo" } else { "undo" };
                    return refuse(&format!("nothing to {verb}"), StatusLevel::Info, Mode::List);
                }
                self.try_undo_redo(is_redo)
            }
            Intent::UndoRedoConfirm { is_redo } => {
                // Confirmation captures a *fresh* head, which then becomes what
                // the job re-checks against. Reusing the head that failed the
                // rule would authorize the restore against a state the user was
                // shown because it no longer held.
                match self.observed_op_heads() {
                    Ok(observed) => self.execute_undo_redo(is_redo, Authorize::Observed(observed)),
                    Err(e) => Outcome::Report {
                        notice: Notice::new(
                            format!("cannot undo or redo: {e:#}"),
                            StatusLevel::Error,
                        ),
                        then: Mode::List,
                    },
                }
            }
            // The alert stays up until the update succeeds.
            Intent::ResolveStale => Outcome::Run {
                effect: Box::new(PendingHandoff::UpdateStaleSequence),
                then: Mode::StaleAlert,
            },
        }
    }

    fn handle_key_op_log(&mut self, key: crossterm::event::KeyEvent) -> Step {
        match key.code {
            KeyCode::Char('o') | KeyCode::Esc if self.focus == Focus::Workspaces => {
                self.leave_op_log();
            }
            KeyCode::Esc if self.focus == Focus::Graph => {
                self.focus = Focus::Workspaces;
            }
            KeyCode::Tab if !self.show_help => {
                self.focus = match self.focus {
                    Focus::Workspaces => Focus::Graph,
                    Focus::Graph => Focus::Workspaces,
                };
            }
            KeyCode::Char('?' | '/') => {
                self.show_help = !self.show_help;
                if self.show_help {
                    self.focus = Focus::Workspaces;
                }
            }
            KeyCode::Char('s') if self.focus == Focus::Workspaces => {
                if let Some(pane) = &mut self.op_log_pane {
                    pane.toggle_snapshots();
                    self.op_graph_debounce = std::time::Instant::now();
                }
            }
            KeyCode::Char('R') if self.focus == Focus::Workspaces => {
                if let Some(op) = self
                    .op_log_pane
                    .as_ref()
                    .and_then(|p| p.selected_operation())
                {
                    return Step::Stay(Mode::OpRestore(SelectedOperation {
                        id: op.id.clone(),
                        description: op.description.clone(),
                    }));
                }
                return Step::StayWith(
                    Mode::List,
                    Notice::new(
                        "no operation is selected to restore".to_string(),
                        StatusLevel::Warning,
                    ),
                );
            }
            // Graph scroll
            KeyCode::Up if self.focus == Focus::Graph => {
                self.graph_pane.scroll_up();
            }
            KeyCode::Down if self.focus == Focus::Graph => {
                self.graph_pane.scroll_down(self.graph_visible_height);
            }
            KeyCode::Char('k') if self.focus == Focus::Graph => {
                self.graph_pane.scroll_up();
            }
            KeyCode::Char('j') if self.focus == Focus::Graph => {
                self.graph_pane.scroll_down(self.graph_visible_height);
            }
            KeyCode::Char('u') if self.focus == Focus::Graph => {
                self.graph_pane.scroll_up_half(self.graph_visible_height);
            }
            KeyCode::Char('d') if self.focus == Focus::Graph => {
                self.graph_pane.scroll_down_half(self.graph_visible_height);
            }
            // Op log list navigation
            KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k')
                if self.focus == Focus::Workspaces =>
            {
                if let Some(pane) = &mut self.op_log_pane
                    && pane.handle_key(key.code)
                {
                    self.op_graph_debounce = std::time::Instant::now();
                }
            }
            KeyCode::Char('Z') if self.focus == Focus::Workspaces => {
                return Step::Commit(Intent::UndoRedoRequest { is_redo: false });
            }
            KeyCode::Char('Y') if self.focus == Focus::Workspaces => {
                return Step::Commit(Intent::UndoRedoRequest { is_redo: true });
            }
            _ => {}
        }
        Step::Stay(Mode::List)
    }

    fn handle_key_list(&mut self, key: crossterm::event::KeyEvent) -> Step {
        match key.code {
            KeyCode::Char('q') => {
                self.action = Some(Action::Quit);
            }
            KeyCode::Esc if self.focus == Focus::Graph => {
                self.focus = Focus::Workspaces;
            }
            KeyCode::Tab if !self.show_help => {
                self.focus = match self.focus {
                    Focus::Workspaces => Focus::Graph,
                    Focus::Graph => Focus::Workspaces,
                };
            }
            // Arrow keys: always route to the focused pane
            KeyCode::Up if self.focus == Focus::Graph => {
                self.graph_pane.scroll_up();
            }
            KeyCode::Down if self.focus == Focus::Graph => {
                self.graph_pane.scroll_down(self.graph_visible_height);
            }
            KeyCode::Up | KeyCode::Down | KeyCode::Char('k' | 'j')
                if self.focus == Focus::Workspaces =>
            {
                self.workspace_list.handle_key(key.code);
                self.on_selection_changed();
                if self.show_files {
                    self.ensure_files_cached();
                }
            }
            KeyCode::Right => {
                self.move_revision_cursor_right();
            }
            KeyCode::Left => {
                self.move_revision_cursor_left();
            }
            // Vim keys: graph scroll when graph focused, workspace nav when workspace focused
            KeyCode::Char('k') if self.focus == Focus::Graph => {
                self.graph_pane.scroll_up();
            }
            KeyCode::Char('j') if self.focus == Focus::Graph => {
                self.graph_pane.scroll_down(self.graph_visible_height);
            }
            KeyCode::Char('u') if self.focus == Focus::Graph => {
                self.graph_pane.scroll_up_half(self.graph_visible_height);
            }
            KeyCode::Char('d') if self.focus == Focus::Graph => {
                self.graph_pane.scroll_down_half(self.graph_visible_height);
            }
            KeyCode::Char('P') if self.focus == Focus::Workspaces => {
                self.clear_status();
            }
            KeyCode::Char('p') if self.focus == Focus::Workspaces => {
                if !self.status.is_empty() {
                    return Step::Commit(Intent::CopyStatus);
                }
            }
            KeyCode::Char('u') if self.focus == Focus::Workspaces => {
                // Assess here, where the row was selected, so the dialog and the
                // handoffs it queues all carry one handle; this assessment
                // produces the target. The drain revalidates it again.
                let selected = self
                    .workspace_list
                    .selected_workspace()
                    .filter(|ws| self.workspace_list.is_stale(&ws.name))
                    .map(|ws| (ws.name.clone(), ws.path.clone()));
                if let Some((name, path)) = selected {
                    let assessed = self
                        .ctx
                        .assess_workspace(&name, jujutsu::WorkspaceRoot::Resolved(&path));
                    match assessed {
                        Ok(Ok(workspace)) => {
                            return Step::Stay(Mode::UpdateStale(UpdateStale {
                                target: workspace,
                                progress: None,
                                diff: None,
                            }));
                        }
                        Ok(Err(issue)) => {
                            return Step::StayWith(
                                Mode::List,
                                Notice::new(
                                    format!("cannot update {name}: {issue}"),
                                    StatusLevel::Error,
                                ),
                            );
                        }
                        Err(e) => {
                            return Step::StayWith(
                                Mode::List,
                                Notice::new(
                                    format!("cannot update {name}: {e:#}"),
                                    StatusLevel::Error,
                                ),
                            );
                        }
                    }
                }
            }
            KeyCode::Char('?' | '/') => {
                self.show_help = !self.show_help;
                if self.show_help {
                    self.focus = Focus::Workspaces;
                }
            }
            // Workspace actions, only when workspace pane is focused
            KeyCode::Enter if self.focus == Focus::Workspaces => {
                // Selection, not application: the `cd` is emitted after the
                // event loop exits, so what is stored is a destination carrying
                // the identity that will be revalidated then. A destination ji
                // has no usable path for is refused here, where the user can
                // still see why. The refusal says "no usable path" rather than
                // "no directory" because jj may supply no root, or ji may fail to
                // resolve a present directory.
                let Some(name) = self
                    .workspace_list
                    .selected_workspace()
                    .map(|ws| ws.name.clone())
                else {
                    return Step::Stay(Mode::List);
                };
                // By name, against a fresh registry read, not from the cached
                // row: a transient root-rendering failure can recover, or a
                // recorded path become resolvable again, without moving the op
                // head, and the list is rebuilt on op-head movement. Selecting
                // from the cached row would keep refusing a destination that
                // is now reachable.
                match self.ctx.select_switch_target_by_name(&name) {
                    Ok(Ok(target)) => self.action = Some(Action::SwitchTo(target)),
                    Ok(Err(refusal)) => self.set_status(refusal, StatusLevel::Error),
                    Err(e) => {
                        self.block(Self::UNDETERMINED_BLOCK);
                        self.set_status(
                            format!(
                                "could not check the destination {}: {e:#}",
                                approvals::render_line(&name)
                            ),
                            StatusLevel::Error,
                        );
                    }
                }
            }
            KeyCode::Char('n') if self.focus == Focus::Workspaces && self.stale_gate() => {
                return Step::Stay(Mode::StaleAlert);
            }
            KeyCode::Char('n') if self.focus == Focus::Workspaces => {
                let source = match self.capture_create_source() {
                    Ok(source) => source,
                    Err(refusal) => {
                        return Step::StayWith(
                            Mode::List,
                            Notice::new(refusal, StatusLevel::Error),
                        );
                    }
                };
                let ws = self.workspace_list.selected_workspace();
                let revision = if let Some(cursor) = self.revision_cursor {
                    ws.and_then(|w| w.revisions.get(cursor))
                        .map(|r| r.change_id.as_str())
                        .unwrap_or("@")
                } else {
                    ws.map(|w| w.change_id.as_str()).unwrap_or("@")
                };
                let choices: Vec<String> = ws
                    .map(|w| w.revisions.iter().map(|r| r.change_id.clone()).collect())
                    .unwrap_or_default();
                let home = std::env::var("HOME").unwrap_or_default();
                let mut dialog = CreateDialog::new();
                dialog.reset(
                    &self.config.workspace_path,
                    &self.repo_name,
                    revision,
                    &home,
                    &self.ctx.root().to_string_lossy(),
                );
                dialog.set_revision_choices(choices);
                let form = CreateForm { dialog, source };
                if self.config.warnings.is_empty() {
                    return Step::Stay(Mode::Create(form));
                }
                return Step::Stay(Mode::ConfigWarning { resume: form });
            }
            KeyCode::Char('s') if self.focus == Focus::Workspaces => {
                self.refresh();
                if let Some(block) = self.dialog_open_block {
                    return Self::dialog_block_refusal(block);
                }
                if !self.repository_still_ours() {
                    return Step::Stay(Mode::List);
                }
                let gated = self.stale_gate();
                if let Some(ws) = self.workspace_list.selected_workspace() {
                    if gated {
                        return Step::Stay(Mode::StaleAlert);
                    }
                    let targets = self.build_target_list(&ws.name);
                    if !targets.is_empty() {
                        let candidate_ids: Vec<&str> =
                            targets.iter().map(|t| t.change_id.as_str()).collect();
                        let parent_id = jujutsu::closest_ancestor_workspace(
                            &self.ctx,
                            &ws.change_id,
                            &candidate_ids,
                        )
                        .ok()
                        .flatten();
                        let default_target_idx = parent_id
                            .and_then(|id| targets.iter().position(|t| t.change_id == id))
                            .or_else(|| targets.iter().position(|t| t.name == "default"))
                            .unwrap_or(0);
                        let mut dialog = SyncDialog::new(
                            ws.name.clone(),
                            ws.path.clone(),
                            targets,
                            default_target_idx,
                            self.ctx.clone(),
                            self.config.workspace_path.clone(),
                            self.repo_name.clone(),
                        );
                        // Baseline = op head as of the refresh()
                        // above (captured before this list-derived
                        // dialog data was read); see fresh_op_head.
                        dialog.set_freshness_baseline(self.fresh_op_head.clone());
                        self.sync_graph_to_sync(&dialog);
                        return Step::Stay(Mode::Sync(dialog));
                    }
                }
            }
            KeyCode::Char('t') if self.focus == Focus::Workspaces => {
                // Refresh before opening the dialog so workspace data is current.
                self.refresh();
                if let Some(block) = self.dialog_open_block {
                    return Self::dialog_block_refusal(block);
                }
                if !self.repository_still_ours() {
                    return Step::Stay(Mode::List);
                }
                let gated = self.stale_gate();
                if let Some(ws) = self.workspace_list.selected_workspace() {
                    if ws.name == "default" {
                        return Step::Stay(Mode::List);
                    }
                    let orphaned = ws.path.as_os_str().is_empty();
                    if orphaned {
                        // Can't transfer an orphaned workspace (no-op).
                        return Step::Stay(Mode::List);
                    }
                    if gated {
                        return Step::Stay(Mode::StaleAlert);
                    }
                    let targets = self.build_target_list(&ws.name);
                    let candidate_ids: Vec<&str> =
                        targets.iter().map(|t| t.change_id.as_str()).collect();
                    let parent_id = jujutsu::closest_ancestor_workspace(
                        &self.ctx,
                        &ws.change_id,
                        &candidate_ids,
                    )
                    .ok()
                    .flatten();
                    let default_target_idx = parent_id
                        .and_then(|id| targets.iter().position(|t| t.change_id == id))
                        .or_else(|| targets.iter().position(|t| t.name == "default"))
                        .unwrap_or(0);
                    // The transfer dialog has no manual bookmark list to
                    // filter and plans its own placements.
                    let mut dialog = CloseDialog::new(
                        ws.name.clone(),
                        ws.path.clone(),
                        ws.revisions.clone(),
                        self.abandonable_revisions(&ws.name),
                        DialogIntent::Transfer,
                        targets,
                        default_target_idx,
                        self.ctx.clone(),
                        vec![],
                        self.config.workspace_path.clone(),
                        self.repo_name.clone(),
                    );
                    // Baseline = op head as of the refresh() above
                    // (captured before this list-derived dialog data
                    // was read); see fresh_op_head.
                    dialog.set_freshness_baseline(self.fresh_op_head.clone());
                    self.sync_graph_to_close(&dialog);
                    return Step::Stay(Mode::Close(dialog));
                }
            }
            KeyCode::Char('b') if self.focus == Focus::Workspaces && self.stale_gate() => {
                return Step::Stay(Mode::StaleAlert);
            }
            KeyCode::Char('b') if self.focus == Focus::Workspaces => {
                if let Some(ws) = self.workspace_list.selected_workspace() {
                    match jj_utils::find_effective_head(&self.ctx, &ws.name) {
                        Ok(eff) => {
                            return Step::Stay(Mode::Bookmarks(BookmarksDialog::new(ws, eff)));
                        }
                        Err(e) => {
                            let msg = format!("cannot open bookmarks: {e:#}");
                            return Step::StayWith(
                                Mode::List,
                                Notice::new(msg, StatusLevel::Error),
                            );
                        }
                    }
                }
            }
            KeyCode::Char('c') if self.focus == Focus::Workspaces => {
                if let Some(ws) = self.workspace_list.selected_workspace() {
                    return Step::Stay(Mode::Copy(CopyDialog::new(ws, self.revision_cursor)));
                }
            }
            KeyCode::Char('v') if self.focus == Focus::Workspaces && self.stale_gate() => {
                return Step::Stay(Mode::StaleAlert);
            }
            KeyCode::Char('v') if self.focus == Focus::Workspaces => {
                if let Some(ws) = self.workspace_list.selected_workspace()
                    && !ws.revisions.is_empty()
                {
                    return Step::Stay(Mode::Split(RevisionPicker::new(
                        ws.name.clone(),
                        ws.revisions.clone(),
                    )));
                }
            }
            KeyCode::Char('x') if self.focus == Focus::Workspaces => {
                self.refresh();
                let selected = self.workspace_list.selected_workspace();
                if selected.is_none_or(|ws| ws.name == "default") {
                    return Step::Stay(Mode::List);
                }
                // Forgetting is the repair route for every broken state, not
                // just the empty-path one: `NoJjDir`, `DifferentRepoDir`,
                // `DanglingPointer` and the rest keep a non-empty path and
                // would otherwise carry a marker, a diagnostic and no way to
                // act on it. Close is not available for any of them (it would
                // have to load the workspace), so `x` means forget here.
                //
                // Checked *before* the dialog block, and before the stale
                // check, so "forgetting stays reachable": neither an unrelated
                // workspace whose attachment is undetermined nor a failed list
                // rebuild may strand a broken row with no way to act on it, and
                // forgetting touches no working copy. This is safe because the
                // confirmation revalidates against a fresh registry read rather
                // than against the marker the screen was drawn from, so a stale
                // marker cannot cause a wrong forget.
                if let Some(ws) = selected
                    && let Some(reason) = self.workspace_list.broken_reason(&ws.name)
                {
                    return Step::Stay(Mode::ConfirmForget(PendingForget {
                        name: ws.name.clone(),
                        path: ws.path.clone(),
                        reason: reason.to_string(),
                    }));
                }
                if let Some(block) = self.dialog_open_block {
                    return Self::dialog_block_refusal(block);
                }
                if !self.repository_still_ours() {
                    return Step::Stay(Mode::List);
                }
                let gated = self.stale_gate();
                if let Some(ws) = self.workspace_list.selected_workspace() {
                    if gated {
                        return Step::Stay(Mode::StaleAlert);
                    }
                    let targets = self.build_target_list(&ws.name);
                    let candidate_ids: Vec<&str> =
                        targets.iter().map(|t| t.change_id.as_str()).collect();
                    let parent_id = jujutsu::closest_ancestor_workspace(
                        &self.ctx,
                        &ws.change_id,
                        &candidate_ids,
                    )
                    .ok()
                    .flatten();
                    let default_target_idx = parent_id
                        .and_then(|id| targets.iter().position(|t| t.change_id == id))
                        .or_else(|| targets.iter().position(|t| t.name == "default"))
                        .unwrap_or(0);
                    let mut bm_notice: Option<String> = None;
                    let singular_bookmark = match jj_utils::identify_singular_bookmark(
                        &self.ctx,
                        &self.config.workspace_path,
                        &self.repo_name,
                        &ws.name,
                    ) {
                        Ok(found) => found.map(|bm| bm.name),
                        Err(e) => {
                            bm_notice = Some(format!("bookmark lookup failed: {e:#}"));
                            None
                        }
                    };
                    let bookmarks: Vec<String> = ws
                        .bookmarks_at_head
                        .iter()
                        .chain(ws.bookmarks_behind.iter())
                        .filter(|(name, _)| singular_bookmark.as_ref() != Some(name))
                        .map(|(name, _)| name.clone())
                        .collect();
                    let mut dialog = CloseDialog::new(
                        ws.name.clone(),
                        ws.path.clone(),
                        ws.revisions.clone(),
                        self.abandonable_revisions(&ws.name),
                        DialogIntent::Close,
                        targets,
                        default_target_idx,
                        self.ctx.clone(),
                        bookmarks,
                        self.config.workspace_path.clone(),
                        self.repo_name.clone(),
                    );
                    // Baseline = op head as of the refresh() above
                    // (captured before this list-derived dialog data
                    // was read); see fresh_op_head.
                    dialog.set_freshness_baseline(self.fresh_op_head.clone());
                    if let Some(msg) = bm_notice {
                        dialog.notice.push(msg);
                    }
                    self.sync_graph_to_close(&dialog);
                    return Step::Stay(Mode::Close(dialog));
                }
            }
            KeyCode::Char('i') if self.focus == Focus::Workspaces => {
                self.show_files = !self.show_files;
                self.workspace_list.reset_desc_scroll();
                if self.show_files {
                    self.ensure_files_cached();
                }
            }
            KeyCode::Char('r') if self.focus == Focus::Workspaces => {
                self.revision_cursor = None;
                self.workspace_list.toggle_sort();
                self.sync_graph_to_selection();
                if self.show_files {
                    self.ensure_files_cached();
                }
            }
            KeyCode::Char('o') if self.focus == Focus::Workspaces => {
                self.enter_op_log();
            }
            KeyCode::Char('Z') if self.focus == Focus::Workspaces => {
                return Step::Commit(Intent::UndoRedoRequest { is_redo: false });
            }
            KeyCode::Char('Y') if self.focus == Focus::Workspaces => {
                return Step::Commit(Intent::UndoRedoRequest { is_redo: true });
            }
            _ => {}
        }
        Step::Stay(Mode::List)
    }

    /// A mutating dialog refused because the list it would be built from is
    /// not known to be post-snapshot.
    fn dialog_block_refusal(block: DialogBlock) -> Step {
        Step::StayWith(
            Mode::List,
            Notice::new(format!("{} — retry", block.reason()), block.level()),
        )
    }

    fn handle_key_copy(&mut self, key: crossterm::event::KeyEvent, mut dialog: CopyDialog) -> Step {
        match key.code {
            KeyCode::Esc => return Step::Cancel,
            KeyCode::Enter => return Step::Commit(Intent::Copy(dialog)),
            // The change-ID row cycles through the dialog's own revisions;
            // Right moves toward the root, as in the list.
            KeyCode::Left | KeyCode::Right if dialog.selected_is_change_id() => {
                if let Some(change_id) = dialog.cycle_revision(key.code == KeyCode::Right) {
                    let change_id = change_id.to_string();
                    self.highlight_revision(&change_id);
                }
            }
            other => dialog.handle_key(other),
        }
        Step::Stay(Mode::Copy(dialog))
    }

    fn handle_key_bookmarks(
        &mut self,
        key: crossterm::event::KeyEvent,
        mut dialog: BookmarksDialog,
    ) -> Step {
        if dialog.new_popup.is_some() {
            // Delegate to new-bookmark popup
            match key.code {
                KeyCode::Esc => {
                    dialog.close_new_popup();
                    self.sync_graph_to_selection();
                }
                KeyCode::Enter => return Step::Commit(Intent::BookmarkCreate(dialog)),
                // Revision cycling drives the graph pane, so Left/Right
                // stay here; popup Up/Down (field toggle) belong to the
                // dialog.
                KeyCode::Right | KeyCode::Left => {
                    let step = if key.code == KeyCode::Right { 1 } else { -1 };
                    if let Some(change_id) = dialog.new_popup_cycle_revision(step) {
                        let change_id = change_id.to_string();
                        self.highlight_revision(&change_id);
                    }
                }
                _ => dialog.handle_key(key),
            }
        } else {
            match key.code {
                KeyCode::Esc => return Step::Cancel,
                KeyCode::Char('y') | KeyCode::Enter => {
                    return Step::Commit(Intent::BookmarkBatch(dialog));
                }
                _ => dialog.handle_key(key),
            }
        }
        Step::Stay(Mode::Bookmarks(dialog))
    }

    fn handle_key_sync(&mut self, key: crossterm::event::KeyEvent, mut dialog: SyncDialog) -> Step {
        match key.code {
            KeyCode::Esc => {
                self.sync_graph_to_selection();
                return Step::Cancel;
            }
            KeyCode::Char('y') | KeyCode::Enter => {
                // The freshness gate runs in the confirmation's job: on
                // staleness the dialog comes back refreshed, its notice
                // saying why, for re-confirmation.
                return Step::Commit(Intent::Sync(dialog));
            }
            other => {
                // notice is cleared inside handle_key only when the
                // target actually cycles, so the stale-refresh banner
                // survives stray keys until cycle or re-confirm.
                dialog.handle_key(other);
                dialog.recompute();
                self.sync_graph_to_sync(&dialog);
            }
        }
        Step::Stay(Mode::Sync(dialog))
    }

    fn handle_key_create(&mut self, key: crossterm::event::KeyEvent, mut form: CreateForm) -> Step {
        match key.code {
            KeyCode::Esc => return Step::Cancel,
            KeyCode::Enter => return Step::Commit(Intent::Create(form)),
            // Revision cycling drives the graph pane, so it stays here; with
            // the guard false, Left/Right fall through to the dialog's plain
            // cursor moves.
            KeyCode::Left | KeyCode::Right if form.dialog.active_is_revision() => {
                let delta = if key.code == KeyCode::Right { 1 } else { -1 };
                if let Some(id) = form.dialog.cycle_revision(delta) {
                    let id = id.to_string();
                    self.highlight_revision(&id);
                }
            }
            _ => form.dialog.handle_key(key),
        }
        Step::Stay(Mode::Create(form))
    }

    fn handle_key_close(
        &mut self,
        key: crossterm::event::KeyEvent,
        mut dialog: CloseDialog,
    ) -> Step {
        match key.code {
            // Confirm highlighted operation
            KeyCode::Char('y') | KeyCode::Enter => {
                // The freshness gate runs in the confirmation's job: on
                // staleness the dialog comes back refreshed (selections
                // preserved) for re-confirmation.
                return Step::Commit(Intent::CloseOrTransfer(dialog));
            }
            // Copy displayed commands to clipboard
            KeyCode::Char('c') => return Step::Commit(Intent::CopyCommands(dialog)),
            KeyCode::Esc => return Step::Cancel,
            other => {
                if dialog.handle_key(other) {
                    self.sync_graph_to_close(&dialog);
                }
            }
        }
        Step::Stay(Mode::Close(dialog))
    }

    /// `y` deletes the closed workspace's files; `n` or `Esc` keeps them and
    /// finishes the close. Other keys are ignored, so a stray key neither
    /// deletes nor keeps.
    fn handle_key_confirm_remove_files(
        &self,
        key: crossterm::event::KeyEvent,
        prompt: RemovePrompt,
    ) -> Step {
        match key.code {
            KeyCode::Char('y') => Step::Commit(Intent::RemoveFiles(prompt)),
            KeyCode::Char('n') | KeyCode::Esc => Step::Commit(Intent::KeepFiles(prompt)),
            _ => Step::Stay(Mode::ConfirmRemoveFiles(prompt)),
        }
    }

    /// Broken-workspace forget: `y` drops this repository's registration,
    /// `n` or `Esc` cancels, and other keys are ignored.
    ///
    /// Forget is exempt from the involved-workspace hard error and from the
    /// dialog-open block. It is the repair route for exactly these states,
    /// and deregistering a workspace does not require loading it, nor
    /// any of the list-derived plan data those gates protect. What it does
    /// require is a subject that is still the one the user confirmed, and
    /// `jj workspace forget` takes a name: jj has no compare-and-forget
    /// (jj 0.48.0, `cli/src/commands/workspace/forget.rs:35-41`),
    /// so a name forgotten and re-added at a healthy path between the prompt and
    /// the keystroke would be dropped instead.
    ///
    /// So the confirmation is revalidated against a fresh registry read, not
    /// against the cached list the screen was drawn from:
    ///
    /// 1. the repository must still be the one this session anchored;
    /// 2. the name must still be registered;
    /// 3. its registered root must still be the one that was confirmed;
    /// 4. it must still be broken.
    ///
    /// Anything else refuses. The window between this check and the command
    /// itself stays open, as everywhere else in this design.
    fn handle_key_confirm_forget(
        &self,
        key: crossterm::event::KeyEvent,
        pending: PendingForget,
    ) -> Step {
        match key.code {
            KeyCode::Char('y') => Step::Commit(Intent::Forget(pending)),
            KeyCode::Char('n') | KeyCode::Esc => Step::Cancel,
            _ => Step::Stay(Mode::ConfirmForget(pending)),
        }
    }

    /// The four checks above, as one fallible step. `Err` carries the
    /// user-facing refusal.
    /// The op head markers as the op-heads directory holds them: what a
    /// confirmation is taken against. Reads the directory and runs nothing;
    /// a failed read or an empty set refuses.
    fn observed_op_heads(&self) -> Result<OpHeads> {
        let heads = jujutsu::read_op_heads(&self.ctx)?;
        if heads.is_empty() {
            anyhow::bail!(
                "this repository reports no operation head; jj considers that corruption"
            );
        }
        Ok(heads)
    }

    /// Approval modal: `Enter` or `y` approves the batch, `n` or `Esc`
    /// declines back to the Create form, and every other key is ignored, so a
    /// stray key neither approves nor discards anything.
    ///
    /// Declining creates nothing (ji has no mode that creates a workspace
    /// while skipping its hooks), and nothing has been touched, since approval
    /// precedes every mutation.
    fn handle_key_approve_hooks(
        &self,
        key: crossterm::event::KeyEvent,
        pending: PendingApproval,
    ) -> Step {
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') => Step::Commit(Intent::ApproveHooks(pending)),
            KeyCode::Char('n') | KeyCode::Esc => Step::Commit(Intent::DeclineHooks(pending)),
            _ => Step::Stay(Mode::ApproveHooks(pending)),
        }
    }

    fn handle_key_split(
        &self,
        key: crossterm::event::KeyEvent,
        mut picker: RevisionPicker,
    ) -> Step {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => picker.up(),
            KeyCode::Down | KeyCode::Char('j') => picker.down(),
            KeyCode::Enter => return Step::Commit(Intent::Split(picker)),
            KeyCode::Esc => return Step::Cancel,
            _ => {}
        }
        Step::Stay(Mode::Split(picker))
    }

    fn handle_key_stale_alert(&mut self, key: crossterm::event::KeyEvent) -> Step {
        match key.code {
            // Defer the update and the lookup of jj's preserved working copy
            // to the same working screen.
            KeyCode::Char('r') => return Step::Commit(Intent::ResolveStale),
            KeyCode::Char('q') | KeyCode::Esc => {
                self.action = Some(Action::Quit);
            }
            _ => {}
        }
        Step::Stay(Mode::StaleAlert)
    }

    fn handle_key_update_stale_dialog(
        &self,
        key: crossterm::event::KeyEvent,
        mut update: UpdateStale,
    ) -> Step {
        match key.code {
            KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k') => {
                if let Some(dlg) = &mut update.diff {
                    dlg.handle_key(key.code);
                }
            }
            KeyCode::Char('d') if update.diff.is_none() && update.progress.is_none() => {
                return Step::Commit(Intent::StartDiff(update));
            }
            KeyCode::Enter => return Step::Commit(Intent::SaveDiff(update)),
            KeyCode::Char('a') => return Step::Commit(Intent::SaveAllDiffs(update)),
            KeyCode::Char('y') => return Step::Commit(Intent::UpdateStale(update)),
            KeyCode::Esc => return Step::Cancel,
            _ => {}
        }
        Step::Stay(Mode::UpdateStale(update))
    }

    fn handle_key_config_warning(
        &self,
        key: crossterm::event::KeyEvent,
        resume: CreateForm,
    ) -> Step {
        match key.code {
            KeyCode::Enter => {
                let has_blocking = self
                    .config
                    .warnings
                    .iter()
                    .any(|w| w.kind == hooks::WarningKind::MissingBookmark);
                if !has_blocking {
                    return Step::Commit(Intent::AcceptConfigWarnings { resume });
                }
                // The footer shows Enter dimmed; pressing it says why.
                return Step::StayWith(
                    Mode::ConfigWarning { resume },
                    Notice::new(
                        "fix the blocking configuration warning before creating a workspace"
                            .to_string(),
                        StatusLevel::Warning,
                    ),
                );
            }
            KeyCode::Esc => return Step::Cancel,
            _ => {}
        }
        Step::Stay(Mode::ConfigWarning { resume })
    }

    fn handle_key_op_restore(key: crossterm::event::KeyEvent, op: SelectedOperation) -> Step {
        match key.code {
            KeyCode::Enter => Step::Commit(Intent::OpRestore(op)),
            KeyCode::Esc => Step::Cancel,
            _ => Step::Stay(Mode::OpRestore(op)),
        }
    }

    fn handle_key_undo_redo_confirm(&self, key: crossterm::event::KeyEvent, is_redo: bool) -> Step {
        match key.code {
            KeyCode::Enter => Step::Commit(Intent::UndoRedoConfirm { is_redo }),
            KeyCode::Esc => Step::Cancel,
            _ => Step::Stay(Mode::UndoRedoConfirm { is_redo }),
        }
    }

    fn draw(&mut self, frame: &mut Frame, mode: &Mode) {
        self.terminal_area = frame.area();
        let content_area = if self.status.is_empty() {
            frame.area()
        } else {
            let n = self.status.len() as u16;
            let outer =
                Layout::vertical([Constraint::Min(1), Constraint::Length(n)]).split(frame.area());
            frame.render_widget(Paragraph::new(self.status.lines(outer[1].width)), outer[1]);
            outer[0]
        };
        self.content_area = content_area;
        let main_chunks =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(content_area);

        // Left panel: workspace list or op log
        match self.left_panel {
            LeftPanel::Workspaces => {
                let selected_stale = self
                    .workspace_list
                    .selected_workspace()
                    .is_some_and(|ws| self.workspace_list.is_stale(&ws.name));
                let status_level = self.status.marker_level();
                let (desc_override_text, diff_summary);
                let desc_override = if self.show_files {
                    let change_id = self.focused_change_id();
                    diff_summary = change_id.as_ref().and_then(|id| self.cached_files.get(id));
                    None
                } else {
                    diff_summary = None;
                    desc_override_text = self.revision_cursor.and_then(|i| {
                        self.workspace_list
                            .selected_workspace()
                            .and_then(|ws| ws.revisions.get(i))
                            .map(|rev| rev.description.clone())
                    });
                    desc_override_text.as_deref()
                };
                self.workspace_list.draw(
                    frame,
                    main_chunks[0],
                    self.focus == Focus::Workspaces,
                    selected_stale,
                    status_level,
                    desc_override,
                    diff_summary,
                    self.show_files,
                    self.action_history.can_undo(),
                );
            }
            LeftPanel::OpLog => {
                if let Some(pane) = &mut self.op_log_pane {
                    pane.draw(
                        frame,
                        main_chunks[0],
                        self.focus == Focus::Workspaces,
                        self.action_history.can_undo(),
                        self.action_history.can_redo(),
                    );
                }
            }
        }

        // Right panel: graph or help
        if self.show_help {
            self.draw_help_pane(frame, main_chunks[1]);
        } else {
            self.graph_pane
                .draw(frame, main_chunks[1], self.focus == Focus::Graph);
        }

        // Cache areas for scroll calculations and mouse hit-testing
        self.workspace_area = main_chunks[0];
        self.graph_area = main_chunks[1];
        self.graph_visible_height = main_chunks[1].height.saturating_sub(2); // minus borders

        // Dialogs overlay the full area
        self.draw_mode(frame, mode);
    }

    /// Draw `mode`'s dialog over the panes.
    fn draw_mode(&mut self, frame: &mut Frame, mode: &Mode) {
        match mode {
            Mode::ApproveHooks(pending) => self.draw_approve_hooks(pending, frame, frame.area()),
            Mode::Copy(dialog) => dialog.draw(frame, self.workspace_area),
            Mode::Bookmarks(dialog) => dialog.draw(frame, self.workspace_area),
            Mode::Sync(dialog) => dialog.draw(frame, self.workspace_area),
            // Above the status lines, which can hold the reason a creation
            // was refused and the form handed back.
            Mode::Create(form) => form.dialog.draw(frame, self.content_area),
            Mode::Close(dialog) => dialog.draw(frame, self.workspace_area),
            Mode::ConfirmRemoveFiles(prompt) => {
                Self::draw_remove_files_dialog(prompt, frame, frame.area());
            }
            Mode::ConfirmForget(pending) => {
                Self::draw_forget_dialog(pending, frame, frame.area());
            }
            Mode::Split(picker) => picker.draw(frame, frame.area()),
            Mode::StaleAlert => {
                self.draw_stale_alert(frame, frame.area());
            }
            Mode::UpdateStale(update) => match &update.diff {
                Some(dlg) => dlg.draw(frame, frame.area()),
                None => Self::draw_update_stale_dialog(update, frame, frame.area()),
            },
            Mode::Working { label, under } => {
                self.draw_mode(frame, under);
                Self::draw_working_overlay(frame, frame.area(), label);
            }
            Mode::ConfigWarning { .. } => {
                self.draw_config_warning(frame, frame.area());
            }
            Mode::OpRestore(op) => {
                Self::draw_op_restore_dialog(op, frame, frame.area());
            }
            Mode::UndoRedoConfirm { is_redo } => {
                self.draw_undo_redo_confirm(frame, frame.area(), *is_redo);
            }
            Mode::List => {}
        }
    }

    fn draw_working_overlay(frame: &mut Frame, area: Rect, label: &str) {
        let width = 48.min(area.width.saturating_sub(4));
        let height = 5.min(area.height.saturating_sub(2));
        if width == 0 || height == 0 {
            return;
        }
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);
        let block = Block::bordered()
            .title(" Working ")
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        frame.render_widget(
            Paragraph::new(Span::styled(label, Style::default().fg(Color::Cyan).bold()))
                .alignment(Alignment::Center),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );

        if inner.height >= 3 {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "Input resumes when done.",
                    Style::default().dim(),
                ))
                .alignment(Alignment::Center),
                Rect::new(inner.x + 1, inner.y + 2, inner.width.saturating_sub(2), 1),
            );
        }
    }

    fn draw_stale_alert(&self, frame: &mut Frame, area: Rect) {
        let has_error = self.stale_error.is_some();
        let height = if has_error { 9 } else { 6 };
        let width = 56.min(area.width.saturating_sub(4));
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);
        let block = Block::bordered()
            .title(" Working Copy Stale ")
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let mut y_off = 0u16;
        let text_width = inner.width.saturating_sub(2);

        let msg = "Another tool modified the repo. Mutating";
        frame.render_widget(
            Paragraph::new(Span::raw(msg)),
            Rect::new(inner.x + 1, inner.y + y_off, text_width, 1),
        );
        y_off += 1;
        frame.render_widget(
            Paragraph::new(Span::raw("commands will fail until resolved.")),
            Rect::new(inner.x + 1, inner.y + y_off, text_width, 1),
        );
        y_off += 2;

        if let Some(err) = &self.stale_error {
            let err_line = err.lines().next().unwrap_or("");
            frame.render_widget(
                Paragraph::new(Span::styled(err_line, Style::default().fg(Color::Red))),
                Rect::new(inner.x + 1, inner.y + y_off, text_width, 1),
            );
            y_off += 2;
        }

        let help = stale_alert_footer().line();
        frame.render_widget(
            Paragraph::new(help),
            Rect::new(inner.x, inner.y + y_off, inner.width, 1),
        );
    }

    fn draw_update_stale_dialog(update: &UpdateStale, frame: &mut Frame, area: Rect) {
        let name = update.target.name();
        let computing = update.progress.is_some();
        let title = format!(" Update stale: {name} ");
        let height = 6u16;
        // Wide enough for the footer's dimmed save keys.
        let width = 72u16.min(area.width.saturating_sub(4));
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);
        let block = Block::bordered()
            .title(title)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let msg = if let Some((checked, total)) = update.progress {
            if total > 0 {
                format!("Computing diff... {checked}/{total} files")
            } else {
                "Computing diff...".to_string()
            }
        } else {
            "The working copy is out of date.".to_string()
        };
        frame.render_widget(
            Paragraph::new(Span::raw(&msg)),
            Rect::new(inner.x + 1, inner.y, inner.width.saturating_sub(2), 1),
        );

        let state = if computing {
            update_stale_dialog::UpdateStaleFooter::Computing
        } else {
            update_stale_dialog::UpdateStaleFooter::Idle
        };
        frame.render_widget(
            Paragraph::new(update_stale_dialog::footer(state).line()),
            Rect::new(inner.x, inner.y + 2, inner.width, 1),
        );
    }

    fn draw_help_pane(&self, frame: &mut Frame, area: Rect) {
        let block = Block::bordered()
            .title(" Help ")
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let key_style = Style::default().fg(Color::Cyan).bold();
        let desc_style = Style::default().dim();
        let header_style = Style::default().fg(Color::Green).bold();

        let lines = vec![
            Line::from(Span::styled(" Navigation", header_style)),
            Line::from(vec![
                Span::styled("  ↑/k", key_style),
                Span::styled("  up            ", desc_style),
                Span::styled("↓/j", key_style),
                Span::styled("  down", desc_style),
            ]),
            Line::from(vec![
                Span::styled("  →", key_style),
                Span::styled("  next rev      ", desc_style),
                Span::styled("←", key_style),
                Span::styled("  prev rev", desc_style),
            ]),
            Line::from(vec![
                Span::styled("  Enter", key_style),
                Span::styled("  switch        ", desc_style),
                Span::styled("Tab", key_style),
                Span::styled("  focus graph", desc_style),
            ]),
            Line::from(vec![
                Span::styled("  Esc", key_style),
                Span::styled("  focus list", desc_style),
            ]),
            Line::from(""),
            Line::from(Span::styled(" Workspaces", header_style)),
            Line::from(vec![
                Span::styled("  n", key_style),
                Span::styled("  new             ", desc_style),
                Span::styled("x", key_style),
                Span::styled("  close workspace", desc_style),
            ]),
            Line::from(vec![
                Span::styled("  s", key_style),
                Span::styled("  sync            ", desc_style),
                Span::styled("t", key_style),
                Span::styled("  transfer", desc_style),
            ]),
            Line::from(vec![
                Span::styled("  v", key_style),
                Span::styled("  split           ", desc_style),
                Span::styled("b", key_style),
                Span::styled("  bookmarks", desc_style),
            ]),
            Line::from(vec![
                Span::styled("  c", key_style),
                Span::styled("  copy info     ", desc_style),
                Span::styled("i", key_style),
                Span::styled("  show files", desc_style),
            ]),
            Line::from(vec![
                Span::styled("  r", key_style),
                Span::styled("  sort          ", desc_style),
                Span::styled("u", key_style),
                Span::styled("  update stale", desc_style),
            ]),
            Line::from(vec![
                Span::styled("  o", key_style),
                Span::styled("  op log        ", desc_style),
                Span::styled("Z", key_style),
                Span::styled("  undo", desc_style),
            ]),
            Line::from(vec![
                Span::styled("  Y", key_style),
                Span::styled("  redo", desc_style),
            ]),
            Line::from(""),
            Line::from(Span::styled(" Status", header_style)),
            Line::from(vec![
                Span::styled("  p", key_style),
                Span::styled("  copy status   ", desc_style),
                Span::styled("P", key_style),
                Span::styled("  clear status", desc_style),
            ]),
            Line::from(""),
            Line::from(Span::styled(" Graph", header_style)),
            Line::from(vec![
                Span::styled("  k/↑", key_style),
                Span::styled("  scroll up     ", desc_style),
                Span::styled("j/↓", key_style),
                Span::styled("  scroll down", desc_style),
            ]),
            Line::from(vec![
                Span::styled("  u", key_style),
                Span::styled("  half page up  ", desc_style),
                Span::styled("d", key_style),
                Span::styled("  half page down", desc_style),
            ]),
            Line::from(""),
            Line::from(Span::styled(" General", header_style)),
            Line::from(vec![
                Span::styled("  ?", key_style),
                Span::styled("  toggle help   ", desc_style),
                Span::styled("q", key_style),
                Span::styled("  quit", desc_style),
            ]),
        ];

        let text = Text::from(lines);
        let paragraph = Paragraph::new(text);
        frame.render_widget(paragraph, inner);
    }

    // ----- Op log helpers -----

    fn enter_op_log(&mut self) {
        match jujutsu::op_log(&self.ctx, 200) {
            Ok(ops) => {
                self.op_log_pane = Some(op_log_pane::OpLogPane::new(
                    ops,
                    self.action_history.applied_records(),
                ));
                self.left_panel = LeftPanel::OpLog;
                self.focus = Focus::Workspaces;
                self.op_graph_current_id = None;
                self.op_graph_debounce = std::time::Instant::now();
            }
            Err(e) => {
                // The pane is torn down rather than left standing. This runs
                // with a pane already open (the drain re-enters it after every
                // op restore, including a refused one), so leaving the previous
                // list up would show operations read before the failure, still
                // selectable, alongside a message saying the log could not be
                // read. The drain's op-head guard would not catch that: it
                // checks that the *repository* has not moved since
                // confirmation, not that the list the user picked from is
                // current.
                self.leave_op_log_panes();
                self.set_status(format!("op log failed: {e}"), StatusLevel::Error);
            }
        }
    }

    fn leave_op_log(&mut self) {
        self.leave_op_log_panes();
        self.refresh();
    }

    /// Put the left panel back on the workspace list and drop the operation
    /// list and the graph-freshness key.
    ///
    /// It does not reset `graph_pane`. On every ordinary path a successful
    /// `refresh` replaces it, title and all; the one path where it survives is a
    /// failure so complete that the refresh could not run either, and there the
    /// last-fetched graph stays on screen still *labeled* with the operation it
    /// was fetched at, so it does not mislead. Blanking it would
    /// take the right-hand pane away from a user who is reading it because
    /// the repository has gone wrong.
    ///
    /// Separate from [`Self::leave_op_log`] so the failure path can reuse it: a
    /// failed read must not `refresh()` (its caller is often the drain, which
    /// refreshes on its own).
    fn leave_op_log_panes(&mut self) {
        self.left_panel = LeftPanel::Workspaces;
        self.op_log_pane = None;
        self.op_graph_current_id = None;
    }

    /// Fetch and display the graph at the selected operation, with debounce.
    fn maybe_fetch_op_graph(&mut self) {
        if self.left_panel != LeftPanel::OpLog {
            return;
        }
        if self.op_graph_debounce.elapsed() < std::time::Duration::from_millis(300) {
            return;
        }
        let Some(pane) = &self.op_log_pane else {
            return;
        };
        let Some(op) = pane.selected_operation() else {
            return;
        };
        let op_id = op.id.clone();
        if self.op_graph_current_id.as_ref() == Some(&op_id) {
            // Already showing this op's graph; just fetch detail if needed
            self.maybe_fetch_op_detail();
            return;
        }
        if let Ok((graph, heads)) =
            jujutsu::log_graph_at_operation(&self.ctx, &op_id, self.config.log_template.as_deref())
        {
            self.graph_pane = GraphPane::new(&graph, heads);
            self.graph_pane.set_title(Some(format!(" Log @ {op_id} ")));
            self.op_graph_current_id = Some(op_id);
        }
        self.maybe_fetch_op_detail();
    }

    fn maybe_fetch_op_detail(&mut self) {
        let Some(pane) = &mut self.op_log_pane else {
            return;
        };
        if let Some(op_id) = pane.needs_detail_fetch() {
            let op_id = op_id.clone();
            if let Ok(text) = jujutsu::op_show(&self.ctx, &op_id) {
                pane.set_detail(&op_id, text);
            }
        }
    }

    fn draw_op_restore_dialog(op: &SelectedOperation, frame: &mut Frame, area: Rect) {
        let (id, desc) = (op.id.as_str(), op.description.as_str());

        let height = 7u16;
        let width = 52.min(area.width.saturating_sub(4));
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);
        let block = Block::bordered()
            .title(" Restore Operation? ")
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let desc_trunc =
            crate::text_utils::truncate_end(desc, inner.width.saturating_sub(2) as usize);

        let lines = vec![
            Line::from(vec![
                Span::styled("Restore to: ", Style::default()),
                Span::styled(id, Style::default().fg(Color::Yellow)),
            ]),
            Line::from(Span::styled(desc_trunc, Style::default().dim())),
            Line::from(""),
            restore_footer().line(),
        ];
        let text = Paragraph::new(lines);
        frame.render_widget(
            text,
            Rect::new(
                inner.x + 1,
                inner.y,
                inner.width.saturating_sub(2),
                inner.height,
            ),
        );
    }

    /// The hook-approval modal: the exact templates, and nothing else.
    ///
    /// Templates come from a checked-in file, so they are rendered through
    /// `approvals::render_template`: control characters are escaped rather
    /// than handed to the terminal, and each line is truncated to the box.
    /// Hook names and the identity go through the same escaping: truncation
    /// bounds width, not content, so it is no defense on its own.
    fn draw_approve_hooks(&self, pending: &PendingApproval, frame: &mut Frame, area: Rect) {
        let identity = pending
            .params
            .gate
            .identity
            .as_deref()
            .unwrap_or_else(|| self.ctx.root().to_str().unwrap_or("this repository"));

        let width = 72.min(area.width.saturating_sub(4));
        let inner_width = width.saturating_sub(4) as usize;
        let truncate = |text: &str| crate::text_utils::truncate_end(text, inner_width);

        let count = pending.unapproved.len();
        let plural = if count == 1 { "" } else { "s" };
        let mut lines = vec![
            Line::from(Span::styled(
                truncate(&approvals::render_line(identity)),
                Style::default().fg(Color::Cyan),
            )),
            Line::from(Span::styled(
                format!("wants to run {count} unapproved hook command{plural}:"),
                Style::default(),
            )),
            Line::from(""),
        ];
        for command in &pending.unapproved {
            lines.push(Line::from(Span::styled(
                truncate(&command.label()),
                Style::default().fg(Color::Yellow).bold(),
            )));
            for rendered in approvals::render_template(&command.template) {
                lines.push(Line::from(Span::styled(
                    format!("  {}", truncate(&rendered)),
                    Style::default().dim(),
                )));
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Approving stores these exact commands for this repository.",
            Style::default().dim(),
        )));
        lines.push(approve_hooks_footer().line());

        let height = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);
        let block = Block::bordered()
            .title(" Approve hook commands? ")
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(
                inner.x + 1,
                inner.y,
                inner.width.saturating_sub(2),
                inner.height,
            ),
        );
    }

    fn draw_undo_redo_confirm(&self, frame: &mut Frame, area: Rect, is_redo: bool) {
        let verb = if is_redo { "Redo" } else { "Undo" };
        let title = format!(" {verb}? ");

        let height = 7u16;
        let width = 56.min(area.width.saturating_sub(4));
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);
        let block = Block::bordered()
            .title(title)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let lines = vec![
            Line::from(Span::styled(
                format!("{verb} may revert other changes,"),
                Style::default(),
            )),
            Line::from(Span::styled(
                "including saved file edits.",
                Style::default(),
            )),
            Line::from(""),
            restore_footer().line(),
        ];
        let text = Paragraph::new(lines);
        frame.render_widget(
            text,
            Rect::new(
                inner.x + 1,
                inner.y,
                inner.width.saturating_sub(2),
                inner.height,
            ),
        );
    }

    fn draw_config_warning(&self, frame: &mut Frame, area: Rect) {
        let warning_count = self.config.warnings.len();
        // warning lines + optional overflow line + 1 blank + 1 help line + 2 border
        let max_shown = 6.min(warning_count);
        let overflow_line = u16::from(warning_count > max_shown);
        let height = (4 + max_shown as u16 + overflow_line).min(area.height.saturating_sub(2));
        let width = 60.min(area.width.saturating_sub(4));
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);
        let block = Block::bordered()
            .title(" Config Warnings ")
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let text_width = inner.width.saturating_sub(2);
        let mut y_off = 0u16;

        for w in self.config.warnings.iter().take(max_shown) {
            let line = format!("{w}");
            frame.render_widget(
                Paragraph::new(Span::styled(line, Style::default().fg(Color::Yellow))),
                Rect::new(inner.x + 1, inner.y + y_off, text_width, 1),
            );
            y_off += 1;
        }
        if warning_count > max_shown {
            let more = format!("  ...and {} more", warning_count - max_shown);
            frame.render_widget(
                Paragraph::new(Span::styled(more, Style::default().dim())),
                Rect::new(inner.x + 1, inner.y + y_off, text_width, 1),
            );
            y_off += 1;
        }
        y_off += 1;

        let has_blocking = self
            .config
            .warnings
            .iter()
            .any(|w| w.kind == hooks::WarningKind::MissingBookmark);
        let help = config_warning_footer(has_blocking).line();
        frame.render_widget(
            Paragraph::new(help),
            Rect::new(inner.x, inner.y + y_off, inner.width, 1),
        );
    }

    fn draw_remove_files_dialog(prompt: &RemovePrompt, frame: &mut Frame, area: Rect) {
        let path = prompt.dir.operational_path();
        let width = 50.min(area.width.saturating_sub(4));
        let height = 6;
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);
        let block = Block::bordered()
            .title(" Remove files? ")
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let columns = inner.width.saturating_sub(2);
        let name = crate::text_utils::truncate_start(
            &approvals::render_line(&prompt.name),
            columns.into(),
        );
        let path = crate::text_utils::truncate_start(&approvals::render_path(path), columns.into());
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(name, Style::default().bold())),
                Line::from(Span::styled(path, Style::default().dim())),
            ]),
            Rect::new(inner.x + 1, inner.y, columns, 2),
        );

        let help = remove_files_footer().line();
        frame.render_widget(
            Paragraph::new(help),
            Rect::new(inner.x, inner.y + 3, inner.width, 1),
        );
    }

    /// Confirmation for dropping a broken workspace's registration.
    ///
    /// Names the workspace, its directory and the reason, and says plainly that
    /// the files are left alone: `jj workspace forget` documents that it never
    /// touches the workspace on disk, and for `DifferentRepoDir` those files may
    /// belong to another repository entirely.
    fn draw_forget_dialog(pending: &PendingForget, frame: &mut Frame, area: Rect) {
        let path = if pending.path.as_os_str().is_empty() {
            "(unavailable)".to_string()
        } else {
            approvals::render_path(&pending.path)
        };
        let body = Text::from(vec![
            Line::from(Span::styled(
                approvals::render_line(&pending.name),
                Style::default().fg(Color::Blue).bold(),
            )),
            Line::from(Span::styled(path, Style::default().dim())),
            Line::from(""),
            Line::from(Span::styled(
                pending.reason.clone(),
                Style::default().fg(Color::Yellow),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Files on disk are NOT touched; only this repository's registration is dropped.",
                Style::default().dim(),
            )),
        ]);

        let width = 66.min(area.width.saturating_sub(4));
        let block = Block::bordered()
            .title(" Forget workspace? ")
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow))
            .padding(ratatui::widgets::Padding::horizontal(1));
        // Height follows the wrapped body, so a long reason is never clipped.
        let inner_width = width.saturating_sub(4).max(1);
        let body_height: u16 = body
            .lines
            .iter()
            .map(|line| {
                let w = line.width() as u16;
                if w == 0 { 1 } else { w.div_ceil(inner_width) }
            })
            .sum();
        let height = (body_height + 4).min(area.height);
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        frame.render_widget(
            Paragraph::new(body).wrap(ratatui::widgets::Wrap { trim: true }),
            Rect::new(
                inner.x,
                inner.y,
                inner.width,
                inner.height.saturating_sub(1),
            ),
        );
        let help = forget_footer().line();
        frame.render_widget(
            Paragraph::new(help),
            Rect::new(
                inner.x,
                inner.y + inner.height.saturating_sub(1),
                inner.width,
                1,
            ),
        );
    }

    fn should_quit(&self) -> bool {
        self.action.is_some()
    }
}

// ===========================================================================
// Non-interactive CLI commands (exit after execution)
// ===========================================================================

/// Revalidate a `cd` destination and emit the directive, or refuse.
///
/// The single place any route turns a [`workspace_link::SwitchTarget`] into a
/// shell `cd`. Every route has the same interval to close (selection happens
/// before the directive is written, and on the TUI route the gap spans the whole
/// event loop), so they share one revalidation rather than each remembering to
/// do it.
fn apply_switch_target(
    ctx: &workspace_link::RepoContext,
    target: &workspace_link::SwitchTarget,
) -> Result<()> {
    match ctx.revalidate_switch_target(target)? {
        workspace_link::SwitchDisposition::Proceed => {}
        workspace_link::SwitchDisposition::ProceedWithWarning(warning) => {
            eprintln!("(ji)::warning: {warning}");
        }
        workspace_link::SwitchDisposition::Refuse(refusal) => anyhow::bail!("{refusal}"),
    }
    shell::apply_switch_cd(target.dir.operational_path())
}

/// Non-interactive workspace switch (used by `ji switch <target>`).
pub fn switch(target: &str) -> Result<()> {
    let ctx = commands::anchor()?;
    let selected = commands::switch::switch(&ctx, target)?;
    apply_switch_target(&ctx, &selected)
}

/// Non-interactive create-or-switch (used by `ji new <target> --create-if-necessary`).
pub fn create_or_switch(
    target: &str,
    revision: Option<&str>,
    path: Option<&str>,
    msg: Option<&str>,
) -> Result<()> {
    let ctx = commands::anchor()?;
    if let Some(ws) = existing_workspace(&ctx, target)? {
        return switch_existing(&ctx, &ws);
    }
    let destination = commands::create::Destination::from_override(path);
    create_with(&ctx, target, revision, destination, msg, true)
}

fn existing_workspace(
    ctx: &workspace_link::RepoContext,
    target: &str,
) -> Result<Option<jujutsu::Workspace>> {
    Ok(jujutsu::list_workspaces(ctx)?.into_iter().find(|ws| {
        ws.name == target
            || ws.bookmarks_at_head.iter().any(|(b, _)| b == target)
            || ws.bookmarks_behind.iter().any(|(b, _)| b == target)
    }))
}

// This route does not go through `commands::switch`, so it selects and
// revalidates the destination itself.
fn switch_existing(ctx: &workspace_link::RepoContext, ws: &jujutsu::Workspace) -> Result<()> {
    match ctx.select_switch_target(&ws.name, ws.root_state()?)? {
        Ok(selected) => apply_switch_target(ctx, &selected),
        Err(refusal) => anyhow::bail!("{refusal}"),
    }
}

/// Non-interactive workspace creation (used by `ji new`).
pub fn create(
    bookmark: &str,
    revision: Option<&str>,
    destination: commands::create::Destination<'_>,
    msg: Option<&str>,
) -> Result<()> {
    // Anchored once, here, and threaded through the whole command, including
    // the follow-up `cd`. Nothing below re-derives the repository root.
    let ctx = commands::anchor()?;
    create_with(&ctx, bookmark, revision, destination, msg, false)
}

/// [`create`] against an already-anchored context.
///
/// One operation takes one anchor. `create_or_switch` holds a context, decides
/// from a workspace list built with it, and then creates; routing that through
/// `create` would anchor again, and a repoint between the two would split one
/// operation across two repositories. Any function that already holds a context
/// takes it as a parameter rather than calling a sibling that anchors.
fn create_with(
    ctx: &workspace_link::RepoContext,
    bookmark: &str,
    revision: Option<&str>,
    destination: commands::create::Destination<'_>,
    msg: Option<&str>,
    switch_if_present: bool,
) -> Result<()> {
    use commands::create::Destination;

    let repo_root = ctx.root().to_path_buf();
    let config = config::load_config(ctx)?;
    let repo_name = config::resolve_repo_name(&config, &repo_root);

    // Print any template warnings to stderr (CLI mode: warn and proceed).
    for w in &config.warnings {
        eprintln!("(ji)::config {w}");
        if matches!(w.kind, hooks::WarningKind::UnknownVariable) {
            let known = if w.context == "workspace-path" {
                hooks::known_vars_hint(hooks::PATH_VARS)
            } else {
                hooks::known_vars_hint(hooks::HOOK_VARS)
            };
            eprintln!("    known variables: {known}");
        }
    }

    // Ask before the entry snapshot or any creation step. The diagnostic
    // log may already be open, but a decline leaves nothing to unwind.
    let gate = approvals::gate_interactive(&config, ctx, approvals::can_prompt())?;
    if let Some(warning) = &gate.warning {
        eprintln!("(ji)::warning: {warning}");
    }

    // Another creator can finish during the prompt or the wait. Check for
    // its workspace before even checking whether the path is occupied.
    let lock = commands::repo_lock::RepoLock::acquire(ctx, false)?;
    if switch_if_present && let Some(ws) = existing_workspace(ctx, bookmark)? {
        drop(lock);
        return switch_existing(ctx, &ws);
    }

    let rev = revision.unwrap_or("@");
    // The CLI's source is the workspace *containing* the invocation directory,
    // normalized to that workspace's root, because the invocation directory can
    // be a subdirectory of it and the Finder-metadata capture joins
    // root-relative paths onto whatever it is given.
    let invocation_dir =
        std::env::current_dir().context("failed to get current directory for source workspace")?;
    let resolved = commands::create::resolve_workspace_root(ctx, &invocation_dir)?;
    // Set for `--nested`: the workspace the new one has to stay inside.
    let mut contained_in = None;
    let outcome = (|| {
        let resolve = |path: Option<&str>| {
            commands::create::resolve_workspace_path(ctx, &config, &repo_name, bookmark, path)
        };
        let ws_path_abs = match destination {
            Destination::Template => resolve(None)?,
            Destination::Path(path) => resolve(Some(path))?,
            Destination::Nested => {
                let root = &resolved.root;
                let workspace = ctx
                    .assess_workspace("current", jujutsu::WorkspaceRoot::Resolved(root))?
                    .map_err(|issue| {
                        anyhow::anyhow!(
                            "cannot create a workspace inside {}: {issue}",
                            approvals::render_path(root)
                        )
                    })?;
                let path = commands::create::resolve_nested_path(
                    ctx, &config, &repo_name, bookmark, &workspace,
                )?;
                contained_in = Some(workspace);
                path
            }
        };
        // Approvals may have been withdrawn while discovery was running.
        gate.revalidate()?;
        commands::create::create_locked(
            &commands::create::CreateParams {
                ctx,
                config: &config,
                repo_name: &repo_name,
                bookmark,
                revision: rev,
                entry_ws_root: &resolved.root,
                source_ws_root: &resolved.root,
                ws_path: &ws_path_abs,
                msg: msg.unwrap_or(""),
                hooks: &gate.plan,
                quiet: false,
                // The CLI's source is the directory it was invoked in, resolved
                // just now; there is no earlier choice to hold it to.
                source_expect: None,
                contained_in: contained_in.as_ref(),
            },
            lock,
        )
    })();
    let result = commands::attach_advisories(outcome, resolved.advisories)?;

    if !result.warnings.is_empty() {
        eprintln!("{}", commands::types::format_warnings(&result.warnings));
    }
    // The workspace exists even when a post-creation step fails. Report the
    // errors, write the `cd` directive or print the nested path, then exit non-zero.
    let had_errors = !result.errors.is_empty();
    for e in &result.errors {
        eprintln!("{}", e.display_block());
    }

    // The destination is attached by construction here, so the right handle is
    // the `AssessedWorkspace` creation retained. A fresh assessment would
    // accept a different workspace of this repository swapped in at the same
    // pathname between the add and this directive.
    ctx.ensure_workspace(&result.destination)?;
    let root = result.destination.root();
    match destination {
        Destination::Nested => {
            // A hook, or anyone else, may have moved a directory on the way there.
            if let Some(workspace) = &contained_in {
                commands::create::ensure_contained(workspace, root).with_context(|| {
                    format!(
                        "created workspace {}, but its directory was moved",
                        approvals::render_line(&result.workspace_name)
                    )
                })?;
            }
            print_path(root).with_context(|| {
                format!(
                    "created the workspace at {}, but could not print its path",
                    approvals::render_path(root)
                )
            })?;
        }
        Destination::Template | Destination::Path(_) => shell::apply_followup_cd(root)?,
    }
    if had_errors {
        std::process::exit(1);
    }
    Ok(())
}

/// Write `path` to stdout as its raw bytes and a newline, for a script to read.
fn print_path(path: &Path) -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::ffi::OsStrExt as _;

    let mut stdout = io::stdout().lock();
    stdout.write_all(path.as_os_str().as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

// ===========================================================================
// TUI entry point
// ===========================================================================

/// Restores terminal state on drop, so raw mode, alternate screen, and
/// mouse capture are always cleaned up, even on `?` or panic.
///
/// The flag is shared with the panic hook, so whichever runs first restores
/// and the other does nothing.
struct TerminalGuard {
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl TerminalGuard {
    fn new() -> Self {
        Self {
            active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    /// A restore step for the panic hook, sharing this guard's flag.
    fn restorer(&self) -> impl Fn() + Send + Sync + 'static {
        let active = self.active.clone();
        move || restore_terminal(&active)
    }

    fn restore(&self) {
        restore_terminal(&self.active);
    }
}

fn restore_terminal(active: &std::sync::atomic::AtomicBool) {
    if !active.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let _ = terminal::disable_raw_mode();
    let _ = crossterm::execute!(
        io::stdout(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableFocusChange
    );
}

/// An error `run()` has already reported on stderr, after restoring the
/// terminal. `main` exits non-zero without printing it again.
#[derive(Debug)]
struct AlreadyReported;

impl std::fmt::Display for AlreadyReported {
    fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

impl std::error::Error for AlreadyReported {}

/// Whether `e` was already reported by the TUI.
pub fn is_already_reported(e: &anyhow::Error) -> bool {
    e.downcast_ref::<AlreadyReported>().is_some()
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Reorder each workspace's `revisions` to match the visual order in the graph.
/// The graph's `line_heads` provides the display order; revisions not found in
/// the graph are appended at the end.
fn sort_revisions_by_graph(line_heads: &[Option<String>], workspaces: &mut [jujutsu::Workspace]) {
    use std::collections::HashMap;

    // Build change_id → first-occurrence position in the graph.
    let mut position: HashMap<&str, usize> = HashMap::new();
    for (i, head) in line_heads.iter().enumerate() {
        if let Some(id) = head {
            position.entry(id.as_str()).or_insert(i);
        }
    }

    for ws in workspaces.iter_mut() {
        let fallback = line_heads.len();
        ws.revisions
            .sort_by_key(|r| *position.get(r.change_id.as_str()).unwrap_or(&fallback));
    }
}

/// Exit raw mode + alternate screen + mouse + focus capture. Mirror of the
/// crossterm setup sequence at the top of `run()`. Used by the Split handoff
/// to surrender the terminal to a subprocess.
fn exit_raw_mode(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> io::Result<()> {
    terminal::disable_raw_mode()?;
    crossterm::execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableFocusChange
    )?;
    Ok(())
}

/// Re-enter raw mode + alternate screen + mouse + focus capture, then
/// repaint. Counterpart to `exit_raw_mode`.
fn re_enter_raw_mode(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> io::Result<()> {
    crossterm::execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableFocusChange
    )?;
    terminal::enable_raw_mode()?;
    terminal.repaint()
}

/// Surrendering the terminal to a subprocess, taking it back, and repainting
/// it from scratch, named as a trait so the owner's handoff and the panic
/// recovery can be generic over the backend.
///
/// `terminal::disable_raw_mode` and the `execute!` sequence act on the real
/// terminal, and neither has a meaning for an off-screen buffer; a concrete
/// `Terminal<CrosstermBackend<Stdout>>` cannot be constructed under
/// `cargo test` (its `size()` probe needs a tty). Everything else the
/// handoff does is backend-agnostic, so only these calls are stubbed.
///
/// Each implementation converts its own backend error: crossterm's is
/// `io::Error` and `TestBackend`'s is `Infallible`, and laundering both
/// through `io::Error::other` would re-wrap every real `io::Error`.
trait HandoffTerminal {
    /// Leave raw mode + alternate screen, for an interactive handoff.
    fn leave_for_subprocess(&mut self) -> io::Result<()>;
    /// Take the terminal back afterwards.
    fn resume_after_subprocess(&mut self) -> io::Result<()>;
    /// Discard what ratatui believes is on screen, so the next draw paints
    /// every cell. A resize to the current size, which clears and resets the
    /// buffers without the cursor query `Terminal::clear` makes.
    fn repaint(&mut self) -> io::Result<()>;
    /// Draw the installed mode.
    fn draw_tui(&mut self, tui: &mut Tui) -> io::Result<()>;
}

impl HandoffTerminal for Terminal<CrosstermBackend<io::Stdout>> {
    fn leave_for_subprocess(&mut self) -> io::Result<()> {
        exit_raw_mode(self)
    }

    fn resume_after_subprocess(&mut self) -> io::Result<()> {
        re_enter_raw_mode(self)
    }

    fn repaint(&mut self) -> io::Result<()> {
        let size = self.size()?;
        self.resize(Rect::new(0, 0, size.width, size.height))
    }

    fn draw_tui(&mut self, tui: &mut Tui) -> io::Result<()> {
        self.draw(|frame| tui.render(frame)).map(|_| ())
    }
}

/// The mode transitions are no-ops: a `TestBackend` has none to change. The
/// resume half still repaints, because that is what `re_enter_raw_mode` ends
/// with and the buffer a test inspects afterwards should show what the real
/// one would.
#[cfg(test)]
impl HandoffTerminal for Terminal<ratatui::backend::TestBackend> {
    fn leave_for_subprocess(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn resume_after_subprocess(&mut self) -> io::Result<()> {
        self.repaint()
    }

    fn repaint(&mut self) -> io::Result<()> {
        let size = self.size().map_err(io::Error::other)?;
        self.resize(Rect::new(0, 0, size.width, size.height))
            .map_err(io::Error::other)
    }

    fn draw_tui(&mut self, tui: &mut Tui) -> io::Result<()> {
        self.draw(|frame| tui.render(frame))
            .map(|_| ())
            .map_err(io::Error::other)
    }
}

/// The whole chain: a refusal at create's pre-snapshot gate arrives bare, and
/// `CreateFailureReport` renders its trigger's chain itself, so `{:#}` prints
/// each cause once either way.
fn create_failure_status(error: &anyhow::Error, persist_warning: Option<&str>) -> String {
    match persist_warning {
        Some(w) => format!("create workspace: {error:#}; {w}"),
        None => format!("create workspace: {error:#}"),
    }
}

/// A reporting failure cannot turn a completed update into an update error.
fn stale_update_status(
    name: &str,
    update_err: Option<&str>,
    preserved: &jujutsu::StalePreservation,
) -> (String, StatusLevel) {
    // The status is one unwrapped row. Reserve room for the recovery command
    // even when a workspace name is long or contains wide/control characters.
    let name = crate::text_utils::truncate_end(&approvals::render_line(name), 16);
    if let Some(e) = update_err {
        let text = format!("{name}: update failed: {}", approvals::render_line(e));
        return (
            crate::text_utils::truncate_end(&text, 80),
            StatusLevel::Error,
        );
    }
    match preserved {
        jujutsu::StalePreservation::Preserved(commit) => {
            let short = &commit[..12];
            (
                format!("{name}: updated; jj kept old working copy (jj show {short})"),
                StatusLevel::Success,
            )
        }
        jujutsu::StalePreservation::Nothing => (
            format!("{name}: updated successfully - no longer stale"),
            StatusLevel::Success,
        ),
        jujutsu::StalePreservation::Unknown => (
            format!("{name}: updated; jj snapshots old working copy first; see jj op log"),
            StatusLevel::Warning,
        ),
    }
}

/// The repository-wide stale alert always updates the default workspace.
fn stale_sequence_status(
    update_err: Option<&str>,
    preserved: &jujutsu::StalePreservation,
) -> (String, StatusLevel) {
    stale_update_status(jujutsu::ANCHOR_WORKSPACE, update_err, preserved)
}

/// Whether the periodic poll should run a full refresh.
///
/// Separate from the ticker ([`machine::Cadence`]) so its three inputs can be
/// tested directly.
///
/// Movement is the ordinary trigger. The second clause covers recovery:
/// readability usually returns with the head unchanged, so a poll gated on
/// movement alone would leave `OpHeadUnavailable` latched and mutating dialogs
/// shut until some unrelated operation moved the head. Recovery is a full
/// `refresh` rather than just dropping the block, because a blocked refresh
/// returned before rebuilding: the list is stale too, and clearing the block
/// alone would let a dialog open against it.
fn poll_wants_refresh(block: Option<DialogBlock>, now: &OpHeads, last: Option<&OpHeads>) -> bool {
    block == Some(DialogBlock::OpHeadUnavailable) || Some(now) != last
}

/// Whether an op-log restore confirmed at `authorized_at` may still run, given
/// what the head reads as *now*.
///
/// A function so all three inputs can be asserted. All three are reachable
/// through the drain (a read failure here means the store broke between the
/// drain's own pre-gate read and this one), but only two are distinguishable by
/// their effect: with the store broken, `jj op restore` fails too, so the
/// working copy is unchanged whichever way this decides, and a drain-level test
/// passes against a build that treats `Err` as authorized. Telling the two
/// apart at the drain would need to observe whether the subprocess was
/// dispatched at all, which nothing here can do.
///
/// Exact equality, not the action-history route's Git export exception:
/// an operation picked out of a rendered log is a selection about a state the
/// user was shown. `Err` refuses on the same reasoning: the check could not be
/// performed, so the authorization does not hold.
fn op_log_restore_still_authorized(
    read: anyhow::Result<jujutsu::OpHeadId>,
    authorized_at: &jujutsu::OpHeadId,
) -> bool {
    matches!(read, Ok(now) if now == *authorized_at)
}

/// Why a confirmed forget was refused, and whether the refusal means some
/// workspace's attachment could not be determined (which blocks dialogs).
struct ForgetRefusal {
    text: String,
    undetermined: bool,
}

impl ForgetRefusal {
    fn undetermined(text: String) -> Self {
        Self {
            text,
            undetermined: true,
        }
    }
}

impl From<String> for ForgetRefusal {
    fn from(text: String) -> Self {
        Self {
            text,
            undetermined: false,
        }
    }
}

/// Revalidate a confirmed forget against a fresh registry read: the
/// repository is still the one anchored, the name is still registered at the
/// confirmed path, and it is still broken. Runs in the forget's job.
fn revalidate_forget(
    ctx: &workspace_link::RepoContext,
    pending: &PendingForget,
) -> Result<(), ForgetRefusal> {
    let name = approvals::render_line(&pending.name);
    let refuse = |reason: &str| format!("refused to forget {name}: {reason}");

    if let Err(e) = ctx.ensure_current() {
        return Err(ForgetRefusal::undetermined(refuse(&format!("{e:#}"))));
    }
    let entries = match jujutsu::list_workspace_entries(ctx) {
        Ok(entries) => entries,
        Err(e) => {
            return Err(refuse(&format!("could not re-read the workspace list: {e:#}")).into());
        }
    };
    let Some(entry) = entries.into_iter().find(|e| e.name == pending.name) else {
        return Err(format!("{name} is no longer registered — nothing to forget").into());
    };
    if entry.path != pending.path {
        return Err(refuse(
            "it was re-registered at a different path since the prompt opened; \
             select it again",
        )
        .into());
    }
    let root = match entry.root_state() {
        Ok(root) => root,
        Err(e) => return Err(refuse(&format!("{e:#}")).into()),
    };
    match ctx.assess(root) {
        Ok(workspace_link::WorkspaceAssessment::Issue(_)) => {
            let root = entry
                .forget_root_state()
                .map_err(|e| format!("{:#}", workspace_link::forget_refusal(&pending.name, e)))?;
            workspace_link::ensure_forget_safe(ctx, &pending.name, root)
                .map_err(|e| format!("{e:#}").into())
        }
        Ok(workspace_link::WorkspaceAssessment::Attached(_)) => {
            Err(format!("workspace {name} is no longer broken — not forgotten").into())
        }
        Err(e) => Err(ForgetRefusal::undetermined(refuse(&format!("{e:#}")))),
    }
}

/// The session settings a sync or close/transfer runs with, captured at the
/// confirmation so its job needs no `App`.
struct RunSettings {
    workspace_path: String,
    repo_name: String,
    author: Option<String>,
    preserve_finder_xattrs: bool,
}

/// What an execute-time freshness gate decided.
enum Gate {
    /// The plan still describes reality.
    Proceed,
    /// The repository moved: the dialog must be refreshed in place and
    /// confirmed again.
    Refresh,
    /// Refused; the reason is in the dialog's notice. `stale_default`: the
    /// refusal was the typed one for a stale `default`, an observation.
    Refuse { stale_default: bool },
}

/// Whether `e` is the typed refusal for a stale `default` workspace.
fn refuses_stale_default(e: &anyhow::Error) -> bool {
    e.downcast_ref::<commands::StaleInvolvedWorkspace>()
        .is_some_and(commands::StaleInvolvedWorkspace::is_default)
}

/// Execute-time freshness gate for the sync dialog (lenient: sync's
/// `SyncModeInfo` is the complete plan). Conditionally snapshots the
/// involved workspaces, then verifies the dialog's cached plan still
/// describes reality. Runs in the confirmation's job. A refusal leaves
/// its reason in the dialog's notice.
fn gate_sync(
    ctx: &workspace_link::RepoContext,
    dialog: &mut SyncDialog,
    settings: &RunSettings,
) -> Gate {
    let Some(target) = dialog.selected_target().cloned() else {
        dialog.notice = vec!["no target is selected".to_string()];
        return Gate::Refuse {
            stale_default: false,
        };
    };
    let Some(mut info) = dialog.sync_info().cloned() else {
        dialog.notice = vec!["sync mode not detected".to_string()];
        return Gate::Refuse {
            stale_default: false,
        };
    };
    // Compare against the freshness baseline (op head when the dialog data
    // was last refreshed), not the recompute-mutated `sync_info.op_head`
    // (re-stamped to "now" on every target change), which would mask
    // external movement that happened before the user pressed Enter.
    // No baseline means nothing to measure movement against, so there is
    // no gate, so refuse rather than execute ungated.
    let Some(baseline) = dialog.freshness_baseline.clone() else {
        dialog.notice = vec![
            "no freshness baseline (the operation head could not be read) — retry".to_string(),
        ];
        return Gate::Refuse {
            stale_default: false,
        };
    };
    info.op_head = baseline;
    let src_name = dialog.source_name.clone();
    let src_path = dialog.source_path.clone();
    // A bookmark-planning failure blocks confirmation. Executing anyway
    // would run placements the preview could not show, which is the whole
    // failure mode the single producer exists to remove.
    let planning_failed = dialog.has_operation() && dialog.bookmark_plan().is_none();
    // The plan the preview showed. The gate re-proves *this* plan's inputs
    // before forgiving op-head movement, so what executes is what was
    // previewed rather than a re-plan that happens to look similar.
    let frozen_plan = dialog.bookmark_plan().cloned();
    if planning_failed {
        if dialog.notice.is_empty() {
            dialog.notice = vec!["bookmark planning failed — cannot confirm".to_string()];
        }
        return Gate::Refuse {
            stale_default: false,
        };
    }

    let required: Vec<(&str, jujutsu::WorkspaceRoot<'_>)> = vec![
        (
            src_name.as_str(),
            jujutsu::WorkspaceRoot::Resolved(src_path.as_path()),
        ),
        (
            target.name.as_str(),
            jujutsu::WorkspaceRoot::Resolved(target.path.as_path()),
        ),
    ];
    let ws_tmpl = settings.workspace_path.clone();
    let repo_name = settings.repo_name.clone();
    let guard = frozen_plan.as_ref().map(|plan| commands::PlanGuard {
        plan,
        workspace_path_template: &ws_tmpl,
        repo_name: &repo_name,
    });
    let freshness = match commands::check_freshness(
        ctx,
        &info,
        &src_name,
        &target.name,
        &required,
        true,
        guard,
    ) {
        Ok(f) => f,
        Err(e) => {
            dialog.notice = dialog_common::command_error_lines(&e);
            return Gate::Refuse {
                stale_default: refuses_stale_default(&e),
            };
        }
    };
    match freshness {
        commands::Freshness::Unchanged => Gate::Proceed,
        commands::Freshness::Equivalent(fresh) => {
            // SyncParamsOwned paths are executable state, and op-head
            // movement can include a forget/re-add that relocates a
            // workspace, so verify both paths by name before deferring.
            let paths_ok = jujutsu::list_workspaces(ctx).is_ok_and(|wss| {
                let path_of = |n: &str| wss.iter().find(|w| w.name == n).map(|w| w.path.clone());
                path_of(&src_name).as_deref() == Some(src_path.as_path())
                    && path_of(&target.name).as_deref() == Some(target.path.as_path())
            });
            if paths_ok {
                dialog.set_sync_info(*fresh);
                Gate::Proceed
            } else {
                Gate::Refresh
            }
        }
        commands::Freshness::Changed => Gate::Refresh,
    }
}

/// Execute-time freshness gate for the close/transfer dialog (strict:
/// the executable plan spans revisions/bookmarks/target entries beyond
/// `SyncModeInfo`, so any op-head movement refreshes and re-confirms).
fn gate_close(
    ctx: &workspace_link::RepoContext,
    dialog: &mut CloseDialog,
    op: Operation,
    settings: &RunSettings,
) -> Gate {
    // See gate_sync: refuse to execute against possibly-stale list
    // data; re-attempt via stale_refresh so Enter literally retries.
    let src_name = dialog.workspace_name.clone();
    let src_path = dialog.workspace_path.clone();
    let target = dialog.selected_target().cloned();
    let info = dialog.close_info.clone();
    let baseline = dialog.freshness_baseline.clone();
    // A bookmark-planning failure blocks confirmation: executing would run
    // placements the preview could not show, and the planning errors that
    // reach here (a conflicted or ambiguous bookmark, a forced squash with
    // no unique chain) are exactly the ones that must stop the operation.
    let frozen_plan = dialog.bookmark_plan(op).cloned();
    let ws_tmpl = settings.workspace_path.clone();
    let repo_name = settings.repo_name.clone();
    if dialog.planning_failed() {
        if dialog.notice.is_empty() {
            dialog.notice = vec!["bookmark planning failed — cannot confirm".to_string()];
        }
        return Gate::Refuse {
            stale_default: false,
        };
    }

    // Snapshot exactly what the chosen operation consumes: source
    // always; target unless this is a disposal op.
    let disposal = matches!(op, Operation::Detach | Operation::Abandon);
    let mut required: Vec<(&str, jujutsu::WorkspaceRoot<'_>)> = vec![(
        src_name.as_str(),
        jujutsu::WorkspaceRoot::Resolved(src_path.as_path()),
    )];
    if !disposal && let Some(t) = &target {
        required.push((
            t.name.as_str(),
            jujutsu::WorkspaceRoot::Resolved(t.path.as_path()),
        ));
    }

    let Some(mut info) = info else {
        // No cached plan (only possible with an empty target list, which
        // only disposal ops survive): snapshot and proceed; the defer
        // path re-detects post-snapshot.
        return match commands::snapshot_workspaces(ctx, &required) {
            Ok(()) => Gate::Proceed,
            Err(e) => {
                dialog.notice = dialog_common::command_error_lines(&e);
                Gate::Refuse {
                    stale_default: refuses_stale_default(&e),
                }
            }
        };
    };
    let tgt_name = target
        .as_ref()
        .map(|t| t.name.clone())
        .unwrap_or_else(|| "default".to_string());

    // Compare against the freshness baseline, not the recompute-mutated
    // `close_info.op_head` (see gate_sync / the field doc). No
    // baseline means no gate, so refuse.
    let Some(baseline) = baseline else {
        dialog.notice = vec![
            "no freshness baseline (the operation head could not be read) — retry".to_string(),
        ];
        return Gate::Refuse {
            stale_default: false,
        };
    };
    info.op_head = baseline;

    // Strict here (any op-head movement refreshes), so the guard only ever
    // rules out a plan the strict check would already have rejected. It is
    // passed for uniformity, and because a future lenient path here must
    // not silently lose the bookmark check.
    let guard = frozen_plan.as_ref().map(|plan| commands::PlanGuard {
        plan,
        workspace_path_template: &ws_tmpl,
        repo_name: &repo_name,
    });
    match commands::check_freshness(ctx, &info, &src_name, &tgt_name, &required, false, guard) {
        // Equivalent is unreachable with allow_equivalent == false; it
        // counts as fresh.
        Ok(commands::Freshness::Unchanged | commands::Freshness::Equivalent(_)) => Gate::Proceed,
        Ok(commands::Freshness::Changed) => Gate::Refresh,
        Err(e) => {
            dialog.notice = dialog_common::command_error_lines(&e);
            Gate::Refuse {
                stale_default: refuses_stale_default(&e),
            }
        }
    }
}

/// The sync a confirmed dialog runs: built in its job, after the gate, from
/// the dialog it consumed (whose plan the gate may have refreshed) and the
/// session settings.
fn sync_effect(
    dialog: &SyncDialog,
    settings: &RunSettings,
    label: String,
) -> Result<PendingHandoff, String> {
    // A dialog with an operation has a target; this is the guard for one
    // that somehow does not.
    let target = dialog
        .selected_target()
        .cloned()
        .ok_or("sync has no target selected")?;
    let info = dialog.sync_info().ok_or("sync mode not detected")?;
    let params = commands::sync::SyncParamsOwned {
        info: info.clone(),
        source_name: dialog.source_name.clone(),
        source_path: dialog.source_path.clone(),
        target_name: target.name,
        target_path: target.path,
        workspace_path_template: settings.workspace_path.clone(),
        repo_name: settings.repo_name.clone(),
        author: settings.author.clone(),
        preserve_finder_xattrs: settings.preserve_finder_xattrs,
    };
    Ok(PendingHandoff::Sync { params, label })
}

/// The close or transfer a confirmed dialog runs (by its intent), built in
/// its job after the gate. A disposal with no cached plan detects the sync
/// mode here, after the gate's snapshot.
fn close_effect(
    ctx: &workspace_link::RepoContext,
    dialog: &CloseDialog,
    operation: Operation,
    settings: &RunSettings,
    label: String,
) -> Result<PendingHandoff, String> {
    let name = dialog.workspace_name.clone();
    let path = dialog.workspace_path.clone();
    let target = dialog.selected_target();
    let target_name = target.map_or_else(|| "default".to_string(), |t| t.name.clone());
    let target_change_id = target.map(|t| t.change_id.clone()).unwrap_or_default();
    let target_ws_path = target.map_or_else(|| ctx.root().to_path_buf(), |t| t.path.clone());
    let close_info = dialog.close_info.clone();
    match dialog.intent {
        DialogIntent::Close => {
            let method = commands::types::CloseMethod::try_from(operation)
                .map_err(|_| format!("unexpected close operation: {operation:?}"))?;
            let info = match close_info {
                Some(info) => info,
                None => {
                    if !matches!(
                        method,
                        commands::types::CloseMethod::Detach
                            | commands::types::CloseMethod::Abandon
                    ) {
                        return Err("sync mode not detected".to_string());
                    }
                    // Only a disposal survives an empty target list, and it
                    // needs a plan only for the command layer's bookkeeping.
                    commands::detect_sync_mode(ctx, &name, &target_name)
                        .map_err(|e| format!("could not read repository state: {e:#}"))?
                }
            };
            let params = commands::close::CloseParamsOwned {
                source_name: name,
                source_path: path,
                target_name,
                target_path: target_ws_path,
                target_change_id,
                method,
                delete_files: dialog.delete_files,
                bookmark_action: dialog.bookmark_action,
                bookmarks: dialog.bookmarks.clone(),
                revisions: dialog.abandon_revisions.clone(),
                workspace_path_template: settings.workspace_path.clone(),
                repo_name: settings.repo_name.clone(),
                author: settings.author.clone(),
                preserve_finder_xattrs: settings.preserve_finder_xattrs,
            };
            Ok(PendingHandoff::Close {
                params,
                info,
                label,
            })
        }
        DialogIntent::Transfer => {
            let method = commands::types::TransferMethod::try_from(operation)
                .map_err(|_| format!("unexpected transfer operation: {operation:?}"))?;
            let info = close_info.ok_or("sync mode not detected")?;
            let params = commands::transfer::TransferParamsOwned {
                source_name: name,
                source_path: path,
                target_name,
                target_path: target_ws_path,
                method,
                workspace_path_template: settings.workspace_path.clone(),
                repo_name: settings.repo_name.clone(),
                author: settings.author.clone(),
                preserve_finder_xattrs: settings.preserve_finder_xattrs,
            };
            Ok(PendingHandoff::Transfer {
                params,
                info,
                label,
            })
        }
    }
}

/// Why the TUI cannot create from the source workspace at `source_root`, or
/// with the anchored entry workspace, and whether that is because attachment
/// could not be determined (which blocks dialogs).
struct CreateRefusal {
    text: String,
    undetermined: bool,
    /// Set when the refusal is over a value the form can change, which
    /// returns the user to the form rather than the list.
    input: Option<commands::create::CreateInput>,
}

/// Whether the source workspace `source_name` at `source_root` (assessed as
/// `source_assessment`) and the anchored entry workspace are both this
/// repository's.
///
/// The command layer refuses too, which is what makes the refusal binding
/// for the CLI (enforcement belongs in the command layer, not UI
/// prevention). This is the second line, run when the dialog opens so the
/// user finds out before filling it in, and again in the confirmation's job.
fn create_roots_refusal(
    ctx: &workspace_link::RepoContext,
    source_name: &str,
    source_root: &Path,
    source_assessment: Result<workspace_link::WorkspaceAssessment>,
) -> Result<(), CreateRefusal> {
    // The two workspace contexts, kept apart: the source is the workspace the
    // dialog opened on (whose revision the new one branches from, and which
    // is stepped forward when its head is non-trivial). The TUI supplies the
    // anchored default workspace as the entry, independent of its launch
    // directory; creation snapshots that entry as well as the source.
    let entry_ws_root = ctx.root().to_path_buf();
    let entry_assessment = ctx.assess(jujutsu::WorkspaceRoot::Resolved(&entry_ws_root));
    for (role, name, root, assessment) in [
        ("source", source_name, source_root, source_assessment),
        (
            "entry",
            jujutsu::ANCHOR_WORKSPACE,
            entry_ws_root.as_path(),
            entry_assessment,
        ),
    ] {
        let at = if root.as_os_str().is_empty() {
            String::new()
        } else {
            format!(" at {}", approvals::render_path(root))
        };
        match assessment {
            Ok(workspace_link::WorkspaceAssessment::Attached(_)) => {}
            Ok(workspace_link::WorkspaceAssessment::Issue(issue)) => {
                return Err(CreateRefusal {
                    text: format!(
                        "cannot create from the {role} workspace{at}, because {issue}. {}",
                        workspace_link::repair_advice(name, &issue)
                    ),
                    undetermined: false,
                    input: None,
                });
            }
            Err(e) => {
                return Err(CreateRefusal {
                    text: format!(
                        "cannot create: whether the {role} workspace{at} belongs to this \
                         repository could not be determined: {e:#}"
                    ),
                    undetermined: true,
                    input: None,
                });
            }
        }
    }
    Ok(())
}

/// What a Create confirmation's checks found, short of creating.
enum CreateChecked {
    /// Every hook is approved: run this creation.
    Run(commands::create::CreateParamsOwned),
    /// Ask about these hooks first.
    Ask {
        params: commands::create::CreateParamsOwned,
        unapproved: Vec<approvals::HookCommand>,
    },
}

/// A Create confirmation's checks after its probe: the source and entry
/// workspaces, the resolved path, and the hook gate against a fresh read of
/// the approval store. Runs in the confirmation's job.
fn check_create(
    ctx: &workspace_link::RepoContext,
    form: &CreateForm,
    config: config::Config,
    repo_name: String,
    approval: Option<ApprovalState>,
) -> Result<CreateChecked, CreateRefusal> {
    let refuse = |text: String| CreateRefusal {
        text,
        undetermined: false,
        input: None,
    };
    let CreateForm { dialog, source } = form;
    let vals = dialog.values();
    let entry_ws_root = ctx.root().to_path_buf();
    let source_ws_root = source.root.operational_path().to_path_buf();
    let assessment = ctx.assess(jujutsu::WorkspaceRoot::Resolved(&source_ws_root));
    create_roots_refusal(ctx, &source.name, &source_ws_root, assessment)?;

    let ws_path = ctx.root().join(&vals.path);
    // The dialog's Path is read-only, so its path is always the template's.
    commands::create::validate_resolved_path(
        &ws_path,
        ctx.root(),
        Some(config.workspace_path.as_str()),
    )
    .map_err(|e| CreateRefusal {
        input: commands::create::refused_input(&e),
        ..refuse(format!("{e:#}"))
    })?;
    let (plan, unapproved, identity, store) = match approval {
        None => (
            approvals::ApprovedHookPlan::default(),
            Vec::new(),
            None,
            None,
        ),
        Some(state) => {
            // Fail closed: an unusable or unreadable store cannot authorize a
            // hook, and ji has no create-without-hooks mode.
            if let Some(why) = state.unusable {
                return Err(refuse(why));
            }
            let stored = approvals::load(&state.store).map_err(|e| refuse(format!("{e:#}")))?;
            let (plan, unapproved) = match approvals::gate(&config, &state.identity, &stored) {
                approvals::Gate::Approved(plan) => (plan, Vec::new()),
                approvals::Gate::NeedsApproval { plan, unapproved } => (plan, unapproved),
            };
            (plan, unapproved, Some(state.identity), Some(state.store))
        }
    };
    let params = commands::create::CreateParamsOwned {
        ctx: ctx.clone(),
        config,
        repo_name,
        bookmark: vals.bookmark,
        revision: vals.revision,
        entry_ws_root,
        source_ws_root,
        ws_path,
        msg: vals.msg,
        gate: approvals::GateOutcome {
            plan,
            just_confirmed: Vec::new(),
            warning: None,
            identity,
            store,
        },
        source_expect: Some(source.clone()),
    };
    Ok(if unapproved.is_empty() {
        CreateChecked::Run(params)
    } else {
        CreateChecked::Ask { params, unapproved }
    })
}

/// The hook-approval modal's footer: declining returns to the Create form.
fn approve_hooks_footer() -> Footer<'static> {
    Footer::new(vec![
        FooterKey::proceed("y/Enter", "approve and create"),
        FooterKey::secondary("n/Esc", "back"),
    ])
}

/// The forget prompt's footer: forgetting drops only jj's registration.
fn forget_footer() -> Footer<'static> {
    Footer::new(vec![
        FooterKey::proceed("y", "forget"),
        FooterKey::secondary("n/Esc", "cancel"),
    ])
}

/// The remove-files prompt's footer: red, since the op log cannot bring a
/// deleted directory back.
fn remove_files_footer() -> Footer<'static> {
    Footer::new(vec![
        FooterKey::destroy("y", "remove"),
        FooterKey::secondary("n/Esc", "keep"),
    ])
}

/// The op-restore and undo/redo confirmations' footer.
fn restore_footer() -> Footer<'static> {
    Footer::new(vec![
        FooterKey::proceed("Enter", "confirm"),
        FooterKey::secondary("Esc", "cancel"),
    ])
}

/// The config-warning modal's footer: `Enter` is dim while a warning blocks.
fn config_warning_footer(blocking: bool) -> Footer<'static> {
    Footer::new(vec![
        FooterKey::proceed("Enter", "continue").available(!blocking),
        FooterKey::secondary("Esc", if blocking { "back" } else { "cancel" }),
    ])
}

/// The stale alert's footer: `q` and `Esc` both exit.
fn stale_alert_footer() -> Footer<'static> {
    Footer::new(vec![
        FooterKey::proceed("r", "resolve"),
        FooterKey::secondary("q/Esc", "exit"),
    ])
}

struct Startup {
    workspaces: Vec<jujutsu::Workspace>,
    config: config::Config,
    repo_name: String,
    graph_output: String,
    line_heads: Vec<Option<String>>,
    close_cd: CloseCdDirs,
    action_history: action_history::ActionHistory,
}

/// All post-anchor startup reads and directory preparation, before raw mode.
fn prepare_startup(ctx: &workspace_link::RepoContext) -> Result<Startup> {
    let repo_root = ctx.root().to_path_buf();
    // From the anchor, not a fresh probe: `RepoContext::discover` already
    // resolved and retained this. Owned, because it is cloned into the close-cd
    // fallback closure and moved into `App`.
    let current_root = ctx.current_workspace_root().to_path_buf();
    let mut workspaces = jujutsu::list_workspaces(ctx)?;
    let current = ctx.match_current_root(workspaces.iter().map(|ws| ws.path.as_path()));
    for (index, ws) in workspaces.iter_mut().enumerate() {
        ws.is_current = current == workspace_link::CurrentMatch::One(index);
    }
    let config = config::load_config(ctx)?;

    if workspaces.is_empty() {
        anyhow::bail!("no workspaces found");
    }

    // All data is fetched before entering raw mode. The graph query is a
    // plain read, so it belongs here with the workspace list and the config:
    // after raw mode, a slow `jj log` would freeze a blank alternate screen and
    // any jj diagnostic would land on a raw-mode terminal.
    let repo_name = config::resolve_repo_name(&config, &repo_root);
    let (graph_output, line_heads) =
        jujutsu::log_graph_with_heads(ctx, config.log_template.as_deref())
            .unwrap_or_else(|_| (String::new(), Vec::new()));
    // Reorder workspace revisions to match the graph's visual order.
    sort_revisions_by_graph(&line_heads, &mut workspaces);

    // The post-close `cd`'s two directories, retained here, before raw mode
    // and before anything in this session can mutate a workspace. Capturing
    // them later would retain whatever is at those pathnames *after* the close
    // that made the `cd` necessary, which is the state the guard exists to
    // detect. The launch cwd falls back to the current workspace root for a
    // shell whose cwd cannot be read.
    //
    // The safety destination is not captured at all: it comes from the anchor,
    // whose path and identity were taken together, so it cannot retain a root
    // that replaced the anchored one between discovery and here.
    let close_cd = CloseCdDirs {
        origin: workspace_link::RetainedDir::capture(
            &std::env::current_dir().unwrap_or_else(|_| current_root.clone()),
        )
        .context("retaining the directory ji was launched from")?,
        safety: ctx.retained_root(),
    };

    // All data is fetched before entering raw mode, and this is data: a
    // filesystem read that can fail, and a repository proof that can fail
    // too. A refusal after the alternate screen is up would be printed onto a
    // raw-mode terminal.
    //
    // `ensure_ji_dir` comes after `load`, because `load` tolerates a missing
    // file and the directory is only needed for the first *save*. That save
    // happens inside the event loop, so the directory must exist before raw
    // mode.
    let action_history = action_history::ActionHistory::load(ctx)?;
    jj_utils::ensure_ji_dir(jj_utils::JiDir::Repo(ctx))?;

    Ok(Startup {
        workspaces,
        config,
        repo_name,
        graph_output,
        line_heads,
        close_cd,
        action_history,
    })
}

pub fn run() -> Result<()> {
    // Anchor once, before anything else reads the repository and before raw
    // mode, so a failure here is an ordinary error rather than a corrupted
    // screen.
    let ctx = commands::anchor()?;
    let Startup {
        workspaces,
        config,
        repo_name,
        graph_output,
        line_heads,
        close_cd,
        action_history,
    } = prepare_startup(&ctx)?;

    // Enter TUI
    terminal::enable_raw_mode().context("failed to enable raw mode")?;
    let guard = TerminalGuard::new();
    let mut stdout = io::stdout();
    crossterm::execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableFocusChange
    )
    .context("failed to enter alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(
        workspaces,
        config,
        ctx,
        close_cd,
        repo_name,
        &graph_output,
        line_heads,
        action_history,
        Box::new(clipboard::ArboardClipboard),
    );

    // Sync graph to initially selected workspace
    app.sync_graph_to_selection();
    let mut cadence = machine::Cadence::new(&app.ctx);
    app.check_staleness_at_launch();

    // From here on, every state change goes through the owner.
    let tui = Tui::new(app);
    let restorer = guard.restorer();
    let ended = machine::with_panic_hook(restorer, || {
        machine::run_loop(
            tui,
            &mut terminal,
            &mut machine::TerminalEvents,
            &mut cadence,
            &mut || guard.restore(),
            &mut |e| eprintln!("ji: the terminal session failed: {e}"),
        )
    });
    // Explicit, rather than relying solely on Drop ordering; a no-op after a
    // fatal error, whose sequence already restored.
    guard.restore();
    let Ok(machine::Exit {
        action,
        ctx,
        errors,
    }) = ended
    else {
        return Err(AlreadyReported.into());
    };

    // The session exited straight after a failure it drew at most once (the
    // removal after closing the current workspace, which set the `cd`
    // first): report it where it can be read, and still apply the `cd`.
    for error in &errors {
        eprintln!("ji: {error}");
    }

    // Post-TUI cd execution (the shell cd directive). SwitchTo is a user switch
    // (non-zero if it can't cd); CloseCd lands at safety after closing the cwd's
    // workspace (rescue iff the launch cwd is gone).
    match action {
        Some(Action::SwitchTo(target)) => apply_switch_target(&ctx, &target)?,
        Some(Action::CloseCd { origin, safety }) => shell::apply_close_cd(&origin, &safety)?,
        Some(Action::Abandon { label }) => {
            eprintln!("ji: abandoned {label}; interrupting its processes");
            // The terminal is restored. SIGINT to ji's own process group
            // reaches the job's hook and jj children and ji itself, which
            // exits as an interrupted process would.
            let _ = rustix::process::kill_process_group(
                rustix::process::getpgrp(),
                rustix::process::Signal::INT,
            );
            return Err(AlreadyReported.into());
        }
        Some(Action::Quit) | None => {}
    }
    if !errors.is_empty() {
        return Err(AlreadyReported.into());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookmarks_dialog::BookmarksSubject;
    use crossterm::event::{Event, KeyModifiers};
    use dialog_common::KeyRole;
    use ji_test_support::TestEnv;
    use machine::{EventSource, Tick};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};

    /// Input a test queues for the loop's reads and settling drains.
    #[derive(Default)]
    struct ScriptedEvents(std::collections::VecDeque<Event>);

    impl EventSource for ScriptedEvents {
        fn poll(&mut self, _timeout: std::time::Duration) -> io::Result<bool> {
            Ok(!self.0.is_empty())
        }

        fn read(&mut self) -> io::Result<Event> {
            self.0
                .pop_front()
                .ok_or_else(|| io::Error::other("no scripted event"))
        }
    }

    fn no_input() -> ScriptedEvents {
        ScriptedEvents::default()
    }

    /// Run `effect` the way its job would, then settle it: the drain-arm
    /// tests' direct route, with no `Tui` around it.
    fn run_effect(app: &mut App, effect: PendingHandoff) -> Option<Mode> {
        let ctx = app.ctx.clone();
        effect::apply(app, effect::execute(effect, &ctx))
    }

    fn key(code: KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// `run` touches the filesystem before entering raw mode.
    ///
    /// A source assertion, because `TestBackend` cannot observe *when*
    /// `enable_raw_mode` was called relative to a filesystem read; it replaces
    /// the backend, not the terminal-mode calls. Both startup steps are pinned,
    /// not just the load: each can fail, and a refusal printed onto a raw-mode
    /// terminal on the alternate screen is what fetching all data before raw
    /// mode prevents.
    #[test]
    fn the_tui_touches_the_filesystem_before_entering_raw_mode() {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tui/mod.rs"),
        )
        .expect("read tui/mod.rs");
        // Bound each body and strip comments: neither a comment nor a test
        // mentioning a moved call may satisfy the production ordering pin.
        let body = |signature| {
            src.split_once(signature)
                .expect("function exists")
                .1
                .split_once("\n}")
                .expect("function ends")
                .0
                .lines()
                .map(|l| l.split_once("//").map_or(l, |(code, _)| code))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let run = body("pub fn run() -> Result<()> {");
        let raw_mode = run.find("enable_raw_mode").expect("run() enters raw mode");
        let startup = run
            .find("prepare_startup(&ctx)?")
            .expect("run prepares startup");
        assert!(
            startup < raw_mode,
            "all startup must finish before raw mode"
        );

        let phase =
            body("fn prepare_startup(ctx: &workspace_link::RepoContext) -> Result<Startup> {");
        assert!(!phase.contains("enable_raw_mode"));
        let mut previous = None;
        for step in [
            "list_workspaces(",
            "load_config(",
            "log_graph_with_heads(",
            "RetainedDir::capture(",
            "ActionHistory::load(",
            "ensure_ji_dir(",
        ] {
            let at = phase
                .find(step)
                .unwrap_or_else(|| panic!("startup performs `{step}`"));
            assert!(
                previous.is_none_or(|before| before < at),
                "startup must preserve read order through `{step}` before raw mode"
            );
            previous = Some(at);
        }
    }

    fn workspace() -> jujutsu::Workspace {
        jujutsu::Workspace {
            name: "feature".to_string(),
            change_id: "head-change".to_string(),
            description: "workspace head".to_string(),
            bookmarks_at_head: vec![],
            bookmarks_behind: vec![],
            is_current: true,
            path: PathBuf::from("/repo/feature"),
            root_diagnostic: None,
            revisions: vec![
                jujutsu::RevisionInfo {
                    change_id: "rev-0".to_string(),
                    description: "head".to_string(),
                },
                jujutsu::RevisionInfo {
                    change_id: "rev-1".to_string(),
                    description: "parent".to_string(),
                },
            ],
            last_modified: None,
        }
    }

    /// Retained directories for a fixture that never exercises the post-close
    /// `cd`. They have to resolve (`RetainedDir::capture` canonicalizes), so
    /// they point at the process temp directory rather than the fake `/repo`
    /// tree the rendering fixtures use. Nothing here reads their value.
    fn unused_close_cd() -> CloseCdDirs {
        let here = std::env::temp_dir();
        CloseCdDirs {
            origin: workspace_link::RetainedDir::capture(&here).unwrap(),
            safety: workspace_link::RetainedDir::capture(&here).unwrap(),
        }
    }

    fn app_with_revisions() -> App {
        App::new(
            vec![workspace()],
            config::Config::default(),
            workspace_link::RepoContext::for_test(PathBuf::from("/repo")),
            unused_close_cd(),
            "repo".to_string(),
            "rev-0\nrev-1\nhead-change\n",
            vec![
                Some("rev-0".to_string()),
                Some("rev-1".to_string()),
                Some("head-change".to_string()),
            ],
            action_history::ActionHistory::new(),
            Box::new(clipboard::RecordingClipboard::default()),
        )
    }

    #[test]
    fn post_close_action_origin_is_launch_cwd_not_repo_root() {
        // Real directories: the action carries retained ones, and a retained
        // directory cannot be built from a pathname that does not resolve.
        // That property lets the post-loop application tell an intact
        // destination from a replaced one.
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_root = tmp.path().join("repo");
        let launch_cwd = repo_root.join("ws-feature").join("subdir");
        std::fs::create_dir_all(&launch_cwd).unwrap();
        let dirs = CloseCdDirs {
            origin: workspace_link::RetainedDir::capture(&launch_cwd).unwrap(),
            safety: workspace_link::RetainedDir::capture(&repo_root).unwrap(),
        };

        match post_close_action(&dirs) {
            Action::CloseCd { origin, safety } => {
                // The cwd, not the workspace root: rescue keys on whether the
                // directory the user is standing in survived.
                assert_eq!(origin.operational_path(), launch_cwd);
                assert_eq!(safety.operational_path(), repo_root);
            }
            _ => panic!("expected CloseCd"),
        }
    }

    #[test]
    fn handoff_terminal_classification_matches_interactivity() {
        let (env, root, _) = jj_repo_with_workspaces(&[]);
        let ctx = workspace_link::RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let ws = ctx
            .assess_workspace("default", jujutsu::WorkspaceRoot::Resolved(&root))
            .unwrap()
            .unwrap();
        let info = commands::detect_sync_mode(&ctx, "default", "default").unwrap();
        let op = info.op_head.clone();
        let handoffs = [
            PendingHandoff::Split {
                change_id: "abc".into(),
            },
            PendingHandoff::Create {
                params: commands::create::CreateParamsOwned {
                    ctx: ctx.clone(),
                    config: config::Config::default(),
                    repo_name: "repo".into(),
                    bookmark: "new".into(),
                    revision: "@".into(),
                    entry_ws_root: root.clone(),
                    source_ws_root: root.clone(),
                    ws_path: env.path().join("new"),
                    msg: String::new(),
                    gate: approvals::GateOutcome {
                        plan: approvals::ApprovedHookPlan::default(),
                        just_confirmed: vec![],
                        warning: None,
                        identity: None,
                        store: None,
                    },
                    source_expect: None,
                },
                form: Box::new(create_form_over(&env, &root)),
            },
            PendingHandoff::RemoveDirAll {
                dir: ctx.retained_root(),
            },
            PendingHandoff::Sync {
                params: commands::sync::SyncParamsOwned {
                    info: info.clone(),
                    source_name: "default".into(),
                    source_path: root.clone(),
                    target_name: "default".into(),
                    target_path: root.clone(),
                    workspace_path_template: String::new(),
                    repo_name: "repo".into(),
                    author: None,
                    preserve_finder_xattrs: false,
                },
                label: "sync".into(),
            },
            PendingHandoff::Close {
                params: commands::close::CloseParamsOwned {
                    source_name: "default".into(),
                    source_path: root.clone(),
                    target_name: "default".into(),
                    target_path: root.clone(),
                    target_change_id: String::new(),
                    method: commands::types::CloseMethod::Detach,
                    delete_files: false,
                    bookmark_action: commands::types::BookmarkAction::NoAction,
                    bookmarks: vec![],
                    revisions: vec![],
                    workspace_path_template: String::new(),
                    repo_name: "repo".into(),
                    author: None,
                    preserve_finder_xattrs: false,
                },
                info: info.clone(),
                label: "close".into(),
            },
            PendingHandoff::Transfer {
                params: commands::transfer::TransferParamsOwned {
                    source_name: "default".into(),
                    source_path: root.clone(),
                    target_name: "default".into(),
                    target_path: root.clone(),
                    method: commands::types::TransferMethod::Merge,
                    workspace_path_template: String::new(),
                    repo_name: "repo".into(),
                    author: None,
                    preserve_finder_xattrs: false,
                },
                info,
                label: "transfer".into(),
            },
            PendingHandoff::OpRestore {
                op_id: op.clone(),
                label: "restore".into(),
                is_redo: false,
                authorize: Authorize::Observed(OpHeads::sorted_for_test(vec![op.clone()])),
            },
            PendingHandoff::OpRestoreFromLog {
                op_id: op.clone(),
                observed: OpHeads::sorted_for_test(vec![op]),
            },
            PendingHandoff::WorkspaceForget {
                pending: PendingForget {
                    name: "ws".into(),
                    path: PathBuf::new(),
                    reason: String::new(),
                },
            },
            PendingHandoff::KeepFiles,
            PendingHandoff::BookmarkCreate {
                name: "bookmark".into(),
                change_id: "abc".into(),
            },
            PendingHandoff::BookmarkTug {
                names: vec![],
                head_id: "abc".into(),
                subject: BookmarksSubject {
                    name: "default".into(),
                    root: root.clone(),
                },
            },
            PendingHandoff::BookmarkDelete {
                names: vec![],
                subject: BookmarksSubject {
                    name: "default".into(),
                    root,
                },
            },
            PendingHandoff::UpdateStaleSequence,
            PendingHandoff::UpdateWorkspaceStale { ws: ws.clone() },
            PendingHandoff::SaveDiff {
                commit_id: String::new(),
                ws: ws.clone(),
                kind: update_stale_dialog::DiffKind::JjOnly,
                rel_path: "file".into(),
            },
            PendingHandoff::SaveAllDiffs {
                ws,
                commit_id: String::new(),
                items: vec![],
                skipped_directories: vec![],
            },
        ];

        for handoff in handoffs {
            // Exhaustive: a new variant must be classified explicitly.
            let interactive_or_terminal_writing = match &handoff {
                PendingHandoff::Split { .. } => true,
                PendingHandoff::Create { .. }
                | PendingHandoff::RemoveDirAll { .. }
                | PendingHandoff::Sync { .. }
                | PendingHandoff::ConfirmSync(_)
                | PendingHandoff::ConfirmClose(_)
                | PendingHandoff::ConfirmCreate(_)
                | PendingHandoff::Close { .. }
                | PendingHandoff::Transfer { .. }
                | PendingHandoff::OpRestore { .. }
                | PendingHandoff::OpRestoreFromLog { .. }
                | PendingHandoff::WorkspaceForget { .. }
                | PendingHandoff::BookmarkCreate { .. }
                | PendingHandoff::BookmarkTug { .. }
                | PendingHandoff::BookmarkDelete { .. }
                | PendingHandoff::UpdateStaleSequence
                | PendingHandoff::UpdateWorkspaceStale { .. }
                | PendingHandoff::SaveDiff { .. }
                | PendingHandoff::SaveAllDiffs { .. }
                | PendingHandoff::KeepFiles => false,
            };
            assert_eq!(
                handoff.requires_terminal_handoff(),
                interactive_or_terminal_writing,
                "{} must surrender the terminal only for interactive or terminal-writing work",
                handoff.working_label()
            );
        }
    }

    #[test]
    fn jj_terminal_inheritance_is_confined_to_split_revision() {
        let source = include_str!("../jujutsu.rs");
        let (before, split_and_after) = source.split_once("pub fn split_revision(").unwrap();
        let (split, after) = split_and_after.split_once("\n}").unwrap();
        assert_eq!(split.matches("Stdio::inherit").count(), 3);
        assert!(
            !before.contains("Stdio::inherit") && !after.contains("Stdio::inherit"),
            "subprocesses run under raw mode must not inherit the terminal; \
             only split_revision may use Stdio::inherit"
        );
    }

    #[test]
    fn working_overlay_renders_label_and_resume_hint() {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| App::draw_working_overlay(frame, frame.area(), "Syncing workspaces"))
            .unwrap();

        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();

        assert!(rendered.contains("Working"));
        assert!(rendered.contains("Syncing workspaces"));
        assert!(rendered.contains("Input resumes when done."));
    }

    /// The value the open Copy dialog's selected row would copy.
    fn copy_value(tui: &Tui) -> Option<&str> {
        match tui.mode() {
            Mode::Copy(dialog) => dialog.selected_value(),
            _ => panic!("the Copy dialog is not open"),
        }
    }

    /// An App whose clipboard records what it is given, and the record.
    fn recording_app(mut app: App) -> (App, Arc<Mutex<Vec<String>>>) {
        let clipboard = clipboard::RecordingClipboard::default();
        let copied = clipboard.copied();
        app.clipboard = Box::new(clipboard);
        (app, copied)
    }

    #[test]
    fn choosing_a_revision_queues_its_split() {
        let tui = press(Tui::new(app_with_revisions()), KeyCode::Char('v'));
        assert!(matches!(tui.mode(), Mode::Split(_)), "`v` opens the picker");
        let tui = press(press(tui, KeyCode::Down), KeyCode::Enter);

        assert!(matches!(tui.mode(), Mode::List));
        assert!(
            matches!(tui.pending(), Some(PendingHandoff::Split { change_id }) if change_id == "rev-1"),
            "the split is queued for the revision chosen"
        );

        let tui = press(
            press(Tui::new(app_with_revisions()), KeyCode::Char('v')),
            KeyCode::Esc,
        );
        assert!(matches!(tui.mode(), Mode::List));
        assert!(tui.pending().is_none(), "Esc queues nothing");
    }

    #[test]
    fn copy_dialog_opens_on_focused_revision_change_id() {
        let mut app = app_with_revisions();
        app.revision_cursor = Some(1);

        let tui = press(Tui::new(app), KeyCode::Char('c'));

        assert_eq!(copy_value(&tui), Some("rev-1"));
    }

    /// The change-ID row cycles through the revisions captured when the dialog
    /// opened, with a cursor of its own: the list's selection can be rebuilt
    /// underneath an open dialog, so the dialog never reads it again.
    #[test]
    fn copy_dialog_change_id_arrows_move_the_dialogs_own_cursor() {
        let mut tui = press(Tui::new(app_with_revisions()), KeyCode::Char('c'));

        for (key, expected) in [
            (KeyCode::Right, "rev-0"),
            (KeyCode::Right, "rev-1"),
            (KeyCode::Right, "rev-1"),
            (KeyCode::Left, "rev-0"),
            (KeyCode::Left, "head-change"),
            (KeyCode::Left, "head-change"),
        ] {
            tui = press(tui, key);
            assert_eq!(copy_value(&tui), Some(expected), "{key:?}");
            assert_eq!(tui.app().revision_cursor, None, "the list's cursor stays");
        }
    }

    #[test]
    fn copy_dialog_arrows_ignore_non_change_id_rows() {
        let mut tui = press(Tui::new(app_with_revisions()), KeyCode::Char('c'));
        tui = press(tui, KeyCode::Up);

        tui = press(tui, KeyCode::Right);

        assert_eq!(copy_value(&tui), Some("feature"));
    }

    #[test]
    fn copying_reports_what_was_copied() {
        let (app, copied) = recording_app(app_with_revisions());
        let tui = press(Tui::new(app), KeyCode::Char('c'));
        assert_eq!(copy_value(&tui), Some("head-change"));

        let tui = press(tui, KeyCode::Enter);

        assert_eq!(*copied.lock().unwrap(), ["head-change"]);
        assert!(matches!(tui.mode(), Mode::List));
        let status = tui.app().status.plain_text();
        assert!(
            status.contains("copied") && status.contains("head-change"),
            "{status}"
        );
    }

    #[test]
    fn a_failed_copy_says_so() {
        let mut app = app_with_revisions();
        app.clipboard = Box::new(clipboard::FailingClipboard);
        let tui = press(Tui::new(app), KeyCode::Char('c'));

        let tui = press(tui, KeyCode::Enter);

        assert!(matches!(tui.mode(), Mode::List));
        assert_eq!(tui.app().status.marker_level(), Some(StatusLevel::Error));
        let status = tui.app().status.plain_text();
        assert!(status.contains("clipboard"), "{status}");
        assert!(!status.contains("copied"), "{status}");
    }

    #[test]
    fn copying_the_status_keeps_it_on_screen() {
        let (mut app, copied) = recording_app(app_with_revisions());
        app.set_status("zzsentinel status".to_string(), StatusLevel::Warning);

        let tui = press(Tui::new(app), KeyCode::Char('p'));

        assert_eq!(*copied.lock().unwrap(), ["zzsentinel status"]);
        let status = tui.app().status.plain_text();
        assert!(status.contains("zzsentinel status"), "{status}");
        assert!(status.contains("copied"), "{status}");
    }

    #[test]
    fn copying_the_planned_commands_reports_and_keeps_the_dialog() {
        for failing in [false, true] {
            let (_env, app, mode) = stale_refusal_dialog(false, false);
            let (mut app, copied) = recording_app(app);
            if failing {
                app.clipboard = Box::new(clipboard::FailingClipboard);
            }
            let tui = press(Tui::starting_in(app, mode), KeyCode::Char('c'));

            assert!(matches!(tui.mode(), Mode::Close(_)), "`c` keeps the dialog");
            let status = tui.app().status.plain_text();
            if failing {
                assert_eq!(tui.app().status.marker_level(), Some(StatusLevel::Error));
                assert!(status.contains("clipboard"), "{status}");
            } else {
                let copied = copied.lock().unwrap().clone();
                assert_eq!(copied.len(), 1);
                assert!(copied[0].contains("jj "), "{copied:?}");
                assert!(status.contains("copied"), "{status}");
            }
        }
    }

    #[test]
    fn stale_update_status_classifies_outcomes() {
        assert_stale_status_outcomes("obs", |error, outcome| {
            stale_update_status("obs", error, outcome)
        });
    }

    #[test]
    fn stale_sequence_status_classifies_outcomes() {
        assert_stale_status_outcomes("default", stale_sequence_status);
    }

    fn assert_stale_status_outcomes(
        name: &str,
        status: impl Fn(Option<&str>, &jujutsu::StalePreservation) -> (String, StatusLevel),
    ) {
        use jujutsu::StalePreservation::{Nothing, Preserved, Unknown};
        assert_eq!(
            status(None, &Nothing),
            (
                format!("{name}: updated successfully - no longer stale"),
                StatusLevel::Success,
            )
        );
        assert_eq!(
            status(None, &Preserved("abcdef0123456789".repeat(4))),
            (
                format!("{name}: updated; jj kept old working copy (jj show abcdef012345)"),
                StatusLevel::Success,
            )
        );
        assert_eq!(
            status(None, &Unknown),
            (
                format!("{name}: updated; jj snapshots old working copy first; see jj op log"),
                StatusLevel::Warning,
            )
        );
        assert_eq!(
            status(Some("boom"), &Unknown),
            (format!("{name}: update failed: boom"), StatusLevel::Error,)
        );
    }

    #[test]
    fn stale_update_status_outcomes_fit_80_columns() {
        use jujutsu::StalePreservation::{Nothing, Preserved, Unknown};
        let long_error = "failed to read a very long path\n".repeat(8);
        for name in ["workspace-123456", "界".repeat(16).as_str()] {
            for (error, outcome) in [
                (None, Preserved("abcdef0123456789".repeat(4))),
                (None, Nothing),
                (None, Unknown),
                (Some(long_error.as_str()), Unknown),
            ] {
                let (text, _) = stale_update_status(name, error, &outcome);
                assert!(
                    unicode_width::UnicodeWidthStr::width(text.as_str()) <= 80,
                    "{text}"
                );
                assert_eq!(text.lines().count(), 1, "{text}");
            }
        }
    }

    #[test]
    fn stale_workspace_status_keeps_commit_hint_visible_at_80_columns() {
        let status = stale_update_status(
            "workspace-123456",
            None,
            &jujutsu::StalePreservation::Preserved("abcdef0123456789".repeat(4)),
        );
        assert_stale_status_visible_at_80_columns(status);
    }

    #[test]
    fn stale_sequence_status_keeps_commit_hint_visible_at_80_columns() {
        let status = stale_sequence_status(
            None,
            &jujutsu::StalePreservation::Preserved("abcdef0123456789".repeat(4)),
        );
        assert_stale_status_visible_at_80_columns(status);
    }

    fn assert_stale_status_visible_at_80_columns((text, level): (String, StatusLevel)) {
        let mut app = app_with_revisions();
        app.set_status(text.clone(), level);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame, &Mode::List)).unwrap();
        let rendered: String = terminal.backend().buffer().content()[80 * 23..]
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert_eq!(rendered.trim_end(), text);
        assert!(rendered.contains("(jj show abcdef012345)"), "{rendered}");
    }

    #[test]
    fn dialog_block_levels() {
        assert_eq!(DialogBlock::ProbeIncomplete.level(), StatusLevel::Warning);
        assert_eq!(
            DialogBlock::WorkspaceListUnavailable.level(),
            StatusLevel::Error
        );
        assert_eq!(
            DialogBlock::AttachmentUndetermined.level(),
            StatusLevel::Error
        );
        assert_ne!(DialogBlock::ProbeIncomplete.reason(), "");
        assert_ne!(DialogBlock::WorkspaceListUnavailable.reason(), "");
        assert_ne!(DialogBlock::AttachmentUndetermined.reason(), "");
    }

    // -----------------------------------------------------------------------
    // Broken-workspace visibility
    // -----------------------------------------------------------------------

    /// A filesystem-only repo tree: one repo-holding root with a real
    /// `.jj/repo` directory, plus `count` linked workspaces pointing at it with
    /// the relative spelling jj itself writes.
    ///
    /// No jj binary: attachment is answered with filesystem I/O
    /// alone, so every assertion below is about ji's own classification rather
    /// than about jj's. The tests that would need a real repository (a live
    /// probe actually running) belong to the integration matrix.
    fn linked_repo(count: usize) -> (tempfile::TempDir, PathBuf, Vec<PathBuf>) {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(repo_root.join(".jj").join("repo")).unwrap();
        let linked = (0..count)
            .map(|i| {
                let ws = tmp.path().join(format!("ws{i}"));
                std::fs::create_dir_all(ws.join(".jj")).unwrap();
                std::fs::write(ws.join(".jj").join("repo"), b"../../repo/.jj/repo").unwrap();
                ws
            })
            .collect();
        (tmp, repo_root, linked)
    }

    fn ws_at(name: &str, path: &Path) -> jujutsu::Workspace {
        jujutsu::Workspace {
            name: name.to_string(),
            change_id: "kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk".to_string(),
            description: String::new(),
            bookmarks_at_head: vec![],
            bookmarks_behind: vec![],
            is_current: false,
            path: path.to_path_buf(),
            root_diagnostic: None,
            revisions: vec![],
            last_modified: None,
        }
    }

    /// An `App` anchored on a real (filesystem-only) repository, so the
    /// assess-before-probe paths actually run. `RepoContext::for_test` cannot
    /// serve here: it fails every guarded call by construction.
    fn app_over(repo_root: &Path, workspaces: Vec<jujutsu::Workspace>) -> App {
        app_over_env(repo_root, workspaces, jujutsu::JjEnv::Inherited)
    }

    /// [`app_over`] for the fixtures backed by a *real* repository, whose
    /// context actually spawns jj and so must stay inside the fixture boundary.
    /// The filesystem-only fixtures never spawn, which is why `app_over` can
    /// default to `Inherited` without observable effect.
    fn app_over_env(
        repo_root: &Path,
        workspaces: Vec<jujutsu::Workspace>,
        env: jujutsu::JjEnv,
    ) -> App {
        let ctx = workspace_link::RepoContext::anchor_between_with_env(repo_root, repo_root, env)
            .unwrap();
        let retained = workspace_link::RetainedDir::capture(repo_root).unwrap();
        App::new(
            workspaces,
            config::Config::default(),
            ctx,
            CloseCdDirs {
                origin: retained.clone(),
                safety: retained,
            },
            "repo".to_string(),
            "",
            vec![],
            action_history::ActionHistory::new(),
            Box::new(clipboard::RecordingClipboard::default()),
        )
    }

    /// The pointer [`dangle`] writes. A constant rather than a literal inside
    /// the helper because the hostile-name test asserts it contributes no
    /// control bytes of its own. That assertion would stop meaning anything if
    /// the helper's spelling drifted away from the one it reads.
    const DANGLED_POINTER: &[u8] = b"../../gone/.jj/repo";

    /// Point `<ws>/.jj/repo` at a path that does not exist, as when a
    /// repository directory is renamed out from under a relative back-pointer.
    /// Returns the pointer it replaced, for [`repair`].
    fn dangle(ws: &Path) -> Vec<u8> {
        dangle_with(ws, DANGLED_POINTER)
    }

    /// [`dangle`] with the stored bytes chosen by the caller, for the tests
    /// about how a pointer *renders*. Bytes rather than `&str`: `.jj/repo` is
    /// file contents, which jj never requires to be UTF-8.
    fn dangle_with(ws: &Path, stored: &[u8]) -> Vec<u8> {
        let entry = ws.join(".jj").join("repo");
        let previous = std::fs::read(&entry).unwrap();
        std::fs::write(&entry, stored).unwrap();
        previous
    }

    /// Put back a pointer captured by [`dangle`]. Restoring the exact bytes
    /// rather than rewriting a relative path by hand keeps the spelling jj
    /// itself chose.
    fn repair(ws: &Path, pointer: &[u8]) {
        let jj = ws.join(".jj");
        let entry = jj.join("repo");
        let _ = std::fs::remove_file(jj.join("loop"));
        std::fs::remove_file(&entry).unwrap();
        std::fs::write(&entry, pointer).unwrap();
    }

    /// Make `<ws>/.jj/repo` resolve through a symlink loop, so classifying it
    /// raises ELOOP: indeterminate, not proof. Deterministic on macOS, unlike
    /// permission bits.
    fn loop_repo_entry(ws: &Path) {
        let jj = ws.join(".jj");
        std::fs::remove_file(jj.join("repo")).unwrap();
        std::os::unix::fs::symlink("loop", jj.join("repo")).unwrap();
        std::os::unix::fs::symlink("repo", jj.join("loop")).unwrap();
    }

    #[test]
    fn a_broken_row_renders_a_marker_without_draw_assessing_anything() {
        // Against the fake `/repo` fixture, whose context fails every guarded
        // call: if `draw` assessed anything, the injected `NoJjDir` would come
        // back as `MissingRoot` and the last assertion would fail.
        let mut app = app_with_revisions();
        app.workspace_list
            .set_stale_names(vec!["feature".to_string()]);
        app.install_broken(HashMap::from([(
            "feature".to_string(),
            workspace_link::WorkspaceIssue::Unlinked(workspace_link::LinkBreak::NoJjDir),
        )]));

        // A broken workspace is never handed to a live probe.
        assert!(
            app.ws_probe_paths().is_empty(),
            "a broken workspace must not reach the staleness probe"
        );

        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame, &Mode::List)).unwrap();
        let buf = terminal.backend().buffer();

        assert_eq!(
            find_fg(buf, "! feature"),
            Some(Color::Blue),
            "broken rows take the `!` gutter"
        );
        assert_eq!(
            find_fg(buf, "feature"),
            Some(Color::Blue),
            "broken outranks stale, which would have painted the name red"
        );
        assert!(
            find_fg(buf, "no .jj directory").is_some(),
            "the selected row's reason is shown"
        );
        assert_eq!(
            app.broken.get("feature"),
            Some(&workspace_link::WorkspaceIssue::Unlinked(
                workspace_link::LinkBreak::NoJjDir
            )),
            "draw must read the precomputed map, never assess"
        );
    }

    #[test]
    fn the_highest_priority_dialog_block_survives() {
        let mut app = app_with_revisions();
        app.block(DialogBlock::ProbeIncomplete);
        app.block(DialogBlock::AttachmentUndetermined);
        app.block(DialogBlock::WorkspaceListUnavailable);
        app.block(DialogBlock::ProbeIncomplete);
        assert_eq!(
            app.dialog_open_block,
            Some(DialogBlock::AttachmentUndetermined),
            "an unresolved identity question must not be erased by a probe notice"
        );

        app.clear_blocks();
        assert_eq!(app.dialog_open_block, None);
        app.block(DialogBlock::WorkspaceListUnavailable);
        app.block(DialogBlock::ProbeIncomplete);
        assert_eq!(
            app.dialog_open_block,
            Some(DialogBlock::WorkspaceListUnavailable)
        );
    }

    #[test]
    fn an_undetermined_workspace_blocks_dialogs_and_is_not_marked_broken() {
        let (_tmp, repo_root, linked) = linked_repo(1);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);

        app.reassess_workspaces();
        assert!(app.broken.is_empty());
        assert_eq!(app.dialog_open_block, None);

        loop_repo_entry(&linked[0]);
        app.reassess_workspaces();
        assert!(
            !app.broken.contains_key("obs"),
            "indeterminate is not proof, so it must not be rendered as broken"
        );
        assert_eq!(
            app.dialog_open_block,
            Some(DialogBlock::AttachmentUndetermined)
        );

        // Never handed to a live probe, so the single-workspace fixture never
        // spawns jj. Its absence also lets `refresh`'s discovery loop
        // terminate instead of spinning to its cap.
        assert_eq!(app.ws_probe_paths(), Vec::<(String, PathBuf)>::new());
        let mut probed = HashSet::new();
        let paths = app.ws_probe_paths();
        assert_eq!(
            app.probe_and_record(paths, &mut probed, Origin::Session),
            Vec::<String>::new()
        );

        // Both passes run on every refresh, and the poll runs every second, so
        // the status area must not grow.
        let shown = app.status.plain_text();
        assert!(shown.contains("could not determine"), "{shown}");
        for _ in 0..3 {
            app.reassess_workspaces();
            let paths = app.ws_probe_paths();
            app.probe_and_record(paths, &mut probed, Origin::Session);
        }
        assert_eq!(app.status.plain_text(), shown);

        // Repaired: the block is retracted by the next wholesale pass rather
        // than latching until some unrelated operation triggers a full refresh.
        // No `clear_blocks()` here; that would be the test doing the work.
        std::fs::remove_file(linked[0].join(".jj").join("repo")).unwrap();
        std::fs::remove_file(linked[0].join(".jj").join("loop")).unwrap();
        std::fs::write(linked[0].join(".jj").join("repo"), b"../../repo/.jj/repo").unwrap();
        app.reassess_workspaces();
        assert_eq!(app.dialog_open_block, None);
        assert!(app.broken.is_empty());
        assert!(
            app.status.is_empty(),
            "the retracted message must go with it: {}",
            app.status.plain_text()
        );

        // A lower-priority block raised in between is not retracted by mistake.
        loop_repo_entry(&linked[0]);
        app.reassess_workspaces();
        app.block(DialogBlock::ProbeIncomplete);
        assert_eq!(
            app.dialog_open_block,
            Some(DialogBlock::AttachmentUndetermined)
        );
    }

    #[test]
    fn a_refused_probe_does_not_count_as_probed() {
        // `probed` means "this workspace's list data is post-snapshot". A
        // refused probe snapshots nothing, so recording it would let a
        // workspace that was broken at probe time and repaired before the
        // rebuild slip through `refresh`'s discovery loop with pre-snapshot
        // data, which that loop exists to prevent.
        let (_tmp, repo_root, linked) = linked_repo(1);
        let ctx = workspace_link::RepoContext::anchor_between(&repo_root, &repo_root).unwrap();
        let mut probed = HashSet::new();

        dangle(&linked[0]);
        let outcome = App::probe_staleness(
            &ctx,
            vec![("obs".to_string(), linked[0].clone())],
            &mut probed,
        );
        assert_eq!(outcome.broken.len(), 1);
        assert!(
            probed.is_empty(),
            "a workspace that was never snapshotted must not be recorded as probed"
        );

        loop_repo_entry(&linked[0]);
        let outcome = App::probe_staleness(
            &ctx,
            vec![("obs".to_string(), linked[0].clone())],
            &mut probed,
        );
        assert_eq!(outcome.undetermined.len(), 1);
        assert!(probed.is_empty());
    }

    /// Make the op head unreadable *without* touching repository identity.
    ///
    /// Root replacement aborts in `ensure_current()` before these helpers run,
    /// so it cannot exercise their own error handling. Replacing
    /// `op_heads/heads` with a file gives `read_dir` a deterministic
    /// `ENOTDIR` while the repository stays provably ours, which permission
    /// bits would not.
    ///
    /// Returns the marker names it displaced, so a test that must ask jj
    /// something *afterwards* can put the repository back. `jj workspace list`
    /// fails outright while the store is unreadable, so an assertion helper
    /// that shells out cannot run in the broken window.
    fn make_op_head_unreadable(repo_root: &Path) -> Vec<String> {
        let heads = repo_root.join(".jj/repo/op_heads/heads");
        let saved = std::fs::read_dir(&heads)
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        if heads.exists() {
            std::fs::remove_dir_all(&heads).unwrap();
        }
        std::fs::create_dir_all(heads.parent().unwrap()).unwrap();
        std::fs::write(&heads, b"not a directory").unwrap();
        saved
    }

    /// Undo [`make_op_head_unreadable`].
    fn restore_op_heads(repo_root: &Path, saved: &[String]) {
        let heads = repo_root.join(".jj/repo/op_heads/heads");
        std::fs::remove_file(&heads).unwrap();
        std::fs::create_dir_all(&heads).unwrap();
        for name in saved {
            std::fs::write(heads.join(name), b"").unwrap();
        }
    }

    fn op_head_id(fill: char) -> jujutsu::OpHeadId {
        jujutsu::OpHeadId::parse(&std::iter::repeat_n(fill, 128).collect::<String>()).unwrap()
    }

    fn with_one_op_head(repo_root: &Path) {
        let heads = repo_root.join(".jj/repo/op_heads/heads");
        std::fs::create_dir_all(&heads).unwrap();
        std::fs::write(heads.join("0".repeat(128)), b"").unwrap();
    }

    #[test]
    fn an_unreadable_op_head_blocks_dialogs_and_stops_the_probe() {
        // `refresh()` reads the op head before probing. The probes are live and
        // snapshotting, so running them with no baseline would mutate the
        // repository while the primitive every gate is measured against is
        // unavailable.
        let (_tmp, repo_root, linked) = linked_repo(1);
        with_one_op_head(&repo_root);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);

        make_op_head_unreadable(&repo_root);
        // A sentinel only the probe path would replace.
        app.workspace_list
            .set_stale_names(vec!["sentinel".to_string()]);
        app.refresh();

        assert_eq!(
            app.dialog_open_block,
            Some(DialogBlock::OpHeadUnavailable),
            "an unreadable op head must block mutating dialogs"
        );
        assert!(
            app.workspace_list.is_stale("sentinel"),
            "and must stop before the live probe rather than snapshotting \
             workspaces against a baseline that does not exist"
        );
    }

    #[test]
    fn the_op_head_block_outranks_an_undetermined_attachment() {
        // Both hold at once here, and the op head has to win: it is the
        // baseline the attachment question would be *measured against*, so a
        // dialog opened under it has no freshness gate at all.
        let (_tmp, repo_root, linked) = linked_repo(1);
        with_one_op_head(&repo_root);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);

        loop_repo_entry(&linked[0]);
        make_op_head_unreadable(&repo_root);
        app.refresh();

        assert_eq!(
            app.dialog_open_block,
            Some(DialogBlock::OpHeadUnavailable),
            "expected the op-head block to outrank the attachment one"
        );
    }

    #[test]
    fn the_staleness_poll_refuses_rather_than_skipping_or_probing() {
        // In `refresh_staleness` a failed read is neither "unchanged", which
        // would skip silently, nor a reason to fall through, which would run
        // the live probe with no baseline.
        let (_tmp, repo_root, linked) = linked_repo(1);
        with_one_op_head(&repo_root);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        app.last_stale_probe_op_head = jujutsu::read_op_heads(&app.ctx).ok();
        assert!(app.last_stale_probe_op_head.is_some(), "fixture unusable");

        make_op_head_unreadable(&repo_root);
        app.workspace_list
            .set_stale_names(vec!["sentinel".to_string()]);
        app.refresh_staleness();

        assert_eq!(
            app.dialog_open_block,
            Some(DialogBlock::OpHeadUnavailable),
            "the refusal must be visible, not silent"
        );
        assert!(
            app.workspace_list.is_stale("sentinel"),
            "and must not fall through to the live probe"
        );
    }

    #[test]
    fn a_post_probe_failure_installs_neither_half_of_the_pair() {
        // `refresh` can read a head, probe live, move the head, and then fail to
        // read the new one. `rebuild_lists` installs the list and the baseline
        // together or not at all.
        let (_tmp, repo_root, linked) = linked_repo(1);
        with_one_op_head(&repo_root);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        let baseline = jujutsu::require_single_op_head(&app.ctx).ok();
        app.fresh_op_head = baseline.clone();
        assert!(baseline.is_some(), "fixture unusable");

        // A sentinel in the *list* half too. Asserting only the baseline would
        // let an implementation that installs a new list, keeps the baseline,
        // and returns `OpHeadUnavailable` pass, leaving the half-updated pair
        // the outcome exists to prevent.
        app.workspace_list
            .set_stale_names(vec!["sentinel".to_string()]);
        let names_before: Vec<String> = app
            .workspace_list
            .workspaces()
            .iter()
            .map(|w| w.name.clone())
            .collect();

        make_op_head_unreadable(&repo_root);
        assert_eq!(
            app.rebuild_lists(None),
            RebuildOutcome::OpHeadUnavailable,
            "the outcome must name the half that failed, not report a list problem"
        );
        assert_eq!(
            app.fresh_op_head, baseline,
            "the previous baseline must survive — a half-updated pair is never installed"
        );
        assert_eq!(
            app.workspace_list
                .workspaces()
                .iter()
                .map(|w| w.name.clone())
                .collect::<Vec<_>>(),
            names_before,
            "and so must the previous list"
        );
        assert!(
            app.workspace_list.is_stale("sentinel"),
            "nothing about the list may be reinstalled"
        );
    }

    #[test]
    fn a_divergent_head_set_still_lets_the_poll_skip_its_live_probe() {
        // The gate asks "has the repository moved", which a divergent head set
        // answers as well as a singular one. Typed `Option<OpHeadId>`, the
        // field would get `None` from `require_single_op_head` for every
        // divergent set, so the early return could never be taken and every
        // poll would run the live, *snapshotting* probe for as long as the
        // divergence lasted.
        let (_tmp, repo_root, _linked) = linked_repo(0);
        let heads = repo_root.join(".jj/repo/op_heads/heads");
        std::fs::create_dir_all(&heads).unwrap();
        for fill in ['a', 'b'] {
            let name: String = std::iter::repeat_n(fill, 128).collect();
            std::fs::write(heads.join(name), b"").unwrap();
        }

        let mut app = app_over(&repo_root, vec![]);
        app.last_stale_probe_op_head = jujutsu::read_op_heads(&app.ctx).ok();
        assert!(
            app.last_stale_probe_op_head
                .as_ref()
                .is_some_and(jujutsu::OpHeads::is_divergent),
            "the fixture must actually be divergent, or this proves nothing"
        );
        assert!(
            app.last_stale_probe_op_head
                .as_ref()
                .is_some_and(|h| h.single().is_none()),
            "and no single head can be named for it — a gate typed `OpHeadId` \
             would hold `None` here, which is precisely the regression. Asserted \
             through `single()` rather than by calling `require_single_op_head`, \
             which now asks jj to resolve several markers and would spawn a \
             subprocess against this filesystem-only fixture's inherited \
             environment — a hermeticity leak the suite's jail catches."
        );

        // A sentinel the fall-through path would clear: `refresh_staleness`
        // re-sets the stale names from its probe, and this fixture has no
        // workspaces to probe, so surviving means the early return was taken.
        app.workspace_list
            .set_stale_names(vec!["sentinel".to_string()]);
        app.refresh_staleness();
        assert!(
            app.workspace_list.is_stale("sentinel"),
            "an unchanged divergent head set must take the early return rather \
             than snapshotting an idle repository on every poll"
        );
    }

    #[test]
    fn a_pointer_edit_is_seen_even_though_it_moves_no_op_head() {
        let (_tmp, repo_root, linked) = linked_repo(1);
        // A stable op head, so `refresh_staleness` takes its early return.
        // Editing `.jj/repo` moves no op head, so an assessment gated on head
        // movement would never see it.
        let heads = repo_root.join(".jj/repo/op_heads/heads");
        std::fs::create_dir_all(&heads).unwrap();
        std::fs::write(heads.join("0".repeat(128)), b"").unwrap();

        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        app.last_stale_probe_op_head = jujutsu::read_op_heads(&app.ctx).ok();
        assert!(app.last_stale_probe_op_head.is_some());

        dangle(&linked[0]);
        app.refresh_staleness();

        assert!(
            matches!(
                app.broken.get("obs"),
                Some(workspace_link::WorkspaceIssue::Unlinked(
                    workspace_link::LinkBreak::DanglingPointer { .. }
                ))
            ),
            "unexpected assessment: {:?}",
            app.broken.get("obs")
        );
        assert_eq!(app.ws_probe_paths(), Vec::<(String, PathBuf)>::new());
    }

    #[test]
    fn a_deleted_root_is_missing_root_not_root_unavailable() {
        // jj's `<Error…>` sentinel pre-empts this in the normal flow, but the
        // TUI keeps the cached path after the directory goes, so this is the
        // one surface where `MissingRoot` is reachable.
        let (_tmp, repo_root, linked) = linked_repo(1);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        app.reassess_workspaces();
        assert_eq!(app.ws_probe_paths().len(), 1);

        std::fs::remove_dir_all(&linked[0]).unwrap();
        app.reassess_workspaces();
        assert_eq!(
            app.broken.get("obs"),
            Some(&workspace_link::WorkspaceIssue::MissingRoot {
                root: linked[0].clone()
            })
        );
        assert_eq!(app.ws_probe_paths(), Vec::<(String, PathBuf)>::new());
    }

    #[test]
    fn an_unresolved_root_diagnostic_reaches_the_marker() {
        // `root_diagnostic` survives `list_workspaces` and lets the TUI
        // distinguish "jj could not resolve this root" from "the path is empty
        // for some other reason", which the empty-path sentinel alone cannot.
        let (_tmp, repo_root, _) = linked_repo(0);
        let mut orphan = ws_at("obs", Path::new(""));
        orphan.root_diagnostic = Some("Failed to resolve workspace root: gone".to_string());
        let mut app = app_over(&repo_root, vec![orphan]);

        app.reassess_workspaces();
        assert_eq!(
            app.broken.get("obs"),
            Some(&workspace_link::WorkspaceIssue::RootUnavailable {
                root: None,
                diagnostic: "Failed to resolve workspace root: gone".to_string()
            })
        );
        assert!(
            app.workspace_list
                .broken_reason("obs")
                .is_some_and(|r| r.contains("Failed to resolve workspace root: gone")),
            "the rendered reason must carry jj's own diagnostic"
        );
        assert_eq!(app.ws_probe_paths(), Vec::<(String, PathBuf)>::new());
    }

    /// The stale default workspace of `stale_update_fixture`, in the state
    /// launch leaves it: the fixture marks it stale for its drain tests.
    fn stale_default_at_launch() -> (TestEnv, App, PathBuf) {
        let (env, mut app, target, _) = stale_update_fixture(true, false);
        app.stale = false;
        app.check_staleness_at_launch();
        (env, app, target)
    }

    /// The launch check runs once, before any op-head movement could trigger
    /// the poll's probe; without it a default workspace already stale at
    /// launch would go unnoticed until some unrelated operation.
    ///
    /// The launch check runs on the App before it is wrapped, so it cannot
    /// open the alert (whose only exits are update and quit): the TUI always
    /// starts on the list.
    #[test]
    fn a_default_workspace_stale_at_launch_gates_actions_without_the_alert() {
        let (_env, app, _target) = stale_default_at_launch();
        assert!(app.stale);
        assert!(app.workspace_list.is_stale("default"));

        // One fixture per action: the alert's exits are update and quit, so
        // nothing returns from it to the list.
        for action in GATED_ACTIONS {
            let (_env, mut app, _target) = stale_default_at_launch();
            // A non-default row, so `t` reaches its gate rather than returning.
            app.workspace_list.select_by_name("obs");
            let tui = press(Tui::new(app), KeyCode::Char(action));
            assert!(matches!(tui.mode(), Mode::StaleAlert), "{action}");
        }
    }

    /// The selected row's name.
    fn selected_name(tui: &Tui) -> String {
        tui.app()
            .workspace_list
            .selected_workspace()
            .unwrap()
            .name
            .clone()
    }

    /// The actions the stale alert guards, per `docs/tui.md`.
    const GATED_ACTIONS: [char; 6] = ['n', 's', 't', 'x', 'v', 'b'];

    #[test]
    fn a_fresh_default_workspace_at_launch_leaves_actions_ungated() {
        let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
        let mut app = app_over_env(
            &root,
            vec![ws_at("default", &root), ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.check_staleness_at_launch();
        assert!(!app.stale);
    }

    /// With the alert closed, `u` on the default row is how the launch gate is
    /// resolved, so a successful update there must lift it.
    #[test]
    fn updating_the_stale_default_from_the_list_lifts_the_launch_gate() {
        let (_env, mut app, _target) = stale_default_at_launch();
        assert!(app.stale);

        app.workspace_list.select_by_name("default");
        let tui = press(Tui::new(app), KeyCode::Char('u'));
        assert!(matches!(tui.mode(), Mode::UpdateStale(_)));
        let tui = press(tui, KeyCode::Char('y'));
        let tui = await_job(tui);

        assert!(!tui.app().workspace_list.is_stale("default"));
        let mut tui = press(tui, KeyCode::Down);
        assert_eq!(selected_name(&tui), "obs");
        for action in GATED_ACTIONS {
            tui = press(tui, KeyCode::Char(action));
            assert!(
                !matches!(tui.mode(), Mode::StaleAlert),
                "{action}: the gate must not outlive the staleness it reported"
            );
            tui = press(tui, KeyCode::Esc);
            assert!(matches!(tui.mode(), Mode::List), "{action}: Esc returns");
        }
    }

    /// An update outside ji can resolve the staleness without moving the op
    /// head, so neither the poll nor a list refresh would notice; the gate
    /// must still not open the alert for a workspace that is no longer stale.
    #[test]
    fn an_external_update_lifts_the_launch_gate_without_an_op_head_move() {
        // One fixture per action, each still latched stale, so every
        // action's own gate must re-probe.
        for action in GATED_ACTIONS {
            let (env, mut app, _target) = stale_default_at_launch();
            assert!(app.stale);
            let before = jujutsu::read_op_heads(&app.ctx).unwrap();
            env.jj(app.ctx.root(), &["workspace", "update-stale"]);
            assert_eq!(
                jujutsu::read_op_heads(&app.ctx).unwrap(),
                before,
                "the scenario needs an update that leaves the op head where it was"
            );

            app.workspace_list.select_by_name("obs");
            let tui = press(Tui::new(app), KeyCode::Char(action));
            assert!(!matches!(tui.mode(), Mode::StaleAlert), "{action}");
            assert!(!tui.app().stale, "{action}");
        }
    }

    /// A refusal at create's pre-snapshot gate arrives as a bare chain, before
    /// any `CreateFailureReport` exists; its cause must reach the status line.
    /// The report renders its trigger's chain itself, so it must appear once.
    #[test]
    fn a_create_failure_status_keeps_the_whole_chain_once() {
        let chained =
            anyhow::anyhow!("Too many levels of symbolic links").context("reading /r/.jj");
        assert_eq!(
            create_failure_status(&chained, None),
            "create workspace: reading /r/.jj: Too many levels of symbolic links"
        );

        let report: anyhow::Error = commands::create_unwind::CreateFailureReport::new(
            anyhow::anyhow!("hook failed").context("pre-start"),
            commands::create_unwind::UnwindReport::default(),
            vec![],
            vec![],
        )
        .into();
        let status = create_failure_status(&report, Some("history not saved"));
        assert_eq!(status.matches("hook failed").count(), 1, "{status}");
        assert!(
            status.starts_with("create workspace: pre-start: hook failed"),
            "{status}"
        );
        assert!(status.ends_with("; history not saved"), "{status}");
    }

    /// `docs/tui.md`: `j`/`k` move in the workspace list as the arrows do.
    #[test]
    fn vim_keys_move_the_workspace_selection() {
        let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
        let mut app = app_over_env(
            &root,
            vec![ws_at("default", &root), ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.workspace_list.select_by_name("default");

        let tui = press(Tui::new(app), KeyCode::Char('j'));
        assert_eq!(selected_name(&tui), "obs");
        let tui = press(tui, KeyCode::Char('k'));
        assert_eq!(selected_name(&tui), "default");
    }

    #[test]
    fn the_default_workspace_probe_is_gated_on_attachment() {
        let (_tmp, repo_root, _) = linked_repo(0);
        let mut app = app_over(&repo_root, vec![ws_at("default", &repo_root)]);

        // Break the anchor's own repository entry. No `jj status` may be
        // spawned: it would run against a directory that is no longer provably
        // this repository's. The refusal comes from the command builder
        // inside `is_working_copy_stale`, which is why the probe can be called
        // unconditionally here.
        std::fs::remove_dir_all(repo_root.join(".jj").join("repo")).unwrap();
        // The poll's form: a refusal must not read as stale, which would
        // raise the alert.
        assert!(!app.probe_working_copy_stale(Origin::Session));

        assert!(!app.stale, "a refusal is not evidence the copy is fresh");
        assert_eq!(
            app.dialog_open_block,
            Some(DialogBlock::AttachmentUndetermined)
        );
        assert!(app.status.plain_text().contains("skipped"));
    }

    #[test]
    fn selecting_a_broken_row_shows_its_repair_guidance() {
        let (_tmp, repo_root, linked) = linked_repo(1);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        dangle(&linked[0]);

        app.reassess_workspaces();
        let shown = app.status.plain_text();
        assert!(shown.contains("obs"), "unexpected status: {shown}");
        assert!(
            shown.contains("names a path that does not exist"),
            "the diagnostic must be there: {shown}"
        );
        assert!(
            shown.contains("jj workspace update-stale"),
            "the reason-specific repair must be there: {shown}"
        );
        assert!(
            shown.contains("jj workspace forget"),
            "so must the fallback: {shown}"
        );

        // Shown once, not once per poll.
        app.reassess_workspaces();
        app.reassess_workspaces();
        assert_eq!(app.status.plain_text(), shown);
    }

    // -----------------------------------------------------------------------
    // Hostile text renders escaped on the status line
    // -----------------------------------------------------------------------

    /// Five control characters, raw and as `render_line` escapes them.
    ///
    /// `tests/workspace_link.rs` asserts the same five against the CLI
    /// advisory. Neither list may be dropped in favor of the other: the two
    /// surfaces compose their text independently.
    const HOSTILE_RAW: [char; 5] = ['\u{1b}', '\r', '\n', '\u{1f}', '\u{1e}'];
    const HOSTILE_ESCAPED: [&str; 5] = ["\\u{1b}", "\\u{d}", "\\u{a}", "\\u{1f}", "\\u{1e}"];

    /// A hostile name and a hostile pointer, each carrying all five controls.
    ///
    /// Each test uses exactly one of them and keeps the other half plain, so an
    /// escape seen on screen can only have come from the half under test. A
    /// name supplying every control byte would make the pointer-side
    /// assertions vacuous.
    const HOSTILE_NAME: &str = "od\u{1b}d\rn\u{1f}x\u{1e}y\nz";
    const HOSTILE_POINTER: &[u8] = b"\xff\xfe\x1b\r\n\x1e\x1f/gone";

    // Both tests below end at `assert_eq!(drawn, composed)` rather than at an
    // assertion that no raw control character reached a cell. That assertion
    // would be vacuous: ratatui filters zero-width graphemes on the way into
    // the buffer, so a raw `\u{1b}` never reaches a cell whether or not ji
    // escaped it, and the assertion passes against both builds.
    //
    // That filtering does *not* make the unescaped build safe. It drops the
    // ESC and leaves the residue: `a\u{1b}[2Jb` reaches the screen as
    // `a[2Jb`, so the user is shown a pointer that is not the one on disk, with
    // nothing to indicate bytes were removed, on a message whose job is to say
    // which pointer to fix. Equality against the composed text is the
    // assertion that catches this, and it is falsifiable in both directions: an
    // unescaped message loses bytes between model and screen, and a truncated
    // one loses the tail.

    /// Draw `app` and return each row of the terminal as a string.
    ///
    /// Rows rather than one flat string, because the two properties asserted
    /// below are both per-row: the status `Paragraph` has no `Wrap`, so one
    /// message occupies one row and is *truncated* at the pane edge rather than
    /// continued. Joining rows would manufacture adjacency the screen does not
    /// have, and would let a truncated advisory pass as a whole one.
    fn drawn_rows(app: &mut App, width: u16, height: u16) -> Vec<String> {
        drawn_rows_in(app, &Mode::List, width, height)
    }

    /// [`drawn_rows`] with `mode`'s dialog drawn over the panes.
    fn drawn_rows_in(app: &mut App, mode: &Mode, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame, mode)).unwrap();
        let buf = terminal.backend().buffer();
        buf.content()
            .chunks(buf.area.width as usize)
            .map(|row| row.iter().map(ratatui::buffer::Cell::symbol).collect())
            .collect()
    }

    /// The drawn status row (the one carrying the broken-workspace advisory),
    /// with its right padding removed.
    ///
    /// The terminal is sized from the composed message rather than fixed, since
    /// the status `Paragraph` has no `Wrap`: a narrower one would cut the
    /// escapes off the end, and every assertion about what the row does *not*
    /// contain would then pass for the wrong reason.
    fn drawn_advisory(app: &mut App) -> String {
        const ANCHOR: &str = "is not usable as a workspace of this repository";
        let width = u16::try_from(app.status.plain_text().chars().count() + 8).expect("fits u16");
        let rows = drawn_rows(app, width, 40);
        rows.into_iter()
            .find(|row| row.contains(ANCHOR))
            .map(|row| row.trim_end().to_string())
            .unwrap_or_else(|| panic!("no drawn row carries the advisory ({ANCHOR:?})"))
    }

    /// An operation's grouped warning, posted as effects post warnings, draws
    /// as its header, three paths, and a count of the rest. A row too wide for
    /// the terminal ends in `…`, the status area reserves exactly the drawn
    /// rows, and the copied text still holds every path.
    #[test]
    fn a_long_warning_draws_shortened_and_cut_and_copies_whole() {
        let mut app = app_with_revisions();
        let header = "finder alias: 27 files in knowingness have bookmark data but no alias \
                      flag; their copies in default were already stripped, so there was none \
                      to restore (see docs/xattrs.md):";
        let paths: Vec<String> = (1..=27).map(|n| format!("  dir/file{n:02}.md")).collect();
        let grouped = std::iter::once(header.to_string())
            .chain(paths.iter().cloned())
            .collect::<Vec<_>>()
            .join("\n");
        app.append_status_shortened(grouped, StatusLevel::Warning);
        app.append_status_shortened(
            "could not create bookmark 'x': refused".to_string(),
            StatusLevel::Warning,
        );

        let rows = drawn_rows(&mut app, 80, 30);
        let status: Vec<&str> = rows[rows.len() - 6..]
            .iter()
            .map(|r| r.trim_end())
            .collect();
        assert!(
            status[0].starts_with("finder alias: 27 files in knowingness")
                && status[0].ends_with('…')
                && status[0].chars().count() == 80,
            "the header is cut at the edge, with the cut shown: {status:#?}"
        );
        assert_eq!(
            status[1..],
            [
                "  dir/file01.md",
                "  dir/file02.md",
                "  dir/file03.md",
                "  ...and 24 more (p copies all)",
                "could not create bookmark 'x': refused",
            ]
        );
        assert_eq!(app.status.len(), 6);
        assert!(
            rows[rows.len() - 7].contains('╰'),
            "the panes end directly above the six status rows: {rows:#?}"
        );
        assert_eq!(app.status.marker_level(), Some(StatusLevel::Warning));

        let copied = app.status.plain_text();
        assert!(copied.contains(header), "{copied}");
        for path in &paths {
            assert!(
                copied.contains(path.as_str()),
                "{path} not copied: {copied}"
            );
        }

        app.append_status("post-operation error".to_string(), StatusLevel::Error);
        assert_eq!(app.status.marker_level(), Some(StatusLevel::Error));
    }

    #[test]
    fn workspace_list_description_columns_show_escaped_first_lines_and_empty_placeholder() {
        let (_tmp, repo_root, linked) = linked_repo(2);
        let mut described = ws_at("described", &linked[0]);
        described.description = "title\x1e\x1f\\path\n\nbody\n".to_string();
        let undescribed = ws_at("scratch", &linked[1]);
        let mut app = app_over(&repo_root, vec![described, undescribed]);

        let rows = drawn_rows(&mut app, 400, 40);
        let described_row = rows.iter().find(|row| row.contains("+ described")).unwrap();
        let described_row = described_row.split('│').nth(1).unwrap().trim_end();
        assert!(
            described_row.ends_with(r"title\u{1e}\u{1f}\\path"),
            "only the escaped first line belongs in the column: {described_row:?}"
        );
        let undescribed_row = rows.iter().find(|row| row.contains("+ scratch")).unwrap();
        let undescribed_row = undescribed_row.split('│').nth(1).unwrap().trim_end();
        assert!(
            undescribed_row.ends_with("(no description)"),
            "an undescribed workspace needs the placeholder: {undescribed_row:?}"
        );
    }

    /// The workspace list pane escapes what it shows, like the status line.
    ///
    /// A separate surface with its own composition: the name, the bookmarks,
    /// the description and the file paths. Unescaped text is not a repaint
    /// risk (ratatui filters zero-width graphemes into the buffer), but the
    /// failure is *silent*: a control byte disappears with its own evidence, so
    /// a workspace named `a\u{7}b` draws as `ab` and cannot be told from one
    /// really named `ab`. `render_line` keeps that mapping injective on the
    /// surface the user reads on every frame.
    #[test]
    fn the_workspace_list_pane_escapes_what_it_draws() {
        let (_tmp, repo_root, linked) = linked_repo(1);
        let mut ws = ws_at(HOSTILE_NAME, &linked[0]);
        // Each line carries its own control byte, and the row column shows only
        // the *first* line while the panel shows both. That keeps the two
        // assertions independent: without it each surface's escaping
        // satisfies the other's assertion and neither is actually tested.
        ws.description = "rowline\u{1b}[2J one\npanelonly\u{7} two".to_string();
        ws.bookmarks_at_head = vec![("bm\u{7}x".to_string(), String::new())];
        let mut app = app_over(&repo_root, vec![ws]);

        let rows = drawn_rows(&mut app, 400, 40);
        // The list row is the one carrying the workspace name; the panel rows
        // are everything else. Asserting per row rather than over the whole
        // screen attributes each escape to the surface that produced it.
        let list_row = rows
            .iter()
            .find(|r| r.contains("od\\u{1b}d"))
            .unwrap_or_else(|| panic!("no list row carries the escaped name: {rows:?}"));
        assert!(
            list_row.contains("bm\\u{7}x"),
            "a bookmark must be escaped on the list row: {list_row:?}"
        );
        assert!(
            list_row.contains("rowline\\u{1b}[2J one"),
            "so must the row's description column: {list_row:?}"
        );

        // Panel-only, because the row column shows the first line alone.
        assert!(
            rows.iter().any(|r| r.contains("panelonly\\u{7} two")),
            "the description panel must escape every line, not only the first: {rows:?}"
        );
        // And the real newline between the two must survive, or the panel has
        // been collapsed into one escaped run.
        assert!(
            rows.iter().any(|r| r.contains("rowline\\u{1b}[2J one"))
                && rows.iter().any(|r| r.contains("panelonly")),
            "the description's own line break must not be escaped away: {rows:?}"
        );

        // Per row, not over a joined screen: a join supplies its own newlines,
        // which would fail a `\n` assertion for the test's reason not the pane's.
        for row in &rows {
            for raw in HOSTILE_RAW {
                assert!(
                    !row.contains(raw),
                    "no raw {raw:?} may reach the pane: {row:?}"
                );
            }
        }
    }

    /// The name half. The stored pointer is the plain [`DANGLED_POINTER`] and
    /// the root is a `TempDir` path, so every escape below came from the name.
    #[test]
    fn a_hostile_workspace_name_is_escaped_on_the_status_line() {
        let (_tmp, repo_root, linked) = linked_repo(1);
        let mut app = app_over(&repo_root, vec![ws_at(HOSTILE_NAME, &linked[0])]);
        dangle(&linked[0]);
        assert!(
            !String::from_utf8_lossy(DANGLED_POINTER).contains(HOSTILE_RAW),
            "the pointer must contribute no control bytes, or this proves nothing"
        );
        assert!(
            !linked[0].to_string_lossy().contains(HOSTILE_RAW),
            "nor may the root, or this proves nothing"
        );

        app.reassess_workspaces();
        let composed = app.status.plain_text();
        let drawn = drawn_advisory(&mut app);

        for (raw, escaped) in HOSTILE_RAW.iter().zip(HOSTILE_ESCAPED) {
            assert!(
                !composed.contains(*raw),
                "the status line must not carry a raw {raw:?}: {composed:?}"
            );
            assert!(
                composed.contains(escaped),
                "the name's {escaped} must be escaped in the status line: {composed:?}"
            );
            assert!(
                drawn.contains(escaped),
                "the name's {escaped} must reach the drawn row escaped: {drawn:?}"
            );
        }
        assert_eq!(drawn, composed, "the advisory must reach the screen intact");
    }

    /// The pointer half. The workspace is named `ptr` and its root is a
    /// `TempDir` path, so every escape below came from the stored pointer. The
    /// pointer reaches the screen through `render_bytes` rather than the name's
    /// `render_line`, so covering one proves nothing about the other.
    #[test]
    fn a_hostile_stored_pointer_is_escaped_on_the_status_line() {
        let (_tmp, repo_root, linked) = linked_repo(1);
        let mut app = app_over(&repo_root, vec![ws_at("ptr", &linked[0])]);
        dangle_with(&linked[0], HOSTILE_POINTER);
        assert!(
            !linked[0].to_string_lossy().contains(HOSTILE_RAW),
            "the root must contribute no control bytes, or this proves nothing"
        );

        app.reassess_workspaces();
        let composed = app.status.plain_text();
        let drawn = drawn_advisory(&mut app);

        for (raw, escaped) in HOSTILE_RAW.iter().zip(HOSTILE_ESCAPED) {
            assert!(
                !composed.contains(*raw),
                "the status line must not carry a raw {raw:?}: {composed:?}"
            );
            assert!(
                composed.contains(escaped),
                "the pointer's {escaped} must be escaped in the status line: {composed:?}"
            );
            assert!(
                drawn.contains(escaped),
                "the pointer's {escaped} must reach the drawn row escaped: {drawn:?}"
            );
        }
        // The bytes that are not text at all. `to_string_lossy` would collapse
        // both to one U+FFFD, telling the user to fix a pointer while refusing
        // to show it, and making two different broken pointers identical.
        for escaped in ["\\xff", "\\xfe"] {
            assert!(
                composed.contains(escaped),
                "the pointer's {escaped} must be escaped in the status line: {composed:?}"
            );
            assert!(
                drawn.contains(escaped),
                "the pointer's {escaped} must reach the drawn row escaped: {drawn:?}"
            );
        }
        assert!(
            !composed.contains('\u{fffd}'),
            "invalid bytes must be escaped, not replaced: {composed:?}"
        );
        assert_eq!(drawn, composed, "the advisory must reach the screen intact");
    }

    /// A real jj repository with the named linked workspaces.
    ///
    /// Heavier than [`linked_repo`], and used only where the thing under test
    /// needs a real registry (a fresh `list_workspace_entries`, or `refresh`'s
    /// own rebuild), which no filesystem-only fixture can stand in for.
    ///
    /// Returns the [`TestEnv`] rather than a `TempDir`, and callers must hold
    /// it: it carries the isolation *and* the allocation sentinel, both of which
    /// have to outlive the workload rather than the constructor.
    fn jj_repo_with_workspaces(names: &[&str]) -> (TestEnv, PathBuf, Vec<PathBuf>) {
        let env = TestEnv::new();
        let root = env.path().join("repo").join("main");
        std::fs::create_dir_all(&root).unwrap();
        // Identity rides JJ_USER/JJ_EMAIL in the recipe, so it binds when this
        // commit is created rather than after the fact. Unlike
        // `config set --repo`, it allocates nothing outside the repository.
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["describe", "--message", "base revision"]);

        let linked = names
            .iter()
            .map(|name| {
                let ws = env.path().join(name);
                env.jj(
                    &root,
                    &[
                        "workspace",
                        "add",
                        "--revision",
                        "@-",
                        &ws.to_string_lossy(),
                        "--name",
                        name,
                        "--message",
                        "start",
                    ],
                );
                // Canonical, because that is the spelling the *registry* reports
                // back: `TempDir` hands out `/var/…` and jj answers
                // `/private/var/…`. A test comparing the two would be testing
                // macOS, not ji.
                std::fs::canonicalize(&ws).unwrap()
            })
            .collect();
        let root = std::fs::canonicalize(&root).unwrap();
        (env, root, linked)
    }

    fn startup_fixture() -> (TestEnv, workspace_link::RepoContext, PathBuf) {
        let (env, root, _) = jj_repo_with_workspaces(&[]);
        let other = env.path().join("repo-b");
        std::fs::create_dir_all(&other).unwrap();
        env.jj(&other, &["git", "init", "--no-colocate"]);
        let ctx = workspace_link::RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        (env, ctx, other)
    }

    #[test]
    fn startup_refuses_a_root_replaced_before_its_reads() {
        let (env, ctx, other) = startup_fixture();
        std::fs::rename(ctx.root(), env.path().join("repo-a-retained")).unwrap();
        std::fs::rename(other, ctx.root()).unwrap();

        let result = prepare_startup(&ctx);
        for path in [".ji", ".ji/subprocess.log", ".config/ji.toml"] {
            assert!(
                !ctx.root().join(path).exists(),
                "created {path} in B's tree"
            );
        }
        let err = result.err().expect("startup must refuse repository B");
        assert_eq!(
            format!("{err:#}"),
            format!(
                "repository identity changed: the repository directory {} \
                 belongs to a different repository",
                approvals::render_path(&ctx.root().join(".jj/repo")),
            ),
            "startup's first repo-root read must refuse through ensure_current"
        );
    }

    #[test]
    fn startup_ji_creation_re_proves_after_all_reads() {
        let (env, mut ctx, other) = startup_fixture();
        let root = ctx.root().to_path_buf();
        let retained = env.path().join("repo-a-retained");
        let old_root = retained.clone();
        ctx.set_phase_hook(move |n| {
            // In this one-workspace, absent-config/history fixture: three
            // workspace-list queries (the rich list, the default workspace's
            // history, its timestamp) plus the timestamp pre-check, two config
            // proofs, two graph passes, the graph's mapping cross-check, then
            // history's two (the root and the absent `.ji`). Creation's first
            // proof is 11.
            // No startup read remains after that boundary.
            if n == 11 {
                assert!(!root.join(".ji").exists());
                std::fs::rename(&root, &old_root).unwrap();
                std::fs::rename(&other, &root).unwrap();
            }
        });

        let result = prepare_startup(&ctx);
        assert!(
            retained.is_dir(),
            "replacement must reach the creation boundary"
        );
        for path in [".ji", ".ji/subprocess.log", ".config/ji.toml"] {
            assert!(
                !ctx.root().join(path).exists(),
                "created {path} in B's tree"
            );
        }
        let err = result.err().expect(".ji creation must refuse repository B");
        assert!(
            crate::workspace_link::is_identity_refusal(&err),
            "must be ensure_ji_dir's own refusal, not an earlier read: {err:#}"
        );
        assert_eq!(ctx.proofs_taken(), 12, "creation's first proof refuses");
        assert_eq!(
            format!("{err}"),
            "the directory is no longer this repository's",
            "ensure_ji_dir must supply the refusal's outer context"
        );
    }

    #[test]
    fn startup_prepares_ji_in_an_intact_repository() {
        let (_env, ctx, _other) = startup_fixture();
        let startup = prepare_startup(&ctx).unwrap();
        assert!(ctx.root().join(".ji").is_dir());
        assert_eq!(startup.workspaces.len(), 1);
        assert!(startup.workspaces[0].is_current);
    }

    #[test]
    fn startup_refuses_a_symlinked_ji_dir() {
        let (env, ctx, _other) = startup_fixture();
        let outside = env.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, ctx.root().join(".ji")).unwrap();

        let result = prepare_startup(&ctx);
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "startup wrote through the link"
        );
        let error = format!("{:#}", result.err().expect("startup must refuse the link"));
        assert!(
            error.contains(".ji") && error.contains("replace it with a directory"),
            "{error}"
        );
    }

    fn renamed_parent_fixture() -> (TestEnv, workspace_link::RepoContext, PathBuf) {
        let env = TestEnv::new();
        let root = env.path().join("r/repo");
        let parent = env.path().join("w side");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir(&parent).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        let recorded = parent.join("ws");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                recorded.to_str().unwrap(),
                "--name",
                "ws",
            ],
        );
        let moved_parent = env.path().join("w side 2");
        std::fs::rename(&parent, &moved_parent).unwrap();
        std::os::unix::fs::symlink(&moved_parent, &parent).unwrap();
        let moved = moved_parent.join("ws");
        let ctx = workspace_link::RepoContext::discover_from_with_env(
            &moved,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let entries = jujutsu::list_workspace_entries(&ctx).unwrap();
        assert_eq!(
            entries.iter().find(|e| e.name == "ws").unwrap().path,
            recorded
        );
        (env, ctx, recorded)
    }

    #[test]
    fn the_current_workspace_is_found_through_a_symlink_added_after_registration() {
        let (_env, ctx, _) = renamed_parent_fixture();
        let startup = prepare_startup(&ctx).unwrap();
        assert!(
            startup
                .workspaces
                .iter()
                .any(|ws| ws.name == "ws" && ws.is_current)
        );
        let mut app = app_over_env(ctx.root(), startup.workspaces, ctx.env().clone());
        app.ctx = ctx;
        app.refresh();
        assert!(
            app.workspace_list
                .workspaces()
                .iter()
                .any(|ws| ws.name == "ws" && ws.is_current)
        );
    }

    /// Closing `name` at `path` with `detach`, as the close dialog queues it.
    fn detach_effect(
        ctx: &workspace_link::RepoContext,
        name: &str,
        path: &Path,
        delete_files: bool,
    ) -> PendingHandoff {
        PendingHandoff::Close {
            params: commands::close::CloseParamsOwned {
                source_name: name.into(),
                source_path: path.to_path_buf(),
                target_name: "default".into(),
                target_path: ctx.root().to_path_buf(),
                target_change_id: String::new(),
                method: commands::types::CloseMethod::Detach,
                delete_files,
                bookmark_action: commands::types::BookmarkAction::NoAction,
                bookmarks: vec![],
                revisions: vec![],
                workspace_path_template: String::new(),
                repo_name: "repo".into(),
                author: None,
                preserve_finder_xattrs: false,
            },
            info: commands::detect_sync_mode(ctx, name, "default").unwrap(),
            label: format!("close {name}"),
        }
    }

    fn close_renamed_current(delete: Option<KeyCode>) {
        let (_env, ctx, recorded) = renamed_parent_fixture();
        let workspaces = jujutsu::list_workspaces(&ctx).unwrap();
        let mut app = app_over_env(ctx.root(), workspaces, ctx.env().clone());
        app.close_cd = CloseCdDirs {
            origin: workspace_link::RetainedDir::capture(ctx.current_workspace_root()).unwrap(),
            safety: ctx.retained_root(),
        };
        app.ctx = ctx;
        let effect = detach_effect(&app.ctx, "ws", &recorded, delete.is_some());
        let next = run_effect(&mut app, effect);
        let tui = match delete {
            Some(code) => {
                let Some(prompt @ Mode::ConfirmRemoveFiles(_)) = next else {
                    panic!("a close that leaves files asks about them");
                };
                press(Tui::starting_in(app, prompt), code)
            }
            None => Tui::starting_in(app, next.unwrap_or(Mode::List)),
        };
        assert!(
            matches!(tui.app().action, Some(Action::CloseCd { .. })),
            "closing the current workspace must request the follow-up cd"
        );
        if delete == Some(KeyCode::Char('y')) {
            assert!(
                tui.pending().is_none() && tui.job_active(),
                "`y` runs the guarded removal as a job"
            );
            assert!(
                matches!(
                    tui.mode(),
                    Mode::Working {
                        label: "Removing workspace files",
                        ..
                    }
                ),
                "behind its working overlay"
            );
        } else {
            assert!(tui.pending().is_none(), "keeping the files queues nothing");
        }
    }

    #[test]
    fn closing_the_current_workspace_is_recognised_by_identity_without_deletion() {
        close_renamed_current(None);
    }

    #[test]
    fn closing_the_current_workspace_is_recognised_by_identity_when_deletion_is_confirmed() {
        close_renamed_current(Some(KeyCode::Char('y')));
    }

    #[test]
    fn closing_the_current_workspace_is_recognised_by_identity_when_deletion_is_cancelled() {
        close_renamed_current(Some(KeyCode::Esc));
    }

    /// A session over a repository with workspace `obs`, and `obs`'s directory.
    fn close_obs_fixture() -> (TestEnv, App, PathBuf) {
        let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
        let jj_env = jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf());
        let mut app = app_over_env(&root, vec![], jj_env);
        app.refresh();
        (env, app, linked[0].clone())
    }

    /// A workspace named `kid` inside `outer`.
    fn nest_kid(env: &TestEnv, app: &App, outer: &Path) -> PathBuf {
        let kid = outer.join("kid");
        env.jj(
            app.ctx.root(),
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                kid.to_str().unwrap(),
            ],
        );
        kid
    }

    #[track_caller]
    fn assert_error_names(app: &App, kid: &Path) {
        let text = app.status.plain_text();
        assert_eq!(
            app.status.marker_level(),
            Some(StatusLevel::Error),
            "{text}"
        );
        assert!(
            text.contains(&format!("kid at {}", kid.display())),
            "{text}"
        );
    }

    #[test]
    fn the_tui_close_refuses_before_forgetting_when_a_workspace_is_nested() {
        let (env, mut app, obs) = close_obs_fixture();
        let kid = nest_kid(&env, &app, &obs);

        let effect = detach_effect(&app.ctx, "obs", &obs, true);
        let next = run_effect(&mut app, effect);

        assert!(
            !matches!(next, Some(Mode::ConfirmRemoveFiles(_))),
            "a refused close asks about no files"
        );
        assert_error_names(&app, &kid);
        let names: Vec<_> = jujutsu::list_workspace_entries(&app.ctx)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, ["default", "kid", "obs"]);
        assert!(obs.is_dir() && kid.is_dir());
    }

    /// The original checkout can be closed once a linked workspace has the name
    /// `default`, and the dialog deletes files by default.
    #[test]
    fn the_tui_close_never_deletes_the_repository() {
        let (env, root, _) = jj_repo_with_workspaces(&[]);
        env.jj(&root, &["workspace", "rename", "main"]);
        let linked = env.path().join("linked");
        let add = [
            "workspace",
            "add",
            "--name",
            "default",
            linked.to_str().unwrap(),
        ];
        env.jj(&root, &add);
        let jj_env = jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf());
        let mut app = app_over_env(&linked, vec![], jj_env);
        app.refresh();

        let effect = detach_effect(&app.ctx, "main", &root, true);
        let next = run_effect(&mut app, effect);

        assert!(!matches!(next, Some(Mode::ConfirmRemoveFiles(_))));
        let text = app.status.plain_text();
        assert_eq!(
            app.status.marker_level(),
            Some(StatusLevel::Error),
            "{text}"
        );
        assert!(text.contains("it contains this repository"), "{text}");
        let entries = jujutsu::list_workspace_entries(&app.ctx).unwrap();
        assert!(entries.iter().any(|entry| entry.name == "main"));
    }

    fn short_close_dialog() -> (TestEnv, App, CloseDialog) {
        let (env, mut app, obs) = close_obs_fixture();
        env.jj(&obs, &["new", "default@", "--message", "first"]);
        std::fs::write(obs.join("f"), "work").unwrap();
        env.jj(&obs, &["new", "--message", "second"]);
        app.refresh();
        let revisions = app.abandonable_revisions("obs");
        assert_eq!(revisions.len(), 2);
        let mut dialog = CloseDialog::new(
            "obs".into(),
            obs,
            revisions.clone(),
            revisions,
            DialogIntent::Close,
            app.build_target_list("obs"),
            0,
            app.ctx.clone(),
            vec!["mark".into(), "other".into()],
            String::new(),
            "repo".into(),
        );
        dialog.jump_to(Operation::Abandon);
        assert_eq!(dialog.all_operations().len(), 6);
        (env, app, dialog)
    }

    fn short_close_pane(app: &mut App, mode: &Mode) -> String {
        drawn_rows_in(app, mode, 80, 24)
            .iter()
            .map(|r| r.chars().take(40).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_short_close_pane_counts_hidden_bookmarks() {
        let (_env, mut app, mut dialog) = short_close_dialog();
        dialog.bookmarks = (1..=9).map(|i| format!("mark-{i}")).collect();
        dialog.cycle_bookmark_action();
        dialog.cycle_bookmark_action();
        let pane = short_close_pane(&mut app, &Mode::Close(dialog));
        assert!(pane.contains("bookmarks [delete]"), "{pane}");
        let names = pane.matches("mark-").count();
        assert!(names > 0 && names < 9, "{pane}");
        let after_toggle = pane.split_once("bookmarks [delete]").unwrap().1;
        assert!(
            after_toggle.contains(&format!("... and {} more", 9 - names)),
            "{pane}"
        );
        assert!(
            pane.contains("delete files [on]") && pane.contains("cancel"),
            "{pane}"
        );
    }

    #[test]
    fn a_short_close_pane_keeps_every_operation_toggle_and_footer() {
        let (_env, mut app, mut dialog) = short_close_dialog();
        let other = dialog.bookmarks.pop().unwrap();
        let mode = Mode::Close(dialog);
        let pane = short_close_pane(&mut app, &mode);
        assert!(pane.contains("first") && pane.contains("second"), "{pane}");
        let Mode::Close(mut dialog) = mode else {
            unreachable!()
        };
        dialog.bookmarks.push(other);
        dialog
            .abandon_revisions
            .resize(30, dialog.abandon_revisions[1].clone());
        dialog.revisions.clone_from(&dialog.abandon_revisions);
        let mode = Mode::Close(dialog);
        let pane = short_close_pane(&mut app, &mode);
        for label in [
            "target: default",
            "adaptive",
            "fast forward",
            "merge",
            "squash",
            "detach",
            ">    abandon",
            "bookmarks [no action]",
            "delete files [on]",
            "y/Enter",
            "accept",
            "copy",
            "cancel",
            "second",
            "... and 24 more",
        ] {
            assert!(pane.contains(label), "{label:?} missing:\n{pane}");
        }
        assert!(
            !pane.contains("$ jj") && !pane.contains("INITIAL"),
            "{pane}"
        );
        let medium = drawn_rows_in(&mut app, &mode, 80, 30).join("\n");
        assert!(
            medium.contains("$ jj abandon") && !medium.contains("INITIAL"),
            "{medium}"
        );
        let tall = drawn_rows_in(&mut app, &mode, 80, 48).join("\n");
        assert!(
            tall.contains("$ jj abandon") && tall.contains("INITIAL"),
            "{tall}"
        );
    }

    #[test]
    fn remove_prompts_identify_long_sibling_paths_and_workspace_names() {
        let (env, mut app, _) = close_obs_fixture();
        let parent = env
            .path()
            .join("long-parent-directory-for-two-nested-workspaces/.ji/workspaces");
        std::fs::create_dir_all(&parent).unwrap();
        for (name, leaf) in [("first", "repo.left"), ("second", "repo.right")] {
            let path = parent.join(leaf);
            env.jj(
                app.ctx.root(),
                &["workspace", "add", "--name", name, path.to_str().unwrap()],
            );
            let path = std::fs::canonicalize(path).unwrap();
            let effect = detach_effect(&app.ctx, name, &path, true);
            let Some(prompt @ Mode::ConfirmRemoveFiles(_)) = run_effect(&mut app, effect) else {
                panic!("expected a deletion prompt: {}", app.status.plain_text());
            };
            let rows = drawn_rows_in(&mut app, &prompt, 80, 24);
            assert!(rows.iter().any(|r| r.contains(name)), "{rows:#?}");
            assert!(
                rows.iter()
                    .any(|r| r.contains('…') && r.contains(&format!("/.ji/workspaces/{leaf}"))),
                "{rows:#?}"
            );
        }
    }

    #[test]
    fn a_workspace_nested_during_the_delete_prompt_keeps_the_files() {
        let (env, mut app, obs) = close_obs_fixture();
        let effect = detach_effect(&app.ctx, "obs", &obs, true);
        let Some(prompt @ Mode::ConfirmRemoveFiles(_)) = run_effect(&mut app, effect) else {
            panic!("a close that leaves files asks about them");
        };
        std::fs::write(obs.join("notes.txt"), "notes\n").unwrap();
        let kid = nest_kid(&env, &app, &obs);

        let mut tui = await_job(press(Tui::starting_in(app, prompt), KeyCode::Char('y')));

        assert_error_names(tui.app(), &kid);
        let rows = screen_rows(&mut tui, 80, 24);
        assert!(
            rows.iter()
                .any(|r| r.contains("workspace was closed, but its directory was not removed")),
            "{rows:#?}"
        );
        assert!(
            tui.app()
                .status
                .plain_text()
                .ends_with(&obs.display().to_string())
        );
        assert!(obs.join("notes.txt").is_file() && kid.is_dir());
    }

    /// A stale workspace (`default` or `obs`) and the update effect a user's
    /// confirmation would queue for it. Nothing is queued; the default
    /// fixture is marked stale, as the alert that offers the update requires.
    fn stale_update_fixture(default: bool, dirty: bool) -> (TestEnv, App, PathBuf, PendingHandoff) {
        let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
        let (target, editor, name) = if default {
            (&root, &linked[0], "default")
        } else {
            (&linked[0], &root, "obs")
        };
        std::fs::write(target.join("f"), "v1\n").unwrap();
        env.jj(target, &["status"]);
        std::fs::write(editor.join("f"), "v2\n").unwrap();
        env.jj(editor, &["status"]);
        env.jj(
            editor,
            &["restore", "--from", "@", "--into", &format!("{name}@"), "f"],
        );
        if dirty {
            std::fs::write(target.join("f"), "my unsnapshotted edit\n").unwrap();
            std::fs::write(target.join("newfile"), "untracked contents\n").unwrap();
        }
        let mut app = app_over_env(
            &root,
            vec![ws_at("default", &root), ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        let ws = app
            .ctx
            .assess_workspace(name, jujutsu::WorkspaceRoot::Resolved(target))
            .unwrap()
            .unwrap();
        let effect = if default {
            app.stale = true;
            PendingHandoff::UpdateStaleSequence
        } else {
            PendingHandoff::UpdateWorkspaceStale { ws }
        };
        let target = target.clone();
        (env, app, target, effect)
    }

    /// A Sync, Close or Transfer dialog for the stale `obs`, in the mode that
    /// shows it.
    fn stale_refusal_dialog(sync: bool, transfer: bool) -> (TestEnv, App, Mode) {
        let (env, app, source, _) = stale_update_fixture(false, false);
        std::fs::create_dir_all(app.ctx.root().join(".ji")).unwrap();
        let targets = app.build_target_list("obs");
        let mode = if sync {
            Mode::Sync(SyncDialog::new(
                "obs".into(),
                source,
                targets,
                0,
                app.ctx.clone(),
                String::new(),
                "repo".into(),
            ))
        } else {
            Mode::Close(CloseDialog::new(
                "obs".into(),
                source,
                vec![],
                vec![],
                if transfer {
                    DialogIntent::Transfer
                } else {
                    DialogIntent::Close
                },
                targets,
                0,
                app.ctx.clone(),
                vec![],
                String::new(),
                "repo".into(),
            ))
        };
        (env, app, mode)
    }

    fn assert_stale_repair_rows(app: &mut App, mode: &Mode) {
        for width in [80, 120] {
            let rows = drawn_rows_in(app, mode, width, 24);
            assert!(
                rows.iter()
                    .any(|row| row.contains("workspace obs is stale")),
                "missing diagnosis at {width}: {rows:#?}"
            );
            let repair = rows
                .iter()
                .find(|row| row.contains("run `jj workspace update-stale`"));
            assert!(
                repair.is_some(),
                "repair command must be visible from its start at {width}: {rows:#?}"
            );
        }
    }

    #[test]
    fn stale_refusal_dialogs_show_the_repair_at_80_and_120_columns() {
        for (sync, transfer) in [(true, false), (false, false), (false, true)] {
            let (_env, mut app, mut mode) = stale_refusal_dialog(sync, transfer);
            let op = if transfer {
                Operation::Merge
            } else {
                Operation::MergeClose
            };
            let settings = app.run_settings();
            let gate = match &mut mode {
                Mode::Sync(dialog) => gate_sync(&app.ctx, dialog, &settings),
                Mode::Close(dialog) => gate_close(&app.ctx, dialog, op, &settings),
                _ => unreachable!("the fixture opens Sync or Close"),
            };
            assert!(
                matches!(gate, Gate::Refuse { .. }),
                "the stale snapshot must refuse execution"
            );
            assert_stale_repair_rows(&mut app, &mode);
        }
    }

    /// The freshness gate of a Sync, Close or Transfer confirmation runs in
    /// its job: the key returns behind the overlay, a key typed meanwhile is
    /// drained, and the dialog comes back with the refusal drawn in it.
    #[test]
    fn a_freshness_gate_runs_in_its_job() {
        for (sync, transfer) in [(true, false), (false, false), (false, true)] {
            let (_env, app, mode) = stale_refusal_dialog(sync, transfer);
            let release = hold_next_job();
            let tui = press(Tui::starting_in(app, mode), KeyCode::Enter);
            assert!(
                running(&tui).is_some(),
                "{sync} {transfer}: the gate waits for the job"
            );
            drop(release);
            let mut events = ScriptedEvents([Event::Key(key(KeyCode::Char('y')))].into());
            let mut tui = tui;
            while tui.job_active() {
                let (next, poll) = tui.poll_worker(&mut events);
                tui = next;
                poll.unwrap();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(
                events.0.is_empty(),
                "{sync} {transfer}: the queued `y` is drained"
            );
            assert!(
                matches!(tui.mode(), Mode::Sync(_) | Mode::Close(_)),
                "{sync} {transfer}: the dialog comes back"
            );
            let rows = screen_rows(&mut tui, 120, 24);
            assert!(
                rows.iter()
                    .any(|row| row.contains("workspace obs is stale")),
                "{sync} {transfer}: the refusal is drawn in the dialog: {rows:#?}"
            );
        }
    }

    /// The repository moves while a Close confirmation's job is held before
    /// its gate: the job stops with the dialog refreshed in place and its
    /// notice, nothing runs, and only a fresh confirm proceeds.
    #[test]
    fn a_close_whose_repository_moved_before_its_gate_comes_back_refreshed() {
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.refresh();
        let source = linked[0].clone();
        let targets = app.build_target_list("obs");
        let dialog = CloseDialog::new(
            "obs".into(),
            source,
            vec![],
            vec![],
            DialogIntent::Close,
            targets,
            0,
            app.ctx.clone(),
            vec![],
            String::new(),
            "repo".into(),
        );
        assert!(
            dialog.selected_op().is_some(),
            "the fixture offers an operation"
        );
        let release = hold_next_job();
        let tui = press(Tui::starting_in(app, Mode::Close(dialog)), KeyCode::Enter);
        assert_eq!(running(&tui), Some("Closing workspace"));
        env.jj(&repo_root, &["describe", "--message", "moved meanwhile"]);
        drop(release);
        let mut tui = await_job(tui);
        let Mode::Close(dialog) = tui.mode() else {
            panic!("the refreshed dialog comes back");
        };
        assert!(
            dialog
                .notice
                .iter()
                .any(|n| n.contains("repo state changed")),
            "{:?}",
            dialog.notice
        );
        assert!(
            registered_workspaces(&env, &repo_root).contains(&"obs".to_string()),
            "nothing ran"
        );
        let rows = screen_rows(&mut tui, 120, 30);
        assert!(
            rows.iter().any(|row| row.contains("repo state changed")),
            "{rows:#?}"
        );
    }

    /// Another workspace starts using some of the source's revisions while
    /// the dialog is open. The refreshed Abandon preview excludes those
    /// revisions and passes exactly what it shows to the close command.
    #[test]
    fn a_stale_refresh_recomputes_the_abandon_list() {
        let (env, root, linked) = jj_repo_with_workspaces(&["obs", "other"]);
        env.jj(&linked[0], &["new", "--message", "second"]);
        let mut app = app_over_env(
            &root,
            vec![ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.refresh();
        let revisions = |app: &App| {
            let listed = app.workspace_list.workspaces();
            listed
                .iter()
                .find(|ws| ws.name == "obs")
                .unwrap()
                .revisions
                .clone()
        };
        let mut dialog = CloseDialog::new(
            "obs".into(),
            linked[0].clone(),
            revisions(&app),
            app.abandonable_revisions("obs"),
            DialogIntent::Close,
            app.build_target_list("obs"),
            0,
            app.ctx.clone(),
            vec![],
            String::new(),
            "repo".into(),
        );
        let descriptions = |revisions: &[jujutsu::RevisionInfo]| -> Vec<String> {
            revisions.iter().map(|r| r.description.clone()).collect()
        };
        assert_eq!(
            descriptions(&dialog.abandon_revisions),
            ["second", "start"],
            "setup"
        );

        env.jj(&linked[1], &["new", "obs@-"]);
        app.stale_refresh_close_dialog(&mut dialog, Operation::Abandon);

        assert_eq!(dialog.selected_op(), Some(Operation::Abandon));
        assert_eq!(descriptions(&dialog.revisions), ["second", "start"]);
        assert_eq!(descriptions(&dialog.abandon_revisions), ["second"]);
        let Ok(PendingHandoff::Close { params, .. }) = close_effect(
            &app.ctx,
            &dialog,
            Operation::Abandon,
            &app.run_settings(),
            String::new(),
        ) else {
            panic!("the dialog runs a close");
        };
        assert_eq!(descriptions(&params.revisions), ["second"]);
    }

    /// The poll's stale observation never preempts what is on screen: the
    /// alert is due, and raised once the list is.
    #[test]
    fn a_stale_observation_waits_for_the_list() {
        let (_env, mut app, _target, _) = stale_update_fixture(true, false);
        app.stale = false;
        let prompt = Mode::OpRestore(SelectedOperation {
            id: op_head_id('a'),
            description: "an operation".to_string(),
        });
        let tui = Tui::starting_in(app, prompt).tick(Tick::OpHeadsMoved);
        assert!(
            matches!(tui.mode(), Mode::OpRestore(_)),
            "the open prompt stays"
        );
        assert!(tui.app().stale && tui.app().stale_alert_due);
        let tui = press(tui, KeyCode::Esc);
        assert!(
            matches!(tui.mode(), Mode::StaleAlert),
            "raised from the list"
        );
        assert!(!tui.app().stale_alert_due);
    }

    /// A repository mutation confirmed while `default` is stale shows the
    /// alert instead of running.
    #[test]
    fn a_gated_confirmation_while_stale_shows_the_alert() {
        let (_env, mut app, mode) = stale_refusal_dialog(true, false);
        app.stale = true;
        let tui = press(Tui::starting_in(app, mode), KeyCode::Enter);
        assert!(matches!(tui.mode(), Mode::StaleAlert));
        assert!(!tui.job_active(), "nothing runs");
        assert!(
            !tui.app().status.plain_text().contains("was not run"),
            "stopped at the confirmation, not when its effect was about to start"
        );
    }

    /// A typed refusal for `default` is recorded before the completion's
    /// refresh, so it holds even when that refresh stops before its probes;
    /// the refusal's text follows the refresh's own error.
    #[test]
    fn a_stale_default_refusal_is_recorded_when_the_refresh_cannot_probe() {
        let (_tmp, repo_root, linked) = linked_repo(1);
        with_one_op_head(&repo_root);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        let saved = make_op_head_unreadable(&repo_root);
        let next = effect::apply(
            &mut app,
            effect::stale_default_refusal("zzworkspace default is stale"),
        );
        restore_op_heads(&repo_root, &saved);
        assert!(matches!(next, Some(Mode::List)));
        assert!(app.stale && app.stale_alert_due, "recorded and due");
        assert_eq!(app.dialog_open_block, Some(DialogBlock::OpHeadUnavailable));
        let status = app.status.plain_text();
        let refusal = status.find("zzworkspace default is stale");
        let refresh = status.find("operation head");
        assert!(
            matches!((refresh, refusal), (Some(r), Some(f)) if r < f),
            "{status}"
        );
    }

    /// A typed stale refusal for a secondary workspace stays the dialog's
    /// notice: neither flag changes.
    #[test]
    fn a_secondary_stale_refusal_changes_neither_flag() {
        for (sync, transfer) in [(true, false), (false, false), (false, true)] {
            let (_env, app, mode) = stale_refusal_dialog(sync, transfer);
            let tui = await_job(press(Tui::starting_in(app, mode), KeyCode::Enter));
            assert!(
                matches!(tui.mode(), Mode::Sync(_) | Mode::Close(_)),
                "{sync} {transfer}"
            );
            assert!(
                !tui.app().stale && !tui.app().stale_alert_due,
                "{sync} {transfer}"
            );
        }
    }

    #[test]
    fn stale_refusal_drain_status_shows_the_repair_at_80_and_120_columns() {
        for (sync, transfer) in [(true, false), (false, false), (false, true)] {
            let (_env, mut app, mode) = stale_refusal_dialog(sync, transfer);
            let effect = if let Mode::Sync(dialog) = &mode {
                let target = dialog.selected_target().unwrap();
                PendingHandoff::Sync {
                    params: commands::sync::SyncParamsOwned {
                        info: dialog.sync_info().unwrap().clone(),
                        source_name: "obs".into(),
                        source_path: dialog.source_path.clone(),
                        target_name: target.name.clone(),
                        target_path: target.path.clone(),
                        workspace_path_template: String::new(),
                        repo_name: "repo".into(),
                        author: None,
                        preserve_finder_xattrs: false,
                    },
                    label: "sync".into(),
                }
            } else {
                let Mode::Close(dialog) = &mode else {
                    unreachable!("the fixture opens Close");
                };
                close_effect(
                    &app.ctx,
                    dialog,
                    if transfer {
                        Operation::Merge
                    } else {
                        Operation::MergeClose
                    },
                    &app.run_settings(),
                    "operation".into(),
                )
                .expect("the close or transfer is built")
            };
            run_effect(&mut app, effect);
            assert!(
                app.status.plain_text().contains("is stale"),
                "{}",
                app.status.plain_text()
            );
            assert_stale_repair_rows(&mut app, &Mode::List);
        }
    }

    #[test]
    fn stale_refusal_preserves_skip_advisories_in_notices_and_status() {
        let (env, mut app, mode) = stale_refusal_dialog(true, false);
        let Mode::Sync(mut dialog) = mode else {
            panic!("the fixture opens Sync");
        };
        let skipped = env.path().join("skipped");
        env.jj(
            app.ctx.root(),
            &[
                "workspace",
                "add",
                "--no-colocate",
                "--revision",
                "default@",
                skipped.to_str().unwrap(),
            ],
        );
        std::fs::rename(skipped.join(".jj"), skipped.join("metadata-aside")).unwrap();
        let info = commands::detect_sync_mode(&app.ctx, "obs", "default").unwrap();
        let source = dialog.source_path.clone();
        let error = commands::prepare_execution_freshness(
            &app.ctx,
            &info,
            "obs",
            &source,
            "default",
            app.ctx.root(),
            true,
            true,
            None,
            false,
            None,
        )
        .err()
        .expect("the stale involved snapshot must refuse execution");
        assert!(
            error
                .downcast_ref::<commands::StaleInvolvedWorkspace>()
                .is_some(),
            "{error:#}"
        );
        assert!(!crate::workspace_link::is_identity_refusal(&error));
        let advisory = error.to_string();
        assert!(advisory.contains("workspace skipped"), "{error:#}");
        assert!(
            advisory.contains("could NOT capture pending edits"),
            "{error:#}"
        );

        let notice = dialog_common::command_error_lines(&error);
        app.set_status(notice.join("\n"), StatusLevel::Error);
        assert!(
            app.status.plain_text().contains(&advisory),
            "copied status lost the skip advisory: {}",
            app.status.plain_text()
        );
        dialog.notice = notice;
        for mode in [Mode::List, Mode::Sync(dialog)] {
            assert_stale_repair_rows(&mut app, &mode);
            for width in [80, 120] {
                let rows = drawn_rows_in(&mut app, &mode, width, 24);
                assert!(
                    rows.iter().any(|row| row.contains("workspace skipped")),
                    "skip advisory not rendered at {width}: {rows:#?}"
                );
            }
        }
    }

    fn drain_stale_update(app: &mut App, effect: PendingHandoff) {
        run_effect(app, effect);
    }

    /// Retain the dialog's handle while its directory moves to a real
    /// foreign repository. Both repositories share the fixture's exact env.
    ///
    /// The fixture holds the `Tui` a user would be looking at: the stale alert
    /// for `default`, the update dialog (opened with `u`) for `obs`.
    struct DeferredStaleFixture {
        env: TestEnv,
        tui: Option<Tui>,
        target: PathBuf,
        other: PathBuf,
        original_store: Option<PathBuf>,
        before: (String, String),
        /// Releases the job the last key started, held at its start gate.
        release: Option<mpsc::Sender<()>>,
    }

    fn stale_fixture_op_log(env: &TestEnv, root: &Path) -> String {
        env.jj(
            root,
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "--template",
                "id ++ \"\\n\"",
            ],
        )
    }

    impl DeferredStaleFixture {
        fn new(default: bool) -> Self {
            Self::prepared(default, |_, _, _| {})
        }

        /// `prepare` gets the App, the stale target and the foreign repository
        /// after the fixture is built and before it is wrapped: the last point
        /// a test can reach the App directly.
        fn prepared(default: bool, prepare: impl FnOnce(&mut App, &Path, &Path)) -> Self {
            let (env, mut app, target, _) = stale_update_fixture(default, true);
            let other = env.path().join("repo-b");
            std::fs::create_dir(&other).unwrap();
            env.jj(&other, &["git", "init", "--no-colocate"]);
            let other = std::fs::canonicalize(other).unwrap();
            let original_store = if default {
                // Keep A intact and at the same depth, preserving jj's relative
                // paths. Replacing this symlink changes only the relationship.
                let store = target.join(".jj/repo-a");
                std::fs::rename(target.join(".jj/repo"), &store).unwrap();
                std::os::unix::fs::symlink(&store, target.join(".jj/repo")).unwrap();
                Some(store)
            } else {
                app.workspace_list.set_stale_names(vec!["obs".into()]);
                app.workspace_list.select_by_name("obs");
                None
            };
            let before = (
                stale_fixture_op_log(&env, app.ctx.root()),
                stale_fixture_op_log(&env, &other),
            );
            prepare(&mut app, &target, &other);
            let tui = if default {
                Tui::starting_in(app, Mode::StaleAlert)
            } else {
                let tui = press(Tui::starting_in(app, Mode::List), KeyCode::Char('u'));
                let Mode::UpdateStale(update) = tui.mode() else {
                    panic!("`u` opens the update dialog");
                };
                let cached = &update.target;
                assert_eq!(cached.name(), "obs");
                assert_eq!(cached.root(), target);
                tui
            };
            Self {
                env,
                tui: Some(tui),
                target,
                other,
                original_store,
                before,
                release: None,
            }
        }

        fn tui(&self) -> &Tui {
            self.tui.as_ref().expect("the fixture holds its Tui")
        }

        fn app(&self) -> &App {
            self.tui().app()
        }

        /// Press `code`. A job it starts is held at its start gate until
        /// [`Self::drain`], so the test can act between the key and the work.
        fn press(&mut self, code: KeyCode) {
            let (release, held) = mpsc::channel();
            machine::scripted::gate_next_job(machine::scripted::Gate::Hold(held));
            self.release = Some(release);
            let tui = self.tui.take().expect("the fixture holds its Tui");
            self.tui = Some(press(tui, code));
        }

        /// The working overlay's label, while the last key's job is held.
        fn working(&self) -> Option<&'static str> {
            match self.tui().mode() {
                Mode::Working { label, .. } if self.tui().job_active() => Some(label),
                _ => None,
            }
        }

        /// Release the held job and settle it, as the loop does.
        fn drain(&mut self) {
            self.release = None;
            let tui = self.tui.take().expect("the fixture holds its Tui");
            self.tui = Some(await_job(tui));
        }

        /// Poll the worker until the threaded diff has been joined, as the
        /// loop does.
        fn await_diff(&mut self) {
            let tui = self.tui.take().expect("the fixture holds its Tui");
            self.tui = Some(await_job(tui));
        }

        /// The update dialog's diff, once delivered.
        fn diff(&self) -> Option<&UpdateStaleDiffDialog> {
            match self.tui().mode() {
                Mode::UpdateStale(update) => update.diff.as_ref(),
                _ => None,
            }
        }

        fn repoint(&self) {
            let pointer = self.target.join(".jj/repo");
            let foreign_store = self.other.join(".jj/repo");
            assert!(foreign_store.is_absolute());
            if self.original_store.is_some() {
                std::fs::remove_file(&pointer).unwrap();
                std::os::unix::fs::symlink(foreign_store, pointer).unwrap();
            } else {
                use std::os::unix::ffi::OsStrExt;
                std::fs::write(pointer, foreign_store.as_os_str().as_bytes()).unwrap();
            }
        }

        fn assert_untouched(&self) {
            assert!(!self.target.join(".ji/diffs").exists());
            assert!(
                !self.target.join(".ji").exists(),
                "no save directory was created"
            );
            assert_eq!(
                std::fs::read_to_string(self.target.join("f")).unwrap(),
                "my unsnapshotted edit\n"
            );
            assert_eq!(
                std::fs::read_to_string(self.target.join("newfile")).unwrap(),
                "untracked contents\n"
            );
            assert_eq!(
                stale_fixture_op_log(&self.env, &self.other),
                self.before.1,
                "B must gain no operation"
            );
            if let Some(store) = &self.original_store {
                // Reattach only after the disk/B assertions, to inspect A's
                // original log without asking jj to load the foreign store.
                let pointer = self.target.join(".jj/repo");
                std::fs::remove_file(&pointer).unwrap();
                std::os::unix::fs::symlink(store, pointer).unwrap();
            }
            assert_eq!(
                stale_fixture_op_log(&self.env, self.app().ctx.root()),
                self.before.0,
                "A must not update or snapshot the stale workspace"
            );
        }

        fn assert_status_refusal(&self, prefix: &str) {
            let status = self.app().status.plain_text();
            // The outcome's line follows whatever the refresh reported.
            assert!(
                status.lines().any(|line| line.starts_with(prefix)),
                "{status}"
            );
            assert!(status.contains("different repository"), "{status}");
            assert_eq!(self.app().status.marker_level(), Some(StatusLevel::Error));
        }
    }

    /// Hold the next effect job this thread starts at its start gate, until
    /// the returned sender sends or is dropped. A `Tui` dropped while the job
    /// is held cancels it unrun.
    fn hold_next_job() -> mpsc::Sender<()> {
        let (release, held) = mpsc::channel();
        machine::scripted::gate_next_job(machine::scripted::Gate::Hold(held));
        release
    }

    /// The working overlay's label while a job runs behind it.
    fn running(tui: &Tui) -> Option<&'static str> {
        match tui.mode() {
            Mode::Working { label, .. } if tui.job_active() => Some(label),
            _ => None,
        }
    }

    /// Poll `tui`'s worker until one job has settled; at most 10 s.
    fn settle_once(mut tui: Tui) -> Tui {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            let (next, poll) = tui.poll_worker(&mut no_input());
            tui = next;
            if matches!(poll.unwrap(), machine::Poll::Settled { .. }) {
                return tui;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the job did not settle");
    }

    /// Poll `tui`'s worker until its job is joined; at most 10 s.
    fn await_job(mut tui: Tui) -> Tui {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while tui.job_active() && std::time::Instant::now() < deadline {
            let (next, _) = tui.poll_worker(&mut no_input());
            tui = next;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!tui.job_active(), "the job did not finish");
        tui
    }

    /// The update dialog for a stale `obs`, its diff not started.
    fn update_dialog() -> (TestEnv, Tui) {
        let (env, app, _target, effect) = stale_update_fixture(false, false);
        let PendingHandoff::UpdateWorkspaceStale { ws } = effect else {
            unreachable!("the obs fixture updates a workspace");
        };
        let update = UpdateStale {
            target: ws,
            progress: None,
            diff: None,
        };
        (env, Tui::starting_in(app, Mode::UpdateStale(update)))
    }

    /// A diff that reports a total and then holds until `release` sends
    /// (it then delivers an empty diff) or until it is cancelled (it then
    /// returns without a result). `ended` is set as it returns.
    fn held_diff(release: mpsc::Receiver<()>, ended: Arc<AtomicBool>) -> machine::scripted::Script {
        Box::new(move |tx, cancel| {
            let _ = tx.send(jujutsu::StaleDiffMsg::Total(3));
            loop {
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
                if release.try_recv().is_ok() {
                    let _ = tx.send(jujutsu::StaleDiffMsg::Done(Ok(
                        jujutsu::StaleDiff::default(),
                    )));
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            ended.store(true, Ordering::SeqCst);
        })
    }

    /// Start a held diff in `tui`: the release handle and the end flag.
    fn start_held_diff(tui: Tui) -> (Tui, mpsc::Sender<()>, Arc<AtomicBool>) {
        let (release, held) = mpsc::channel();
        let ended = Arc::new(AtomicBool::new(false));
        machine::scripted::next_diff(held_diff(held, ended.clone()));
        let tui = press(tui, KeyCode::Char('d'));
        assert!(tui.job_active(), "`d` starts the diff as a job");
        (tui, release, ended)
    }

    fn update_progress(tui: &Tui) -> Option<(usize, usize)> {
        match tui.mode() {
            Mode::UpdateStale(update) => update.progress,
            _ => panic!("the update dialog is not showing"),
        }
    }

    #[test]
    fn the_diff_runs_in_the_background_while_its_dialog_stays_up() {
        let (_env, tui) = update_dialog();
        let (mut tui, release, _ended) = start_held_diff(tui);
        assert_eq!(update_progress(&tui), Some((0, 0)));

        // Progress arrives; polling never waits for the job.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while update_progress(&tui) != Some((0, 3)) && std::time::Instant::now() < deadline {
            let (next, poll) = tui.poll_worker(&mut no_input());
            assert_eq!(poll.unwrap(), machine::Poll::Running);
            tui = next;
        }
        assert_eq!(update_progress(&tui), Some((0, 3)));
        let tui = press(tui, KeyCode::Char('j'));
        assert!(
            matches!(tui.mode(), Mode::UpdateStale(_)),
            "the dialog stays interactive"
        );

        release.send(()).unwrap();
        let tui = await_job(tui);
        match tui.mode() {
            Mode::UpdateStale(update) => {
                assert!(update.diff.is_some(), "the delivered diff attaches");
                assert_eq!(update.progress, None);
            }
            _ => panic!("delivery keeps the dialog"),
        }
    }

    #[test]
    fn leaving_a_running_diff_waits_behind_finishing_diff() {
        let (_env, tui) = update_dialog();
        let (tui, _release, ended) = start_held_diff(tui);

        let mut tui = press(tui, KeyCode::Esc);
        assert!(
            matches!(tui.mode(), Mode::Working { under, .. } if matches!(**under, Mode::List)),
            "the list waits for the diff"
        );
        assert!(
            screen_rows(&mut tui, 120, 40)
                .iter()
                .any(|row| row.contains("Finishing diff")),
            "the overlay says why"
        );
        let tui = press(press(tui, KeyCode::Char('x')), KeyCode::Char('q'));
        assert!(
            matches!(tui.mode(), Mode::Working { .. }),
            "keys are dropped"
        );
        assert!(tui.app().action.is_none(), "including `q`");

        let tui = await_job(tui);
        assert!(ended.load(Ordering::SeqCst), "the cancelled diff returned");
        assert!(matches!(tui.mode(), Mode::List));
        assert!(tui.app().status.is_empty(), "a cancelled diff says nothing");
    }

    #[test]
    fn y_while_the_diff_runs_updates_only_after_the_join() {
        let (_env, tui) = update_dialog();
        let (tui, _release, _ended) = start_held_diff(tui);

        let tui = press(tui, KeyCode::Char('y'));
        assert!(matches!(tui.mode(), Mode::Working { .. }));
        assert!(matches!(
            tui.pending(),
            Some(PendingHandoff::UpdateWorkspaceStale { .. })
        ));
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let (tui, drained) = tui.run_handoff(&mut terminal, &mut no_input());
        drained.unwrap();
        assert!(
            matches!(
                tui.pending(),
                Some(PendingHandoff::UpdateWorkspaceStale { .. })
            ),
            "the update waits for the job slot"
        );

        let tui = settle_once(tui);
        assert!(
            tui.pending().is_none() && tui.job_active(),
            "the update starts once the diff is joined"
        );
        assert!(matches!(
            tui.mode(),
            Mode::Working { label: "Updating stale workspace", under } if matches!(**under, Mode::List)
        ));
        let tui = await_job(tui);
        assert!(matches!(tui.mode(), Mode::List));
    }

    #[test]
    fn a_diff_that_finished_before_it_was_cancelled_is_discarded() {
        let (_env, tui) = update_dialog();
        let sent = Arc::new(AtomicBool::new(false));
        let flag = sent.clone();
        machine::scripted::next_diff(Box::new(move |tx, _cancel| {
            let _ = tx.send(jujutsu::StaleDiffMsg::Done(Ok(
                jujutsu::StaleDiff::default(),
            )));
            flag.store(true, Ordering::SeqCst);
        }));
        let tui = press(tui, KeyCode::Char('d'));
        while !sent.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        // The result is already queued when the user leaves.
        let tui = press(tui, KeyCode::Esc);
        assert!(matches!(tui.mode(), Mode::Working { .. }));
        let (tui, poll) = tui.poll_worker(&mut no_input());
        assert!(matches!(poll.unwrap(), machine::Poll::Settled { .. }));
        assert!(
            matches!(tui.mode(), Mode::List),
            "the result attaches nowhere"
        );
        assert!(tui.app().status.is_empty());
    }

    #[test]
    fn a_diff_worker_that_panics_is_reported_and_runs_nothing_queued() {
        let (_env, tui) = update_dialog();
        machine::scripted::next_diff(Box::new(|_tx, cancel| {
            while !cancel.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            panic!("zzworker exploded");
        }));
        let tui = press(press(tui, KeyCode::Char('d')), KeyCode::Char('y'));
        assert!(
            tui.pending().is_some(),
            "the update is queued behind the diff"
        );

        let tui = await_job(tui);

        assert!(matches!(tui.mode(), Mode::List));
        assert!(
            tui.pending().is_none(),
            "nothing queued behind a dead worker starts"
        );
        let status = tui.app().status.plain_text();
        assert!(status.contains("zzworker exploded"), "{status}");
        assert!(status.contains("was not run"), "{status}");
    }

    /// The poll's stale alert must not replace "Finishing diff…": the
    /// destination waiting behind it would be lost, and the alert would take
    /// keys while the job still runs.
    #[test]
    fn the_stale_poll_waits_behind_a_finishing_diff() {
        let (_env, app, target, _) = stale_update_fixture(true, false);
        let ws = app
            .ctx
            .assess_workspace("default", jujutsu::WorkspaceRoot::Resolved(&target))
            .unwrap()
            .unwrap();
        let update = UpdateStale {
            target: ws,
            progress: None,
            diff: None,
        };
        let tui = Tui::starting_in(app, Mode::UpdateStale(update));
        let (tui, _release, _ended) = start_held_diff(tui);
        let tui = press(tui, KeyCode::Char('y'));
        assert!(matches!(tui.mode(), Mode::Working { .. }));

        // The default workspace is stale, but the poll waits for the job.
        let tui = tui.tick(Tick::OpHeadsMoved);

        assert!(
            matches!(tui.mode(), Mode::Working { under, .. } if matches!(**under, Mode::List)),
            "the overlay and its destination stay"
        );
        let tui = settle_once(tui);
        assert!(
            matches!(
                tui.mode(),
                Mode::Working {
                    label: "Updating stale workspace",
                    ..
                }
            ),
            "the confirmed update runs once the diff is joined"
        );
        await_job(tui);
    }

    /// A session over a real repository, asking whether to remove a scratch
    /// directory: `y` runs a mutating effect with no other side effect.
    fn removal_prompt() -> (TestEnv, PathBuf, PathBuf, Tui) {
        removal_prompt_closing(false)
    }

    /// [`removal_prompt`], after a close that may have closed the current
    /// workspace.
    fn removal_prompt_closing(closes_current: bool) -> (TestEnv, PathBuf, PathBuf, Tui) {
        let (env, root, _) = jj_repo_with_workspaces(&[]);
        let app = app_over_env(
            &root,
            vec![],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        let dir = env.path().join("scratch");
        std::fs::create_dir(&dir).unwrap();
        let prompt = RemovePrompt {
            name: "scratch".into(),
            dir: workspace_link::RetainedDir::capture(&dir).unwrap(),
            closes_current,
        };
        let tui = Tui::starting_in(app, Mode::ConfirmRemoveFiles(prompt));
        (env, root, dir, tui)
    }

    /// Input typed while an effect runs, and while it settles, never reaches
    /// the mode that follows: the settling drain consumes it, noting focus.
    #[test]
    fn input_queued_during_an_effect_is_drained_before_the_next_mode() {
        let (_env, _root, dir, tui) = removal_prompt();
        let release = hold_next_job();
        let tui = press(tui, KeyCode::Char('y'));
        assert_eq!(running(&tui), Some("Removing workspace files"));
        let tui = press(tui, KeyCode::Char('q'));
        assert!(tui.app().action.is_none(), "keys typed at the overlay drop");

        let mut events = ScriptedEvents(
            [
                Event::Key(key(KeyCode::Char('q'))),
                Event::FocusLost,
                Event::FocusGained,
            ]
            .into(),
        );
        drop(release);
        let mut tui = tui;
        let poll = loop {
            let (next, poll) = tui.poll_worker(&mut events);
            tui = next;
            match poll.unwrap() {
                machine::Poll::Running => std::thread::sleep(std::time::Duration::from_millis(2)),
                poll => break poll,
            }
        };
        assert_eq!(poll, machine::Poll::Settled { repaint: false });
        assert!(!dir.exists(), "the removal ran");
        assert!(events.0.is_empty(), "the queue was drained");
        assert!(matches!(tui.mode(), Mode::List));
        assert!(tui.app().action.is_none(), "the queued `q` was dropped");
        assert!(tui.app().terminal_focused, "focus is still noted");
        assert!(tui.app().refresh_due, "and its refresh deferred");
    }

    /// While a job runs, the background ticks and a focus refresh do no
    /// repository work; the deferred refresh runs at the first frame tick
    /// after the job settles.
    #[test]
    fn repository_io_waits_for_a_running_effect() {
        let (_env, root, _dir, tui) = removal_prompt();
        let release = hold_next_job();
        let tui = press(tui, KeyCode::Char('y'));
        assert!(tui.job_active());

        // Any refresh or probe now would report the unreadable head.
        let saved = make_op_head_unreadable(&root);
        let mut tui = tui.handle_event(Event::FocusGained);
        for tick in [
            Tick::OpHeadsMoved,
            Tick::OpHeadsUnreadable,
            Tick::Staleness,
            Tick::Frame,
        ] {
            tui = tui.tick(tick);
        }
        assert_eq!(tui.app().dialog_open_block, None, "no tick ran");
        assert!(
            tui.app().status.is_empty(),
            "{}",
            tui.app().status.plain_text()
        );
        assert!(tui.app().refresh_due, "the focus refresh waits");
        restore_op_heads(&root, &saved);

        drop(release);
        let tui = await_job(tui);
        assert!(tui.app().refresh_due, "settling does not run it");
        let saved = make_op_head_unreadable(&root);
        let tui = tui.tick(Tick::Frame);
        assert!(!tui.app().refresh_due);
        assert_eq!(
            tui.app().dialog_open_block,
            Some(DialogBlock::OpHeadUnavailable),
            "the deferred refresh ran at the frame tick"
        );
        restore_op_heads(&root, &saved);
    }

    /// A worker that panics is reported, the screen is repainted, and the
    /// session goes on from the list with nothing run.
    #[test]
    fn an_effect_worker_that_panics_is_reported_and_repainted() {
        let (_env, _root, dir, tui) = removal_prompt();
        machine::scripted::gate_next_job(machine::scripted::Gate::Panic("zzeffect exploded"));
        let mut tui = press(tui, KeyCode::Char('y'));
        let poll = loop {
            let (next, poll) = tui.poll_worker(&mut no_input());
            tui = next;
            match poll.unwrap() {
                machine::Poll::Running => std::thread::sleep(std::time::Duration::from_millis(2)),
                poll => break poll,
            }
        };
        assert_eq!(poll, machine::Poll::Settled { repaint: true });
        assert!(!tui.job_active());
        assert!(matches!(tui.mode(), Mode::List));
        let status = tui.app().status.plain_text();
        assert!(status.contains("zzeffect exploded"), "{status}");
        assert_eq!(tui.app().status.marker_level(), Some(StatusLevel::Error));
        assert!(dir.exists(), "nothing ran");
    }

    type Log = std::rc::Rc<std::cell::RefCell<Vec<String>>>;

    fn logged(log: &Log, entry: impl Into<String>) {
        log.borrow_mut().push(entry.into());
    }

    /// One step of a loop test's input: an event, or something the test does
    /// when the loop next asks for input (that ask then finds nothing).
    enum LoopStep {
        Event(Event),
        Do(Box<dyn FnOnce()>),
    }

    /// Scripted input that logs every event it hands over. An exhausted
    /// script waits as a real terminal would, a few milliseconds per poll,
    /// and fails the loop's read after about 10 s of that, so a loop that
    /// would wait forever ends with an error instead; a settling drain just
    /// finds it empty.
    struct LoopScript {
        steps: std::collections::VecDeque<LoopStep>,
        log: Log,
        idle: usize,
    }

    impl EventSource for LoopScript {
        fn poll(&mut self, timeout: std::time::Duration) -> io::Result<bool> {
            match self.steps.front() {
                Some(LoopStep::Event(_)) => Ok(true),
                Some(LoopStep::Do(_)) => {
                    if let Some(LoopStep::Do(act)) = self.steps.pop_front() {
                        logged(&self.log, "do");
                        act();
                    }
                    Ok(false)
                }
                None if timeout.is_zero() => Ok(false),
                None if self.idle < 2000 => {
                    self.idle += 1;
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    Ok(false)
                }
                None => Err(io::Error::other("the script is exhausted")),
            }
        }

        fn read(&mut self) -> io::Result<Event> {
            match self.steps.pop_front() {
                Some(LoopStep::Event(event)) => {
                    let name = match &event {
                        Event::Key(k) => format!("read {:?}", k.code),
                        other => format!("read {other:?}"),
                    };
                    logged(&self.log, name);
                    Ok(event)
                }
                _ => Err(io::Error::other("no scripted event")),
            }
        }
    }

    /// A `TestBackend` terminal that logs what the loop does to it, and can
    /// fail its draws after the first `draws_ok`.
    struct LoggedTerminal {
        inner: Terminal<TestBackend>,
        log: Log,
        draws_ok: Option<usize>,
        draws: usize,
    }

    impl LoggedTerminal {
        fn new(log: &Log) -> Self {
            Self {
                inner: Terminal::new(TestBackend::new(120, 40)).unwrap(),
                log: log.clone(),
                draws_ok: None,
                draws: 0,
            }
        }
    }

    fn mode_name(mode: &Mode) -> String {
        match mode {
            Mode::List => "List".to_string(),
            Mode::Working { label, .. } => format!("Working({label})"),
            Mode::ConfirmRemoveFiles(_) => "ConfirmRemoveFiles".to_string(),
            _ => "other".to_string(),
        }
    }

    impl HandoffTerminal for LoggedTerminal {
        fn leave_for_subprocess(&mut self) -> io::Result<()> {
            logged(&self.log, "leave");
            Ok(())
        }

        fn resume_after_subprocess(&mut self) -> io::Result<()> {
            logged(&self.log, "resume");
            self.inner.repaint()
        }

        fn repaint(&mut self) -> io::Result<()> {
            logged(&self.log, "repaint");
            self.inner.repaint()
        }

        fn draw_tui(&mut self, tui: &mut Tui) -> io::Result<()> {
            self.draws += 1;
            if self.draws_ok.is_some_and(|ok| self.draws > ok) {
                logged(&self.log, "draw failed");
                return Err(io::Error::other("zzdraw failed"));
            }
            logged(&self.log, format!("draw {}", mode_name(tui.mode())));
            self.inner.draw_tui(tui)
        }
    }

    /// Only the frame tick: no repository polling in loop tests.
    struct FrameOnly;

    impl machine::Ticker for FrameOnly {
        fn ticks(&mut self, _tui: &Tui) -> Vec<Tick> {
            vec![Tick::Frame]
        }
    }

    fn run_scripted(
        tui: Tui,
        terminal: &mut LoggedTerminal,
        steps: Vec<LoopStep>,
        log: &Log,
    ) -> io::Result<machine::Exit> {
        let mut script = LoopScript {
            steps: steps.into(),
            log: log.clone(),
            idle: 0,
        };
        let (restored, reported) = (log.clone(), log.clone());
        machine::run_loop(
            tui,
            terminal,
            &mut script,
            &mut FrameOnly,
            &mut || logged(&restored, "restore"),
            &mut |e| logged(&reported, format!("report {e}")),
        )
    }

    fn position(log: &[String], entry: &str, after: usize) -> usize {
        after
            + log[after..]
                .iter()
                .position(|e| e == entry)
                .unwrap_or_else(|| panic!("no `{entry}` after {after} in {log:?}"))
    }

    /// The loop's ordering at a completion: input queued when the job ends is
    /// drained, the next mode is drawn, and only then is input read again.
    #[test]
    fn the_loop_draws_a_settled_mode_before_reading_input() {
        let (_env, _root, dir, tui) = removal_prompt();
        let log = Log::default();
        let release = hold_next_job();
        let (done, finished) = mpsc::channel();
        machine::scripted::notify_when_done(done);
        let steps = vec![
            LoopStep::Event(Event::Key(key(KeyCode::Char('y')))),
            LoopStep::Do(Box::new(move || {
                drop(release);
                finished
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("the removal finished");
            })),
            // Typed at the overlay, read by the settling drain.
            LoopStep::Event(Event::Key(key(KeyCode::Char('q')))),
            // Ends the drain: the next key arrives after it.
            LoopStep::Do(Box::new(|| {})),
            LoopStep::Event(Event::Key(key(KeyCode::Char('q')))),
        ];
        let mut terminal = LoggedTerminal::new(&log);
        let exit = run_scripted(tui, &mut terminal, steps, &log).expect("the loop exits");
        assert!(matches!(exit.action, Some(Action::Quit)));
        assert!(!dir.exists(), "the removal ran");

        let log = log.borrow();
        let did = position(&log, "do", 0);
        let drained = position(&log, "read Char('q')", did);
        let drawn = position(&log, "draw List", did);
        let read = position(&log, "read Char('q')", drained + 1);
        assert!(drained < drawn, "the queued key is drained first: {log:?}");
        assert!(drawn < read, "the list is drawn before input: {log:?}");
        assert!(log[did..drawn].iter().all(|e| e != "draw List"), "{log:?}");
        assert!(!log.contains(&"restore".to_string()));
    }

    /// A fatal error with a job running restores the terminal, reports, and
    /// only then cancels and joins the job.
    #[test]
    fn a_fatal_draw_error_restores_and_reports_before_the_join() {
        let (_env, _root, dir, tui) = removal_prompt();
        let log = Log::default();
        let _release = hold_next_job();
        // The worker holds `done` until it ends, so `finished` reads as empty
        // exactly while the job still runs.
        let (done, finished) = mpsc::channel();
        machine::scripted::notify_when_done(done);
        let mut script = LoopScript {
            steps: [LoopStep::Event(Event::Key(key(KeyCode::Char('y'))))].into(),
            log: log.clone(),
            idle: 0,
        };
        let mut terminal = LoggedTerminal::new(&log);
        terminal.draws_ok = Some(1);
        let running = |finished: &mpsc::Receiver<()>| {
            matches!(finished.try_recv(), Err(mpsc::TryRecvError::Empty))
        };
        let (restored, reported) = (log.clone(), log.clone());
        let result = machine::run_loop(
            tui,
            &mut terminal,
            &mut script,
            &mut FrameOnly,
            &mut || {
                logged(
                    &restored,
                    format!("restore, job running: {}", running(&finished)),
                );
            },
            &mut |e| logged(&reported, format!("report {e}")),
        );
        let Err(error) = result else {
            panic!("the draw error ends the loop");
        };
        assert_eq!(error.to_string(), "zzdraw failed");
        let log = log.borrow();
        let failed = position(&log, "draw failed", 0);
        assert_eq!(
            &log[failed + 1..],
            [
                "restore, job running: true".to_string(),
                "report zzdraw failed".to_string()
            ],
            "{log:?}"
        );
        // Joined before returning: the held job was cancelled unrun.
        assert!(!running(&finished), "the job ended");
        assert!(dir.exists());
    }

    /// The removal after closing the current workspace fails after the
    /// post-close `cd` was set, so the session exits straight after drawing
    /// it once: the error comes back for `run()` to report after restoring.
    #[test]
    fn a_failure_the_session_exits_after_is_carried_out_of_the_loop() {
        let (env, _root, dir, tui) = removal_prompt_closing(true);
        // The prompt holds the directory it was opened on; a replacement at
        // the same path is refused.
        std::fs::rename(&dir, env.path().join("moved")).unwrap();
        std::fs::create_dir(&dir).unwrap();
        let log = Log::default();
        let steps = vec![LoopStep::Event(Event::Key(key(KeyCode::Char('y'))))];
        let mut terminal = LoggedTerminal::new(&log);
        let exit = run_scripted(tui, &mut terminal, steps, &log).expect("the loop exits");
        assert!(matches!(exit.action, Some(Action::CloseCd { .. })));
        assert!(
            exit.errors.iter().any(|e| e.contains("was not removed")),
            "{:?}",
            exit.errors
        );
        assert!(dir.exists(), "the replacement is left alone");
    }

    /// The ticker polls the repository only while focused and idle.
    #[test]
    fn the_cadence_polls_only_while_nothing_runs() {
        use machine::Ticker;
        let (_env, root, _dir, tui) = removal_prompt();
        let mut cadence = machine::Cadence::new(&tui.app().ctx);
        let saved = make_op_head_unreadable(&root);
        let ticks: Vec<usize> = (0..10).map(|_| cadence.ticks(&tui).len()).collect();
        assert_eq!(
            ticks,
            [1, 1, 1, 1, 1, 1, 1, 1, 1, 2],
            "the 10th polls the head"
        );
        assert!(matches!(cadence.ticks(&tui).as_slice(), [Tick::Frame]));
        restore_op_heads(&root, &saved);

        let release = hold_next_job();
        let tui = press(tui, KeyCode::Char('y'));
        let saved = make_op_head_unreadable(&root);
        for _ in 0..20 {
            assert!(
                matches!(cadence.ticks(&tui).as_slice(), [Tick::Frame]),
                "no poll while a job runs"
            );
        }
        restore_op_heads(&root, &saved);
        drop(release);
        await_job(tui);
    }

    /// The panic hook, in a child process (a hook is process-global): on
    /// the UI thread it restores the terminal before the previous hook
    /// reports; a job thread's panic writes nothing.
    #[test]
    fn the_panic_hook_restores_before_the_report_and_silences_workers() {
        if std::env::var_os("JI_PANIC_HOOK_CHILD").is_some() {
            eprintln!("zzstart");
            std::panic::set_hook(Box::new(|_| eprintln!("zzreport")));
            machine::with_panic_hook(
                || eprintln!("zzrestore"),
                || {
                    let worker = std::thread::spawn(|| panic!("zzworker"));
                    assert!(worker.join().is_err());
                    eprintln!("zzjoined");
                    panic!("zzui");
                },
            );
            return;
        }
        let env = TestEnv::new();
        let exe = std::env::current_exe().unwrap();
        let output = env
            .audited_utility(
                &exe,
                env.path(),
                &[
                    "--exact",
                    "tui::tests::the_panic_hook_restores_before_the_report_and_silences_workers",
                    "--nocapture",
                    "--test-threads=1",
                ],
            )
            .overlay("JI_PANIC_HOOK_CHILD", "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let markers: Vec<&str> = stderr
            .lines()
            .filter(|line| line.starts_with("zz"))
            .collect();
        assert_eq!(
            markers,
            ["zzstart", "zzjoined", "zzrestore", "zzreport"],
            "{stderr}"
        );
        assert!(!output.status.success(), "the child test panicked");
    }

    #[test]
    fn a_workspace_repaired_while_forget_waits_is_spared() {
        let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
        let obs = &linked[0];
        let mut app = app_over_env(
            &root,
            vec![ws_at("obs", obs)],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        let saved = dangle(obs);
        app.reassess_workspaces();
        let pending = PendingForget {
            name: "obs".into(),
            path: obs.clone(),
            reason: "dangling".into(),
        };
        let lock = commands::repo_lock::RepoLock::acquire(&app.ctx, true).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        app.ctx.repo_wait.set(tx).unwrap();
        let tui = press(
            Tui::starting_in(app, Mode::ConfirmForget(pending)),
            KeyCode::Char('y'),
        );
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        repair(obs, &saved);
        drop(lock);
        let tui = await_job(tui);
        assert!(registered_workspaces(&env, &root).contains(&"obs".to_string()));
        let text = tui.app().status.plain_text();
        assert!(text.contains("no longer broken"), "{text}");
    }

    /// Forget's registry revalidation runs in its job: the key returns at
    /// once, and the refusal is drawn after the job.
    #[test]
    fn a_forget_revalidates_in_its_job() {
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let obs = linked[0].clone();
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &obs)],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        dangle(&obs);
        app.reassess_workspaces();
        // Confirmed against a path the registry no longer holds.
        let pending = PendingForget {
            name: "obs".to_string(),
            path: env.path().join("somewhere-else"),
            reason: "dangling".to_string(),
        };
        let release = hold_next_job();
        let tui = press(
            Tui::starting_in(app, Mode::ConfirmForget(pending)),
            KeyCode::Char('y'),
        );
        assert_eq!(running(&tui), Some("Forgetting workspace"));
        assert!(
            !tui.app().status.plain_text().contains("different path"),
            "nothing is decided at the key"
        );
        drop(release);
        let tui = await_job(tui);
        assert!(matches!(tui.mode(), Mode::List));
        let status = tui.app().status.plain_text();
        assert!(status.contains("different path"), "{status}");
        assert!(registered_workspaces(&env, &repo_root).contains(&"obs".to_string()));
    }

    /// The undo request's history rule runs in its job, against the head
    /// the job's baseline read resolves; its question is asked after it.
    #[test]
    fn an_undo_request_decides_in_its_job() {
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        // A head this repository has never been at: the rule asks.
        app.action_history
            .record("one".to_string(), op_head_id('a'), op_head_id('b'));
        let release = hold_next_job();
        let tui = press(Tui::new(app), KeyCode::Char('Z'));
        assert_eq!(running(&tui), Some("Restoring operation"));
        drop(release);
        let tui = await_job(tui);
        assert!(
            matches!(tui.mode(), Mode::UndoRedoConfirm { is_redo: false }),
            "the job asks"
        );
        assert!(
            !tui.app().status.plain_text().contains("confirm again"),
            "as a first question, not a re-prompt: {}",
            tui.app().status.plain_text()
        );
        assert!(tui.app().action_history.can_undo(), "nothing was restored");
    }

    /// The op-log confirmation observes the head markers by reading their
    /// directory; resolving several is the job's work, so both are still
    /// there while it is held.
    #[test]
    fn an_op_log_confirmation_leaves_divergent_markers_to_its_job() {
        let (_tmp, repo_root, linked) = linked_repo(1);
        let heads = repo_root.join(".jj/repo/op_heads/heads");
        std::fs::create_dir_all(&heads).unwrap();
        std::fs::write(heads.join("0".repeat(128)), b"").unwrap();
        std::fs::write(heads.join("1".repeat(128)), b"").unwrap();
        let tui = press(op_log_session(&repo_root, &linked[0]), KeyCode::Char('R'));
        assert!(matches!(tui.mode(), Mode::OpRestore(_)));
        let release = hold_next_job();
        let tui = press(tui, KeyCode::Enter);
        assert_eq!(running(&tui), Some("Restoring operation"));
        assert_eq!(std::fs::read_dir(&heads).unwrap().count(), 2);
        drop(release);
        let tui = await_job(tui);
        assert!(matches!(tui.mode(), Mode::List));
    }

    /// Keeping the files after a close refreshes in a job.
    #[test]
    fn keeping_the_files_refreshes_in_a_job() {
        let (_env, _root, dir, tui) = removal_prompt();
        let release = hold_next_job();
        let tui = press(tui, KeyCode::Char('n'));
        assert_eq!(running(&tui), Some("Refreshing workspaces"));
        drop(release);
        let tui = await_job(tui);
        assert!(matches!(tui.mode(), Mode::List));
        assert!(dir.exists());
    }

    #[test]
    fn dropping_the_tui_joins_its_job() {
        let (_env, tui) = update_dialog();
        // Slow to wind down, so only a join can see it finish.
        let ended = Arc::new(AtomicBool::new(false));
        let flag = ended.clone();
        machine::scripted::next_diff(Box::new(move |_tx, cancel| {
            while !cancel.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            flag.store(true, Ordering::SeqCst);
        }));
        let tui = press(tui, KeyCode::Char('d'));
        assert!(tui.job_active());
        drop(tui);
        assert!(
            ended.load(Ordering::SeqCst),
            "the job is cancelled and joined, never detached"
        );
    }

    // ----- Stage 2 step 3: every confirmation ends in something visible -----

    fn status_of(tui: &Tui) -> String {
        tui.app().status.plain_text()
    }

    #[test]
    fn an_incomplete_create_form_says_what_is_missing() {
        let (_env, _root, _store, tui) = create_fixture(false, false);
        let tui = press(tui, KeyCode::Char('n'));
        let mut tui = press(tui, KeyCode::Enter);

        assert!(matches!(tui.mode(), Mode::Create(_)), "the form stays open");
        assert!(tui.pending().is_none());
        let status = status_of(&tui);
        assert!(status.contains("bookmark"), "{status}");
        assert!(
            screen_rows(&mut tui, 120, 40)
                .iter()
                .any(|row| row.contains("Bookmark:") && row.contains("required")),
            "the empty field is marked"
        );
    }

    #[test]
    fn a_bookmark_confirm_with_nothing_selected_says_so() {
        let dialog = BookmarksDialog::new(&workspace(), "rev-0".to_string());
        let tui = press(
            Tui::starting_in(app_with_revisions(), Mode::Bookmarks(dialog)),
            KeyCode::Char('y'),
        );
        assert!(matches!(tui.mode(), Mode::Bookmarks(_)));
        assert!(tui.pending().is_none());
        assert!(
            status_of(&tui).contains("no bookmark is selected"),
            "{}",
            status_of(&tui)
        );
    }

    #[test]
    fn a_new_bookmark_without_a_name_says_so() {
        let dialog = BookmarksDialog::new(&workspace(), "rev-0".to_string());
        let tui = press(
            Tui::starting_in(app_with_revisions(), Mode::Bookmarks(dialog)),
            KeyCode::Char('n'),
        );
        let tui = press(tui, KeyCode::Enter);
        assert!(
            matches!(tui.mode(), Mode::Bookmarks(dialog) if dialog.new_popup.is_some()),
            "the popup stays open"
        );
        assert!(tui.pending().is_none());
        assert!(status_of(&tui).contains("name"), "{}", status_of(&tui));
    }

    #[test]
    fn saving_before_the_diff_exists_says_so() {
        for key in [KeyCode::Enter, KeyCode::Char('a')] {
            let (_env, tui) = update_dialog();
            let tui = press(tui, key);
            assert!(matches!(tui.mode(), Mode::UpdateStale(_)), "{key:?}");
            assert!(tui.pending().is_none(), "{key:?}");
            assert!(
                status_of(&tui).contains("press d"),
                "{key:?}: {}",
                status_of(&tui)
            );

            // And while it runs.
            let (_env, tui) = update_dialog();
            let (tui, _release, _ended) = start_held_diff(tui);
            let tui = press(tui, key);
            assert!(matches!(tui.mode(), Mode::UpdateStale(_)), "{key:?}");
            assert!(tui.pending().is_none(), "{key:?}");
            assert!(
                status_of(&tui).contains("still being computed"),
                "{key:?}: {}",
                status_of(&tui)
            );
        }
    }

    #[test]
    fn saving_with_nothing_selected_says_so() {
        let (_env, tui) = update_dialog();
        let (tui, release, _ended) = start_held_diff(tui);
        release.send(()).unwrap();
        // The held diff delivers an empty diff: there is no row to save.
        let tui = await_job(tui);
        let tui = press(tui, KeyCode::Enter);
        assert!(matches!(tui.mode(), Mode::UpdateStale(_)));
        assert!(tui.pending().is_none());
        assert!(
            status_of(&tui).contains("nothing to save"),
            "{}",
            status_of(&tui)
        );
    }

    #[test]
    fn undo_with_nothing_to_undo_says_so() {
        for (key, verb) in [(KeyCode::Char('Z'), "undo"), (KeyCode::Char('Y'), "redo")] {
            let tui = press(Tui::new(app_with_revisions()), key);
            assert!(matches!(tui.mode(), Mode::List));
            assert!(tui.pending().is_none());
            assert!(
                status_of(&tui).contains(&format!("nothing to {verb}")),
                "{}",
                status_of(&tui)
            );
        }
    }

    #[test]
    fn restoring_with_no_operation_selected_says_so() {
        let mut app = app_with_revisions();
        app.op_log_pane = Some(op_log_pane::OpLogPane::new(vec![], &[]));
        app.left_panel = LeftPanel::OpLog;
        let tui = press(Tui::new(app), KeyCode::Char('R'));
        assert!(matches!(tui.mode(), Mode::List));
        assert!(
            status_of(&tui).contains("no operation"),
            "{}",
            status_of(&tui)
        );
    }

    /// `d`, then polls until the diff reaches the dialog.
    fn deliver_stale_diff(fixture: &mut DeferredStaleFixture) {
        fixture.press(KeyCode::Char('d'));
        fixture.await_diff();
        assert!(
            fixture.diff().is_some(),
            "threaded diff did not reach the dialog"
        );
    }

    #[test]
    fn stale_scan_notice_survives_save_all_handoff() {
        use std::os::unix::fs::PermissionsExt;
        let mut fixture = DeferredStaleFixture::new(false);
        let blocked = fixture.target.join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("draft.txt"), "hidden draft\n").unwrap();
        let permissions = blocked.metadata().unwrap().permissions();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        deliver_stale_diff(&mut fixture);
        std::fs::set_permissions(&blocked, permissions).unwrap();
        fixture.press(KeyCode::Char('a'));
        fixture.drain();
        let status = fixture.app().status.plain_text();
        assert!(
            status.contains("Incomplete scan")
                && status.contains("blocked")
                && status.contains("Permission denied"),
            "{status}"
        );
        assert_eq!(
            fixture.app().status.marker_level(),
            Some(StatusLevel::Warning)
        );
        assert!(fixture.target.join(".ji/diffs/f").is_file());
        assert!(!fixture.target.join(".ji/diffs/blocked").exists());
    }

    #[test]
    fn a_save_after_the_workspace_moved_uses_the_previewed_commit() {
        for all in [false, true] {
            let mut fixture = DeferredStaleFixture::new(false);
            deliver_stale_diff(&mut fixture);
            fixture.press(if all {
                KeyCode::Char('a')
            } else {
                KeyCode::Enter
            });
            assert!(matches!(
                fixture.working(),
                Some("Saving diff" | "Saving diffs")
            ));
            let root = fixture.app().ctx.root().to_path_buf();
            std::fs::write(root.join("f"), "later tree\n").unwrap();
            fixture.env.jj(&root, &["status"]);
            fixture
                .env
                .jj(&root, &["restore", "--from", "@", "--into", "obs@", "f"]);
            fixture.drain();
            let saved = std::fs::read_to_string(fixture.target.join(".ji/diffs/f")).unwrap();
            assert!(
                saved.contains("-v2\n"),
                "save lost the previewed commit: {saved}"
            );
            assert!(!saved.contains("later tree"), "{saved}");
            assert!(saved.contains("+my unsnapshotted edit\n"), "{saved}");
        }
    }

    #[test]
    fn a_threaded_jj_only_diff_is_saved_through_the_handoff() {
        let mut fixture = DeferredStaleFixture::new(false);
        std::fs::remove_file(fixture.target.join("f")).unwrap();
        deliver_stale_diff(&mut fixture);
        fixture.press(KeyCode::Down);
        fixture.press(KeyCode::Enter);
        assert_eq!(fixture.working(), Some("Saving diff"));
        fixture.drain();
        let saved = std::fs::read_to_string(fixture.target.join(".ji/diffs/f")).unwrap();
        assert_eq!(saved, "--- jj@/f\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-v2\n");
    }

    #[test]
    fn deferred_stale_diff_key_refuses_repointed_workspace() {
        // The hook counts from here; opening the dialog with `u` takes proofs
        // of its own, so the count is measured from just before `d`.
        let mut fixture =
            DeferredStaleFixture::prepared(false, |app, _, _| app.ctx.set_phase_hook(|_| {}));
        fixture.repoint();
        let before = fixture.app().ctx.proofs_taken();
        fixture.press(KeyCode::Char('d'));
        assert!(fixture.tui().job_active(), "d starts the job");
        fixture.await_diff();
        assert!(fixture.diff().is_none());
        fixture.assert_status_refusal("Diff failed: workspace obs at ");
        assert_eq!(
            fixture.app().ctx.proofs_taken() - before,
            1,
            "file-list builder refuses first"
        );
        fixture.assert_untouched();
    }

    #[test]
    fn deferred_stale_save_diff_refuses_repointed_workspace() {
        let mut fixture = DeferredStaleFixture::new(false);
        deliver_stale_diff(&mut fixture);
        // Select DiskOnly: this save has no jj builder to rescue an unguarded
        // filesystem read/write. The status prefix pins the save's entry proof:
        // StateDir adds its own identity context if that proof is removed.
        fixture.press(KeyCode::Down);
        fixture.repoint();
        fixture.press(KeyCode::Enter);
        assert_eq!(fixture.working(), Some("Saving diff"));
        fixture.drain();
        fixture.assert_status_refusal("Diff failed: workspace obs at ");
        fixture.assert_untouched();
    }

    #[test]
    fn deferred_stale_save_all_diffs_refuses_repointed_workspace() {
        let mut fixture = DeferredStaleFixture::new(false);
        deliver_stale_diff(&mut fixture);
        fixture.repoint();
        fixture.press(KeyCode::Char('a'));
        assert_eq!(fixture.working(), Some("Saving diffs"));
        fixture.drain();
        fixture.assert_status_refusal("Diff failed: workspace obs at ");
        fixture.assert_untouched();
    }

    #[test]
    fn deferred_stale_workspace_update_refuses_repointed_workspace() {
        let mut fixture = DeferredStaleFixture::new(false);
        fixture.repoint();
        fixture.press(KeyCode::Char('y'));
        assert_eq!(fixture.working(), Some("Updating stale workspace"));
        fixture.drain();
        // The update's status is truncated; refresh appends the full selected
        // workspace diagnostic. Pin the identity refusal prefix as well, so a
        // native jj failure followed by that same advisory cannot pass.
        fixture.assert_status_refusal("obs: update failed: workspace obs at ");
        fixture.assert_untouched();
    }

    #[test]
    fn deferred_stale_default_update_refuses_repoint_before_drain() {
        let mut fixture =
            DeferredStaleFixture::prepared(true, |app, _, _| app.ctx.set_phase_hook(|_| {}));
        fixture.repoint();
        fixture.press(KeyCode::Char('r'));
        fixture.drain();
        fixture.assert_status_refusal("cannot proceed: repository identity changed:");
        assert_eq!(
            fixture.app().ctx.proofs_taken(),
            1,
            "the repository lock must refuse before the pre-read"
        );
        assert!(fixture.app().stale);
        fixture.assert_untouched();
    }

    #[test]
    fn deferred_stale_default_update_reproves_after_pre_read() {
        let mut pre_proofs = 0;
        let mut fixture = DeferredStaleFixture::prepared(true, |app, target, other| {
            app.ctx.set_phase_hook(|_| {});
            let _lock = commands::repo_lock::RepoLock::acquire(&app.ctx, true).unwrap();
            jujutsu::require_single_op_head(&app.ctx).unwrap();
            pre_proofs = app.ctx.proofs_taken();
            // Measured: the lock, repo_dir, then the single marker and iterator
            // end in read_op_heads. The very next proof belongs to the live
            // update builder. If it disappears, the hook runs only *after* A
            // was updated.
            assert_eq!(pre_proofs, 4);
            let pointer = target.join(".jj/repo");
            let foreign_store = other.join(".jj/repo");
            let at = pre_proofs;
            app.ctx.set_phase_hook(move |n| {
                if n == at {
                    std::fs::remove_file(&pointer).unwrap();
                    std::os::unix::fs::symlink(&foreign_store, &pointer).unwrap();
                }
            });
        });
        let refresh_proofs = fixture.app().workspace_list.workspaces().len() + 1;
        fixture.press(KeyCode::Char('r'));
        fixture.drain();
        // Refresh assesses both rows and fails its own op-head entry proof.
        assert_eq!(
            fixture.app().ctx.proofs_taken(),
            pre_proofs + 1 + refresh_proofs
        );
        let error = fixture
            .app()
            .stale_error
            .as_ref()
            .expect("the update itself refused");
        assert!(error.contains("repository identity changed"), "{error}");
        assert!(error.contains("different repository"), "{error}");
        fixture.assert_status_refusal("repository identity changed:");
        assert!(fixture.app().stale);
        assert!(matches!(fixture.tui().mode(), Mode::StaleAlert));
        fixture.assert_untouched();
    }

    fn reported_preserved_commit(app: &App, name: &str) -> String {
        let text = app.status.plain_text();
        assert!(
            text.starts_with(&format!("{name}: updated; jj kept old working copy")),
            "{text}"
        );
        assert_eq!(
            app.status.marker_level(),
            Some(StatusLevel::Success),
            "{text}"
        );
        let commit = text
            .split("(jj show ")
            .nth(1)
            .expect("status names a commit")
            .split(')')
            .next()
            .unwrap();
        assert!(
            commit.len() == 12 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
            "{text}"
        );
        assert!(text.contains(&format!("(jj show {commit})")), "{text}");
        commit.to_owned()
    }

    fn assert_stale_disk_preserved(env: &TestEnv, app: &App, target: &Path, name: &str) {
        let commit = reported_preserved_commit(app, name);
        assert_eq!(
            env.jj(
                target,
                &[
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "--revision",
                    &commit,
                    "f"
                ]
            ),
            "my unsnapshotted edit"
        );
        assert_eq!(
            env.jj(
                target,
                &[
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "--revision",
                    &commit,
                    "newfile"
                ]
            ),
            "untracked contents"
        );
        let status = env.jj_output(target, &["status"]);
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        assert_eq!(std::fs::read_to_string(target.join("f")).unwrap(), "v2\n");
        assert!(!target.join("newfile").exists());
        assert!(!target.join(".ji/diffs").exists());
    }

    #[test]
    fn stale_update_workspace_reports_preserved_disk() {
        let (env, mut app, target, effect) = stale_update_fixture(false, true);
        drain_stale_update(&mut app, effect);
        assert_stale_disk_preserved(&env, &app, &target, "obs");
    }

    #[test]
    fn stale_update_workspace_without_edits_reports_plain_success() {
        let (env, mut app, target, effect) = stale_update_fixture(false, false);
        drain_stale_update(&mut app, effect);
        assert_eq!(
            app.status.plain_text(),
            "obs: updated successfully - no longer stale"
        );
        assert_eq!(app.status.marker_level(), Some(StatusLevel::Success));
        let status = env.jj_output(&target, &["status"]);
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        assert_eq!(std::fs::read_to_string(target.join("f")).unwrap(), "v2\n");
        assert!(!target.join(".ji/diffs").exists());
    }

    #[test]
    fn stale_update_default_reports_preserved_disk() {
        let (env, mut app, target, effect) = stale_update_fixture(true, true);
        drain_stale_update(&mut app, effect);
        assert_stale_disk_preserved(&env, &app, &target, "default");
    }

    #[test]
    fn stale_update_preserves_obstructions_in_the_reported_commit() {
        let (env, mut app, target, effect) = stale_update_fixture(false, false);
        let root = app.ctx.root();
        for dir in ["a", "e"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("a/b"), "new b\n").unwrap();
        std::fs::write(root.join("e/f"), "new f\n").unwrap();
        std::fs::write(root.join("dirpath"), "new dirpath\n").unwrap();
        env.jj(
            root,
            &[
                "restore", "--from", "@", "--into", "obs@", "a", "e", "dirpath",
            ],
        );
        std::os::unix::fs::symlink("elsewhere", target.join("a")).unwrap();
        std::fs::write(target.join("e"), "obstructing file\n").unwrap();
        std::fs::create_dir(target.join("dirpath")).unwrap();
        std::fs::write(target.join("dirpath/inner"), "inside directory\n").unwrap();
        drain_stale_update(&mut app, effect);
        let commit = reported_preserved_commit(&app, "obs");
        assert_eq!(
            env.jj(
                &target,
                &[
                    "--ignore-working-copy",
                    "file",
                    "list",
                    "--revision",
                    &commit,
                    "--template",
                    "file_type",
                    "a"
                ]
            ),
            "symlink"
        );
        assert_eq!(
            env.jj(
                &target,
                &[
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "--revision",
                    &commit,
                    "e"
                ]
            ),
            "obstructing file"
        );
        assert_eq!(
            env.jj(
                &target,
                &[
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "--revision",
                    &commit,
                    "dirpath/inner"
                ]
            ),
            "inside directory"
        );
        let status = env.jj_output(&target, &["status"]);
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        for (path, content) in [
            ("a/b", "new b\n"),
            ("e/f", "new f\n"),
            ("dirpath", "new dirpath\n"),
        ] {
            assert_eq!(std::fs::read_to_string(target.join(path)).unwrap(), content);
        }
        assert!(!target.join(".ji/diffs").exists());
    }

    #[test]
    fn stale_update_preserved_commit_must_still_be_visible() {
        let (env, mut app, target, effect) = stale_update_fixture(false, true);
        let pre = jujutsu::read_op_heads(&app.ctx)
            .unwrap()
            .single()
            .unwrap()
            .clone();
        drain_stale_update(&mut app, effect);
        let commit = reported_preserved_commit(&app, "obs");
        env.jj(
            app.ctx.root(),
            &["--ignore-working-copy", "abandon", &commit],
        );
        assert_eq!(
            jujutsu::preserved_stale_working_copy(&app.ctx, "obs", &pre).unwrap(),
            jujutsu::StalePreservation::Unknown
        );
        assert_eq!(std::fs::read_to_string(target.join("f")).unwrap(), "v2\n");
    }

    #[test]
    fn stale_update_reports_disk_after_the_old_workspace_commit_was_abandoned() {
        let (env, mut app, target, effect) = stale_update_fixture(false, true);
        env.jj(
            app.ctx.root(),
            &["--ignore-working-copy", "abandon", "obs@"],
        );
        drain_stale_update(&mut app, effect);
        let commit = reported_preserved_commit(&app, "obs");
        assert_eq!(
            env.jj(
                &target,
                &[
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "--revision",
                    &commit,
                    "f"
                ]
            ),
            "my unsnapshotted edit"
        );
        assert_eq!(
            env.jj(
                &target,
                &[
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "--revision",
                    &commit,
                    "newfile"
                ]
            ),
            "untracked contents"
        );
        assert_eq!(
            env.jj(
                &target,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--revision",
                    &commit,
                    "--no-graph",
                    "--template",
                    "divergent"
                ]
            ),
            "false"
        );
    }

    #[test]
    fn stale_update_recovery_reports_the_snapshot_of_the_recovery_commit() {
        let (env, mut app, target, effect) = stale_update_fixture(false, true);
        // The target's last operation is the snapshot that introduced v1.
        // Abandon its ancestry, then remove that one fixture object so jj must
        // take the missing-operation branch without a garbage-collection run.
        let old = env.jj(
            app.ctx.root(),
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "--template",
                r#"if(self.workspace_name() == "obs@" && self.snapshot(), id ++ "\n")"#,
            ],
        );
        let old = old.lines().next().unwrap();
        env.jj(
            app.ctx.root(),
            &["--ignore-working-copy", "op", "abandon", "..@-"],
        );
        std::fs::remove_file(
            app.ctx
                .repo_dir()
                .unwrap()
                .join("op_store/operations")
                .join(old),
        )
        .unwrap();
        drain_stale_update(&mut app, effect);
        let commit = reported_preserved_commit(&app, "obs");
        assert_eq!(
            env.jj(
                &target,
                &[
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "--revision",
                    &commit,
                    "f"
                ]
            ),
            "my unsnapshotted edit"
        );
        assert_eq!(
            env.jj(
                &target,
                &[
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "--revision",
                    &commit,
                    "newfile"
                ]
            ),
            "untracked contents"
        );
        assert_eq!(
            env.jj(
                &target,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--revision",
                    "@",
                    "--no-graph",
                    "--template",
                    "commit_id.short(12)"
                ]
            ),
            commit
        );
        assert!(
            env.jj(
                &target,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--revision",
                    "@",
                    "--no-graph",
                    "--template",
                    "description"
                ]
            )
            .starts_with("RECOVERY COMMIT FROM")
        );
        assert!(env.jj_output(&target, &["status"]).status.success());
        assert!(!target.join(".ji/diffs").exists());
    }

    #[test]
    fn forgetting_a_broken_workspace_is_confirmed_and_revalidated_against_the_registry() {
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let obs = linked[0].clone();
        let pointer = dangle(&obs);
        // The prompt as the `x` handler leaves it, asking about `path`. One App
        // per case: the prompt is seeded before the App is wrapped, and every
        // answer ends it.
        let prompt = |path: &Path| {
            let mut app = app_over_env(
                &repo_root,
                vec![ws_at("obs", &obs)],
                jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
            );
            app.reassess_workspaces();
            let pending = PendingForget {
                name: "obs".to_string(),
                path: path.to_path_buf(),
                reason: "dangling".to_string(),
            };
            Tui::starting_in(app, Mode::ConfirmForget(pending))
        };
        assert!(prompt(&obs).app().broken.contains_key("obs"));

        // Declining touches nothing.
        let tui = press(prompt(&obs), KeyCode::Char('n'));
        assert!(tui.pending().is_none());
        assert!(matches!(tui.mode(), Mode::List));

        // Confirming runs the forget (held, and dropped unrun).
        let release = hold_next_job();
        let tui = press(prompt(&obs), KeyCode::Char('y'));
        assert_eq!(running(&tui), Some("Forgetting workspace"));
        drop(tui);
        drop(release);

        // Confirmed against a *stale* path: `jj workspace forget` takes a name,
        // so a name re-registered elsewhere in the interval would be dropped
        // instead of the one the user saw. The registry read catches it.
        let tui = await_job(press(
            prompt(&env.path().join("somewhere-else")),
            KeyCode::Char('y'),
        ));
        assert!(
            tui.app().status.plain_text().contains("different path"),
            "unexpected status: {}",
            tui.app().status.plain_text()
        );

        // Repaired between the prompt and the keystroke.
        let tui = prompt(&obs);
        repair(&obs, &pointer);
        let tui = await_job(press(tui, KeyCode::Char('y')));
        assert!(
            registered_workspaces(&env, &repo_root).contains(&"obs".to_string()),
            "a repaired workspace must not be forgotten"
        );
        assert!(tui.app().status.plain_text().contains("no longer broken"));

        // Forget does not require loading the workspace, but it does require
        // the registry to still be this session's repository.
        dangle(&obs);
        let tui = prompt(&obs);
        std::fs::rename(
            repo_root.join(".jj").join("repo"),
            repo_root.join(".jj").join("repo-moved"),
        )
        .unwrap();
        let tui = await_job(press(tui, KeyCode::Char('y')));
        assert!(tui.app().status.plain_text().contains("refused to forget"));
        assert_eq!(
            tui.app().dialog_open_block,
            Some(DialogBlock::AttachmentUndetermined)
        );
    }

    /// The workspace names jj's registry currently holds, read with a raw jj
    /// call rather than through ji.
    ///
    /// Independent on purpose: a forget asserted through ji's own reader would
    /// agree with itself if both the dispatch and the reader regressed
    /// together.
    ///
    /// A machine template, not jj's human listing: that decorates the current
    /// workspace's name (`obs (current): …`), so a name check run from inside
    /// the workspace it names would miss it, and a negative check would pass
    /// vacuously.
    fn registered_workspaces(env: &TestEnv, repo_root: &Path) -> Vec<String> {
        env.jj(
            repo_root,
            &[
                "workspace",
                "list",
                "--color",
                "never",
                "--template",
                r#"json(name) ++ "\n""#,
            ],
        )
        .lines()
        .map(|line| {
            serde_json::from_str::<String>(line).unwrap_or_else(|e| {
                panic!("workspace list line {line:?} is not a JSON string: {e}")
            })
        })
        .collect()
    }

    /// A queued forget is actually *executed*.
    ///
    /// The confirmation test above stops at the queued effect, and
    /// `tests/jj_integration.rs` drives `workspace_forget_without_snapshot`
    /// directly, so neither would notice the `PendingHandoff::WorkspaceForget`
    /// arm of `effect::execute` becoming a no-op.
    ///
    /// The effect runs in full here, `execute` and `apply` with its closing
    /// `refresh()`, against a real repository.
    #[test]
    fn undo_blocks_rather_than_running_unguarded() {
        // No legitimate state reaches the unguarded path: `can_undo` returns on
        // an empty stack, so a fresh history never reaches this branch, and the
        // only way to arrive with records and no head is inconsistent persisted
        // state. It blocks rather than restoring.
        let (_tmp, repo_root, linked) = linked_repo(1);
        with_one_op_head(&repo_root);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        app.action_history
            .record("one".to_string(), op_head_id('a'), op_head_id('b'));
        app.action_history.last_op_head = None;
        assert!(app.action_history.can_undo(), "fixture unusable");

        let tui = press(Tui::new(app), KeyCode::Char('Z'));

        assert!(
            tui.pending().is_none(),
            "an inconsistent history must not queue a restore"
        );
        assert!(
            tui.app().status.plain_text().contains("inconsistent"),
            "and must say why: {}",
            tui.app().status.plain_text()
        );
    }

    #[test]
    fn undo_blocks_when_the_op_head_cannot_be_read() {
        // Each of a read error, zero heads, and heads jj cannot resolve arrives
        // with its own message, not as one `None` that compares unequal and
        // routes silently into the confirmation dialog.
        let (_tmp, repo_root, linked) = linked_repo(1);
        with_one_op_head(&repo_root);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        app.action_history
            .record("one".to_string(), op_head_id('a'), op_head_id('b'));

        make_op_head_unreadable(&repo_root);
        let tui = await_job(press(Tui::new(app), KeyCode::Char('Z')));

        assert!(tui.pending().is_none());
        assert!(
            !matches!(tui.mode(), Mode::UndoRedoConfirm { .. }),
            "an unreadable head is not a question for the user to answer"
        );
        assert!(
            tui.app()
                .status
                .plain_text()
                .contains("cannot undo or redo"),
            "{}",
            tui.app().status.plain_text()
        );
    }

    #[test]
    fn a_stale_authorization_re_prompts_instead_of_restoring() {
        // The gate runs on the keypress and the restore happens in the drain, so
        // a different head can appear in between. The drain re-checks against
        // the head the selection was authorized at, and a stale one re-prompts:
        // the action is still legitimate to want, and only the user can say
        // whether the intervening work changes their mind.
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.action_history
            .record("one".to_string(), op_head_id('a'), op_head_id('b'));

        // Authorized against a head this repository has never been at.
        let effect = PendingHandoff::OpRestore {
            op_id: op_head_id('a'),
            label: "one".to_string(),
            is_redo: false,
            authorize: Authorize::Observed(OpHeads::sorted_for_test(vec![op_head_id('c')])),
        };
        let before = app.action_history.can_undo();
        let next = run_effect(&mut app, effect);

        assert!(
            matches!(next, Some(Mode::UndoRedoConfirm { is_redo: false })),
            "a stale authorization must re-prompt"
        );
        assert!(
            app.status.plain_text().contains("confirm again"),
            "{}",
            app.status.plain_text()
        );
        assert_eq!(
            app.action_history.can_undo(),
            before,
            "and must not consume the entry — the cursor moves only after a \
             restore actually succeeds"
        );
    }

    /// The dialog a rebuild installed, which must be the bookmarks dialog.
    fn rebuilt_dialog(mode: &Mode) -> &BookmarksDialog {
        match mode {
            Mode::Bookmarks(dialog) => dialog,
            _ => panic!("the rebuild did not reopen the bookmarks dialog"),
        }
    }

    #[test]
    fn an_unreadable_effective_head_closes_the_rebuilt_bookmarks_dialog() {
        // Asserted on what the user sees rather than on how the failure is
        // classified: a classification-only test stays green when the error
        // branch leaves the dialog and mode alone.
        let (_tmp, repo_root, linked) = linked_repo(1);
        let head = ws_at("obs", &linked[0]).change_id;
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        let subject = BookmarksSubject {
            name: "obs".to_string(),
            root: linked[0].clone(),
        };

        // The control: a head that was read rebuilds the dialog.
        let next = app.rebuild_bookmarks_dialog(&subject, |_| Ok(head));
        assert_eq!(
            rebuilt_dialog(&next).subject(),
            &subject,
            "a head that was read rebuilds the dialog"
        );

        // A head that could not be read closes it.
        let next = app.rebuild_bookmarks_dialog(&subject, |_| Err(anyhow::anyhow!("unreadable")));
        assert!(
            matches!(next, Mode::List),
            "an unreadable head must close the dialog, not reopen it around a \
             substituted one — a later tug moves bookmarks from whatever is open"
        );
        let status = app.status.plain_text();
        assert!(
            status.contains("bookmarks closed") && status.contains("unreadable"),
            "{status}"
        );
    }

    /// The rebuild after a batch re-finds the workspace the dialog was opened
    /// on, not whatever row is selected by then: a background rebuild can
    /// move the selection while the dialog is open.
    #[test]
    fn the_bookmarks_rebuild_follows_its_workspace_not_the_selection() {
        let (_tmp, repo_root, linked) = linked_repo(2);
        let mut app = app_over(
            &repo_root,
            vec![ws_at("obs", &linked[0]), ws_at("other", &linked[1])],
        );
        app.workspace_list.select_by_name("other");
        let subject = BookmarksSubject {
            name: "obs".to_string(),
            root: linked[0].clone(),
        };

        let next = app.rebuild_bookmarks_dialog(&subject, |name| Ok(format!("head-of-{name}")));

        let dialog = rebuilt_dialog(&next);
        assert_eq!(dialog.subject(), &subject);
        assert_eq!(dialog.head_id, "head-of-obs");
    }

    #[test]
    fn the_bookmarks_rebuild_refuses_visibly_when_its_workspace_is_gone() {
        let (_tmp, repo_root, linked) = linked_repo(2);
        for (name, root, says) in [
            ("forgotten", linked[0].clone(), "no longer registered"),
            ("obs", linked[1].clone(), "no longer at"),
        ] {
            let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
            let subject = BookmarksSubject {
                name: name.to_string(),
                root,
            };

            let next = app.rebuild_bookmarks_dialog(&subject, |_| {
                panic!("no head may be read for a workspace that is gone")
            });

            assert!(matches!(next, Mode::List), "{name}");
            assert_eq!(app.status.marker_level(), Some(StatusLevel::Error));
            let status = app.status.plain_text();
            assert!(
                status.contains("bookmarks closed") && status.contains(says),
                "{status}"
            );
        }
    }

    #[test]
    fn an_unreadable_effective_head_opens_no_bookmarks_dialog() {
        // The value becomes `BookmarksDialog`'s `head_id`, which `BookmarkTug`
        // passes to `bookmark_set_exact`, so substituting another revision would
        // move the user's bookmarks somewhere they never asked for. Refusing to
        // open is the only safe answer: there is no second-best revision for a
        // bookmark to move to.
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.workspace_list.select_by_name("obs");

        // Break the repository so the query cannot run.
        let jj = repo_root.join(".jj");
        std::fs::rename(jj.join("repo"), jj.join("repo-moved")).unwrap();
        let tui = press(Tui::new(app), KeyCode::Char('b'));

        assert!(
            !matches!(tui.mode(), Mode::Bookmarks(_)),
            "a head the query did not produce must not open a dialog that would \
             reach a bookmark mutation"
        );
        let status = tui.app().status.plain_text();
        assert!(status.contains("cannot open bookmarks"), "{status}");
    }

    #[test]
    fn a_scan_that_cannot_be_read_confirms_rather_than_authorizing() {
        // Fail just the scan: the preceding workspace list and snapshots
        // must still succeed, or the scan would never be reached.
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let recorder = env.jj_recorder();
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(recorder.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.action_history
            .record("one".to_string(), op_head_id('a'), op_head_id('b'));
        recorder.respond_once(&["op", "log"], 0, 0, "invalid JSON\n", "");

        let tui = await_job(press(Tui::new(app), KeyCode::Char('Z')));

        assert_eq!(recorder.calls_with(&["op", "log"]).len(), 1);
        assert_eq!(
            recorder.calls_with(&["op", "restore"]),
            Vec::<Vec<String>>::new()
        );
        assert!(
            matches!(tui.mode(), Mode::UndoRedoConfirm { is_redo: false }),
            "an unreadable scan is a question for the user, not an authorization"
        );
        assert!(
            tui.pending().is_none(),
            "and nothing may be queued: the drain is what spawns `jj op restore`"
        );
    }

    #[test]
    fn an_unreadable_operation_log_opens_no_pane_at_all() {
        // A history with an unreadable record dropped would be
        // indistinguishable from a genuinely short one, so the parser refuses,
        // and the refusal has to reach the surface as one: no pane, and the
        // panel the user was on stays put.
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        assert_eq!(app.left_panel, LeftPanel::Workspaces);

        let op_store = repo_root.join(".jj/repo/op_store");
        std::fs::rename(&op_store, op_store.with_extension("moved")).unwrap();
        app.enter_op_log();

        assert!(
            app.op_log_pane.is_none(),
            "a log that could not be read lists nothing, rather than listing what survived"
        );
        assert_eq!(
            app.left_panel,
            LeftPanel::Workspaces,
            "and the pane is not entered"
        );
        let status = app.status.plain_text();
        assert!(status.contains("op log failed"), "{status}");
    }

    #[test]
    fn a_failed_refresh_takes_the_open_operation_pane_down_with_it() {
        // The state the test above cannot reach, because it starts with no
        // pane. This is the reachable one: the drain re-enters the pane after
        // every op restore (including a refused one), so the read that fails
        // is usually a *re-read* with a list already on screen. Leaving it up
        // shows operations from before the failure, still selectable, under a
        // message saying the log could not be read.
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );

        app.enter_op_log();
        assert!(app.op_log_pane.is_some(), "the fixture must open a pane");
        assert_eq!(app.left_panel, LeftPanel::OpLog);

        let op_store = repo_root.join(".jj/repo/op_store");
        std::fs::rename(&op_store, op_store.with_extension("moved")).unwrap();
        app.enter_op_log();

        assert!(
            app.op_log_pane.is_none(),
            "the stale list must not survive the failed re-read — it is what a \
             later `R` would select from, and the restore guard checks the \
             repository rather than the list"
        );
        assert_eq!(app.left_panel, LeftPanel::Workspaces);
        assert!(app.status.plain_text().contains("op log failed"));
    }

    #[test]
    fn undo_blocks_on_zero_heads_with_its_own_message() {
        // Each cause arrives with its own message, not as one `None` that
        // compares unequal and routes silently into the confirmation dialog.
        // Zero markers is a distinct input from an unreadable directory: jj
        // calls it corruption, and no amount of resolving can invent a head.
        let (_tmp, repo_root, linked) = linked_repo(1);
        std::fs::create_dir_all(repo_root.join(".jj/repo/op_heads/heads")).unwrap();
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        app.action_history
            .record("one".to_string(), op_head_id('a'), op_head_id('b'));

        let tui = await_job(press(Tui::new(app), KeyCode::Char('Z')));

        assert!(tui.pending().is_none(), "nothing may be queued");
        assert!(
            !matches!(tui.mode(), Mode::UndoRedoConfirm { .. }),
            "an empty head store is not a question for the user to answer"
        );
        let status = tui.app().status.plain_text();
        assert!(
            status.contains("no operation head"),
            "the message must name the cause rather than sharing one with an \
             unreadable directory: {status}"
        );
    }

    #[test]
    fn a_readable_head_retracts_the_block_even_when_it_has_not_moved() {
        // Recovery once the op head reads again. Asserted on
        // `poll_wants_refresh` rather than through the event loop, which no
        // test drives; the decision is all there is to test.
        let heads = |fill: char| jujutsu::OpHeads::sorted_for_test(vec![op_head_id(fill)]);
        let (a, b) = (heads('a'), heads('b'));

        assert!(
            !poll_wants_refresh(None, &a, Some(&a)),
            "an unchanged head with nothing blocked is the idle case: no refresh, \
             so an idle repository is never snapshotted by the poll"
        );
        assert!(
            poll_wants_refresh(None, &b, Some(&a)),
            "movement still refreshes"
        );
        assert!(
            poll_wants_refresh(Some(DialogBlock::OpHeadUnavailable), &a, Some(&a)),
            "and a readable head must retract the block even though it has not \
             moved — readability usually returns at the *same* head, which is \
             exactly how the block came to latch"
        );
        assert!(
            !poll_wants_refresh(Some(DialogBlock::ProbeIncomplete), &a, Some(&a)),
            "but only that block: the others are not about the op head, and \
             refreshing on them every tick would snapshot an idle repository"
        );
    }

    #[test]
    fn a_rescue_handoff_is_not_blocked_by_the_op_head() {
        // `SaveDiff`/`SaveAllDiffs` are how a user rescues work from a
        // repository that has gone wrong, so an unreadable op head must not
        // refuse them, and the drain must not call the *resolver* on their
        // behalf either, since resolving removes markers and can write a merge
        // operation.
        //
        // What this can assert is the gate. It cannot assert that the marker set
        // survives the whole drain, because the drain ends with `refresh()`,
        // which needs a singular baseline and so resolves like any other jj
        // command would. That residual is intended: a TUI session resolves
        // divergence promptly whatever it was doing, and refusing to would lock
        // the user out.
        let (_tmp, repo_root, linked) = linked_repo(1);
        make_op_head_unreadable(&repo_root);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);

        let assessed = app
            .ctx
            .assess_workspace("obs", jujutsu::WorkspaceRoot::Resolved(&linked[0]))
            .expect("assessment is possible")
            .expect("obs is attached");
        let effect = PendingHandoff::SaveAllDiffs {
            commit_id: String::new(),
            ws: assessed,
            items: vec![],
            skipped_directories: vec![],
        };
        run_effect(&mut app, effect);

        assert!(
            !app.status.plain_text().contains("cannot proceed"),
            "the pre-read gate must not refuse a rescue handoff: {}",
            app.status.plain_text()
        );
    }

    /// The description of the default workspace's working-copy revision: the
    /// thing an `op restore` to an earlier operation visibly puts back.
    fn wc_description(env: &TestEnv, repo_root: &Path) -> String {
        env.jj(
            repo_root,
            &[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                "description",
            ],
        )
    }

    #[test]
    fn an_op_log_restore_whose_head_moved_refuses_rather_than_restoring() {
        // The op-log route selects an operation and queues it, and the restore
        // happens in the drain an unbounded interval later, so a repository
        // that moved in between must not be rewritten on the strength of a log
        // the user is no longer looking at.
        //
        // A real move, not a fabricated id: the head is captured as the
        // confirmation would capture it, and then jj is driven forward exactly
        // as a concurrent shell or agent would drive it.
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );

        let target = jujutsu::require_single_op_head(&app.ctx).unwrap();
        env.jj(&repo_root, &["describe", "--message", "later work"]);
        let authorized_at = jujutsu::require_single_op_head(&app.ctx).unwrap();
        assert_ne!(authorized_at, target, "the fixture must have moved");

        // …the interval between confirming and draining.
        env.jj(&repo_root, &["describe", "--message", "later still"]);

        let effect = PendingHandoff::OpRestoreFromLog {
            op_id: target,
            observed: OpHeads::sorted_for_test(vec![authorized_at]),
        };
        run_effect(&mut app, effect);

        assert_eq!(
            wc_description(&env, &repo_root).trim(),
            "later still",
            "the restore must not have run — reaching `target` would put the \
             base revision's description back"
        );
        let status = app.status.plain_text();
        assert!(
            status.contains("select and confirm again"),
            "and the user is told to select again, not left guessing: {status}"
        );
    }

    #[test]
    fn an_op_log_restore_still_runs_when_the_head_has_not_moved() {
        // The control for the refusal above. Without it, a guard that refused
        // unconditionally would pass that test and break the feature.
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );

        let target = jujutsu::require_single_op_head(&app.ctx).unwrap();
        env.jj(&repo_root, &["describe", "--message", "later work"]);
        assert_eq!(wc_description(&env, &repo_root).trim(), "later work");
        let authorized_at = jujutsu::require_single_op_head(&app.ctx).unwrap();

        let effect = PendingHandoff::OpRestoreFromLog {
            op_id: target,
            observed: OpHeads::sorted_for_test(vec![authorized_at]),
        };
        run_effect(&mut app, effect);

        assert_eq!(
            wc_description(&env, &repo_root).trim(),
            "base revision",
            "an unmoved head authorizes the restore, and it happens"
        );
    }

    #[test]
    fn an_op_log_restore_refuses_a_head_it_could_not_read() {
        // The drain's read is a *second* read (the pre-gate already
        // established a singular head), so this branch is only reachable when
        // the store breaks between the two. Asserted on the decision rather
        // than through the drain: with the store broken `jj op restore` fails
        // as well, so the working copy is unchanged whichever way the guard
        // decides, and a drain-level test passes against a build that treats
        // `Err` as authorized.
        let a = op_head_id('a');
        let b = op_head_id('b');

        assert!(
            op_log_restore_still_authorized(Ok(a.clone()), &a),
            "an unmoved head authorizes the restore it confirmed"
        );
        assert!(
            !op_log_restore_still_authorized(Ok(b), &a),
            "a moved head does not — exactly, with no Git export exception"
        );
        assert!(
            !op_log_restore_still_authorized(Err(anyhow::anyhow!("unreadable")), &a),
            "and a head that could not be read is not an authorization either: \
             the check did not happen, so it did not pass"
        );
    }

    /// The op log open on a one-operation log, its operation selected.
    fn op_log_session(repo_root: &Path, obs: &Path) -> Tui {
        let mut app = app_over(repo_root, vec![ws_at("obs", obs)]);
        app.op_log_pane = Some(op_log_pane::OpLogPane::new(
            vec![jujutsu::Operation {
                id: op_head_id('a'),
                description: "describe".to_string(),
                is_snapshot: false,
                is_current: true,
                attributes: String::new(),
                time: "12:34".to_string(),
            }],
            &[],
        ));
        app.left_panel = LeftPanel::OpLog;
        Tui::new(app)
    }

    /// The time column draws the operation's `HH:MM` as read. Re-parsing
    /// a timestamp from a shape jj does not emit would draw nothing.
    #[test]
    fn the_op_log_draws_each_operations_time() {
        let (_tmp, repo_root, linked) = linked_repo(1);
        with_one_op_head(&repo_root);
        let mut tui = op_log_session(&repo_root, &linked[0]);
        let rows = screen_rows(&mut tui, 120, 40);
        assert!(
            rows.iter()
                .any(|row| row.contains("12:34") && row.contains("describe")),
            "{rows:#?}"
        );
    }

    #[test]
    fn confirming_an_op_log_restore_queues_the_operation_r_was_pressed_on() {
        let (_tmp, repo_root, linked) = linked_repo(1);
        with_one_op_head(&repo_root);
        let tui = press(op_log_session(&repo_root, &linked[0]), KeyCode::Char('R'));
        let mut tui = press(tui, KeyCode::Null);
        assert!(
            screen_rows(&mut tui, 120, 40)
                .iter()
                .any(|row| row.contains("Restore Operation?")),
            "the prompt is drawn"
        );

        let release = hold_next_job();
        let tui = press(tui, KeyCode::Enter);

        assert_eq!(running(&tui), Some("Restoring operation"));
        drop(tui);
        drop(release);
    }

    #[test]
    fn an_op_log_confirmation_needs_a_head_to_authorize_against() {
        // The other end of the same protocol: the confirmation captures the
        // head the drain will re-check. With no readable head there is nothing
        // to capture, so there is nothing to queue.
        let (_tmp, repo_root, linked) = linked_repo(1);
        with_one_op_head(&repo_root);
        let tui = press(op_log_session(&repo_root, &linked[0]), KeyCode::Char('R'));
        assert!(
            matches!(tui.mode(), Mode::OpRestore(_)),
            "`R` opens the prompt"
        );

        make_op_head_unreadable(&repo_root);
        let tui = press(tui, KeyCode::Enter);

        assert!(
            tui.pending().is_none(),
            "an unauthorizable restore must not be queued"
        );
        let status = tui.app().status.plain_text();
        assert!(status.contains("cannot restore that operation"), "{status}");
    }

    #[test]
    fn a_failed_post_restore_read_preserves_the_guard() {
        // The behavioral half of the post-restore rule, reachable without a
        // mid-drain seam: `set_phase_hook` is cloned along with the context the
        // drain takes, and fires before every identity proof, including the
        // one inside the post-restore read.
        //
        // The hook breaks the store at the first proof that observes the head
        // has moved, which is the post-restore read's own. That is deterministic
        // without counting proofs: `op_restore` moves the head, and the next
        // thing to prove is the read whose failure this is about.
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let jj_env = jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf());
        let mut app = app_over_env(&repo_root, vec![ws_at("obs", &linked[0])], jj_env);

        let target = jujutsu::read_op_heads(&app.ctx)
            .unwrap()
            .single()
            .expect("one head to restore to")
            .clone();
        env.jj(&repo_root, &["describe", "--message", "moves the head"]);
        let authorized_at = jujutsu::require_single_op_head(&app.ctx).unwrap();
        assert_ne!(authorized_at, target, "the fixture must have moved");

        // A guard value that must survive, distinguishable from anything the
        // repository could produce.
        let previous = op_head_id('d');
        app.action_history
            .record("one".to_string(), op_head_id('a'), op_head_id('b'));
        app.action_history.last_op_head = Some(previous.clone());
        let could_undo = app.action_history.can_undo();

        let heads_dir = repo_root.join(".jj/repo/op_heads/heads");
        let start = authorized_at.to_string();
        app.ctx.set_phase_hook(move |_| {
            let Ok(entries) = std::fs::read_dir(&heads_dir) else {
                return; // already broken
            };
            let names: Vec<String> = entries
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            if names.len() == 1 && names[0] != start {
                std::fs::remove_dir_all(&heads_dir).unwrap();
                std::fs::write(&heads_dir, b"not a directory").unwrap();
            }
        });

        let effect = PendingHandoff::OpRestore {
            op_id: target,
            label: "one".to_string(),
            is_redo: false,
            authorize: Authorize::Observed(OpHeads::sorted_for_test(vec![authorized_at])),
        };
        run_effect(&mut app, effect);

        // The user is told *something* about the op head, though not
        // necessarily in the drain's own wording. The drain ends with
        // `refresh()`, which hits the same unreadable store and replaces the
        // status with its own report. That supersession is correct, so this
        // asserts the user is informed rather than pinning which of the two
        // messages won.
        let status = app.status.plain_text();
        assert!(
            status.contains("operation head"),
            "the failure must reach the user, since it cannot be acted on: {status}"
        );
        assert_eq!(
            app.action_history.last_op_head,
            Some(previous),
            "a read failure after a completed restore must preserve the guard — \
             assigning `None` erases it while the records remain, which is the \
             state that silently disarms the next `jj op restore`"
        );
        assert_ne!(
            app.action_history.can_undo(),
            could_undo,
            "and the restore itself succeeded, so its cursor move must stand"
        );
    }

    /// A TUI bookmark action passes a bare change id; a bookmark named like an
    /// id would capture it, so the action refuses.
    #[test]
    fn a_tui_bookmark_create_refuses_while_an_id_shaped_ref_exists() {
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &linked[0])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.refresh();
        let target = env
            .jj(
                &repo_root,
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    "@",
                    "--template",
                    "change_id",
                ],
            )
            .trim()
            .to_string();
        env.jj(
            &repo_root,
            &["bookmark", "create", "--revision", "@", &"k".repeat(32)],
        );
        run_effect(
            &mut app,
            PendingHandoff::BookmarkCreate {
                name: "zzshaped".to_string(),
                change_id: target,
            },
        );
        assert!(
            !env.jj(
                &repo_root,
                &["bookmark", "list", "--template", r#"self.name() ++ "\n""#]
            )
            .lines()
            .any(|name| name == "zzshaped"),
            "the bookmark must not have been created"
        );
        assert!(
            app.status.plain_text().contains("named like a revision id"),
            "the refusal must be visible: {}",
            app.status.plain_text()
        );
    }

    #[test]
    fn a_mutating_handoff_does_not_run_without_a_baseline() {
        // The drain is the last gate before the side effect, so nothing
        // downstream could notice that the operation had executed against a
        // repository whose state ji never established.
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let obs = linked[0].clone();
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &obs)],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        assert!(
            registered_workspaces(&env, &repo_root).contains(&"obs".to_string()),
            "the fixture must start registered, or the assertion below proves nothing"
        );

        let saved = make_op_head_unreadable(&repo_root);
        let effect = PendingHandoff::BookmarkCreate {
            name: "zzbaseline".to_string(),
            change_id: "@".to_string(),
        };
        run_effect(&mut app, effect);

        assert_eq!(app.dialog_open_block, Some(DialogBlock::OpHeadUnavailable));
        // Put the store back before asking jj anything: `jj workspace list`
        // fails outright while it is unreadable, so the registry check below
        // would report the breakage rather than the forget.
        restore_op_heads(&repo_root, &saved);
        assert!(
            !env.jj(
                &repo_root,
                &["bookmark", "list", "--template", r#"self.name() ++ "\n""#]
            )
            .lines()
            .any(|name| name == "zzbaseline"),
            "the bookmark must not have been created"
        );
        assert!(
            app.status.plain_text().contains("cannot proceed"),
            "the refusal must be visible: {}",
            app.status.plain_text()
        );

        // The exemption is intended: the read-only handoffs are how a user
        // rescues work from a repository that has gone wrong, so refusing them
        // over an unreadable op head would be a false refusal.
        let assessed = app
            .ctx
            .assess_workspace("obs", jujutsu::WorkspaceRoot::Resolved(&obs))
            .expect("assessment is possible")
            .expect("obs is attached");
        assert!(
            !PendingHandoff::SaveAllDiffs {
                commit_id: String::new(),
                ws: assessed,
                items: vec![],
                skipped_directories: vec![],
            }
            .mutates_repository()
        );
    }

    #[test]
    fn a_queued_forget_is_dispatched_by_the_drain() {
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        let obs = linked[0].clone();
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &obs)],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        dangle(&obs);
        app.reassess_workspaces();
        assert!(app.broken.contains_key("obs"), "the fixture must be broken");
        assert!(
            registered_workspaces(&env, &repo_root).contains(&"obs".to_string()),
            "and still registered, or the final assertion proves nothing"
        );

        let effect = PendingHandoff::WorkspaceForget {
            pending: PendingForget {
                name: "obs".to_string(),
                path: obs,
                reason: "dangling".to_string(),
            },
        };
        // The drain takes the effect by value, so nothing is left queued.
        run_effect(&mut app, effect);

        assert!(
            !registered_workspaces(&env, &repo_root).contains(&"obs".to_string()),
            "a broken workspace must actually be forgotten, not merely queued"
        );
        assert!(
            app.status.plain_text().is_empty(),
            "a successful forget says nothing: {}",
            app.status.plain_text()
        );
    }

    #[test]
    fn a_broken_row_forget_spares_a_foreign_gitlink() {
        use std::fs;
        for after_confirmation in [false, true] {
            let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
            let obs = linked[0].clone();
            let other = env.path().join("foreign-repo");
            fs::create_dir(&other).unwrap();
            env.jj(&other, &["git", "init", "--colocate"]);
            fs::remove_dir_all(obs.join(".jj")).unwrap();
            let mut app = app_over_env(
                &root,
                vec![ws_at("obs", &obs)],
                jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
            );
            let replace = || {
                fs::rename(&obs, env.path().join("saved-obs")).unwrap();
                env.jj(
                    &other,
                    &[
                        "workspace",
                        "add",
                        "--revision",
                        "@-",
                        "--name",
                        "foreign",
                        obs.to_str().unwrap(),
                    ],
                );
            };
            if !after_confirmation {
                replace();
            }
            app.reassess_workspaces();
            let pending = PendingForget {
                name: "obs".into(),
                path: obs.clone(),
                reason: "broken".into(),
            };
            let release = hold_next_job();
            let tui = press(
                Tui::starting_in(app, Mode::ConfirmForget(pending)),
                KeyCode::Char('y'),
            );
            if after_confirmation {
                assert_eq!(running(&tui), Some("Forgetting workspace"));
                replace();
            }
            drop(release);
            let tui = await_job(tui);
            let text = tui.app().status.plain_text();
            assert!(
                text.contains("move it away first") && text.contains("jj workspace forget obs"),
                "{text}"
            );
            assert!(obs.join(".git").is_file());
            assert_eq!(
                fs::read_dir(other.join(".git/worktrees")).unwrap().count(),
                1
            );
            assert!(registered_workspaces(&env, &root).contains(&"obs".to_string()));
        }
    }

    #[test]
    fn forgetting_our_own_broken_colocated_workspace_proceeds() {
        use std::fs;
        let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
        let obs = &linked[0];
        env.jj(&root, &["git", "colocation", "enable"]);
        env.jj(obs, &["git", "colocation", "enable"]);
        assert!(obs.join(".git").is_file());
        fs::remove_dir_all(obs.join(".jj")).unwrap();
        let mut app = app_over_env(
            &root,
            vec![ws_at("obs", obs)],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.reassess_workspaces();
        assert!(matches!(
            app.broken.get("obs"),
            Some(workspace_link::WorkspaceIssue::Unlinked(
                workspace_link::LinkBreak::NoJjDir
            ))
        ));
        let pending = PendingForget {
            name: "obs".into(),
            path: obs.clone(),
            reason: "NoJjDir".into(),
        };
        let tui = press(
            Tui::starting_in(app, Mode::ConfirmForget(pending)),
            KeyCode::Char('y'),
        );
        let _tui = await_job(tui);
        assert!(!obs.join(".git").exists());
        assert!(!registered_workspaces(&env, &root).contains(&"obs".to_string()));
        assert!(!root.join(".git/worktrees").exists());
    }

    /// `n` on the selected row, in a fresh session over `app`: the status it
    /// leaves and the mode it installs.
    fn open_create(app: App) -> Tui {
        press(Tui::new(app), KeyCode::Char('n'))
    }

    #[test]
    fn create_refuses_to_open_from_a_source_that_is_not_ours() {
        // The command layer refuses too, which is what makes the refusal
        // binding for the CLI. This check is the second line: the user finds out
        // before filling in a dialog rather than after confirming it.
        let (_tmp, repo_root, linked) = linked_repo(1);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        app.workspace_list.select_by_name("obs");
        dangle(&linked[0]);

        let tui = open_create(app);
        assert!(matches!(tui.mode(), Mode::List), "the dialog does not open");
        let shown = tui.app().status.plain_text();
        assert!(
            shown.contains("cannot create from the source workspace"),
            "unexpected status: {shown}"
        );
        assert!(
            shown.contains("names a path that does not exist"),
            "the cause must be named: {shown}"
        );
        assert!(
            shown.contains("`jj workspace forget obs`"),
            "the repair must name the workspace: {shown}"
        );

        // A row jj could not resolve keeps jj's own diagnostic. Assessing its
        // (empty) path instead would relabel it `MissingRoot { root: "" }` and
        // replace the only explanation the user has.
        let mut orphan = ws_at("obs", Path::new(""));
        orphan.root_diagnostic = Some("Failed to resolve workspace root: zzsentinel".to_string());
        let mut orphan_app = app_over(&repo_root, vec![orphan]);
        orphan_app.workspace_list.select_by_name("obs");
        let tui = open_create(orphan_app);
        assert!(matches!(tui.mode(), Mode::List));
        let shown = tui.app().status.plain_text();
        assert!(
            shown.contains("zzsentinel"),
            "jj's own diagnostic must survive: {shown}"
        );
        assert!(
            !shown.contains("is missing"),
            "and must not be relabelled as a missing root: {shown}"
        );

        // Indeterminate fails closed too, and blocks rather than claiming the
        // workspace is broken.
        loop_repo_entry(&linked[0]);
        let mut app = app_over(&repo_root, vec![ws_at("obs", &linked[0])]);
        app.workspace_list.select_by_name("obs");
        let tui = open_create(app);
        assert!(matches!(tui.mode(), Mode::List));
        assert_eq!(
            tui.app().dialog_open_block,
            Some(DialogBlock::AttachmentUndetermined)
        );
        let shown = tui.app().status.plain_text();
        assert!(
            shown.contains("could not be determined"),
            "unexpected status: {shown}"
        );
    }

    /// Create runs from the workspace the dialog was opened on, and the
    /// command layer refuses when that workspace stopped being the one the
    /// user chose: here it is forgotten from outside while the dialog is open.
    #[test]
    fn create_runs_from_the_source_it_opened_on() {
        let (env, root, _) = jj_repo_with_workspaces(&["obs"]);
        let session = || {
            let mut app = app_over_env(
                &root,
                vec![],
                jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
            );
            app.refresh();
            app.config.workspace_path = format!("{}/{{{{ bookmark }}}}", env.path().display());
            app.workspace_list.select_by_name("obs");
            app
        };

        let mut tui = open_create(session());
        assert!(matches!(tui.mode(), Mode::Create(_)), "`n` opens Create");
        for c in "feat".chars() {
            tui = press(tui, KeyCode::Char(c));
        }
        let tui = press(tui, KeyCode::Enter);
        assert_eq!(running(&tui), Some("Creating workspace"));
        let tui = await_job(tui);
        assert!(
            registered_workspaces(&env, &root).contains(&"feat".to_string()),
            "{}",
            tui.app().status.plain_text()
        );
        assert_ne!(
            tui.app().status.marker_level(),
            Some(StatusLevel::Error),
            "{}",
            tui.app().status.plain_text()
        );

        // The same journey, with `obs` forgotten while the dialog is open.
        let mut tui = open_create(session());
        for c in "late".chars() {
            tui = press(tui, KeyCode::Char(c));
        }
        env.jj(&root, &["workspace", "forget", "obs"]);
        // The poll sees the operation and rebuilds the list under the open
        // dialog, so the selection is no longer `obs`.
        let tui = tui.tick(Tick::OpHeadsMoved);
        assert!(matches!(tui.mode(), Mode::Create(_)));
        assert_ne!(selected_name(&tui), "obs");
        let tui = press(tui, KeyCode::Enter);
        let tui = await_job(tui);
        let status = tui.app().status.plain_text();
        assert!(status.contains("no longer registered"), "{status}");
        assert!(!registered_workspaces(&env, &root).contains(&"late".to_string()));
    }

    /// A real repository whose config carries one `[pre-start]` hook, or none,
    /// with the approval store moved under the fixture: empty, or already
    /// holding that hook. From here the tests act as a user does: `n`, a name,
    /// and a confirming key.
    ///
    /// The path template is absolute, so the path never depends on the process
    /// `HOME` that the `n` handler reads. The App is configured before it is
    /// wrapped; after that, only events reach it.
    fn create_fixture(hook: bool, approved: bool) -> (TestEnv, PathBuf, PathBuf, Tui) {
        let (env, root, _) = jj_repo_with_workspaces(&[]);
        let app = app_over_env(
            &root,
            vec![],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        let (store, app) = create_app(&env, app, hook, approved);
        (env, root, store, Tui::starting_in(app, Mode::List))
    }

    /// [`create_fixture`]'s configuration, applied to `app`: the store's
    /// path and the configured `App`.
    fn create_app(env: &TestEnv, mut app: App, hook: bool, approved: bool) -> (PathBuf, App) {
        app.refresh();
        app.config.workspace_path = format!("{}/{{{{ bookmark }}}}", env.path().display());
        let store = env.tmp_dir().join("approvals.toml");
        if hook {
            app.config
                .pre_start
                .insert("probe".to_string(), "true".to_string());
            let identity = approvals::repo_identity(&app.ctx).unwrap();
            let mut stored = approvals::Approvals::default();
            if approved {
                stored.approve(&identity, ["true".to_string()]);
                approvals::save(&stored, &store).unwrap();
            }
            app.approval_state = Some(ApprovalState {
                identity,
                store: store.clone(),
                unusable: None,
            });
        }
        (store, app)
    }

    fn press(tui: Tui, code: KeyCode) -> Tui {
        tui.handle_event(Event::Key(key(code)))
    }

    /// `n`, the bookmark name, then `Enter`: the whole Create confirmation.
    fn confirm_create(tui: Tui, bookmark: &str) -> Tui {
        let mut tui = press(tui, KeyCode::Char('n'));
        assert!(matches!(tui.mode(), Mode::Create(_)), "`n` opens Create");
        for c in bookmark.chars() {
            tui = press(tui, KeyCode::Char(c));
        }
        press(tui, KeyCode::Enter)
    }

    /// The screen as the loop would draw it, one string per row.
    fn screen_rows(tui: &mut Tui, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| tui.render(frame)).unwrap();
        let buf = terminal.backend().buffer();
        buf.content()
            .chunks(buf.area.width as usize)
            .map(|row| row.iter().map(ratatui::buffer::Cell::symbol).collect())
            .collect()
    }

    fn store_approves(store: &Path, identity: &str) -> bool {
        store.exists()
            && approvals::load(store)
                .unwrap()
                .is_approved(identity, "true")
    }

    #[test]
    fn confirming_create_with_an_unapproved_hook_shows_the_approval_modal() {
        let (_env, _root, _store, tui) = create_fixture(true, false);
        let mut tui = await_job(confirm_create(tui, "feat"));
        assert!(
            matches!(tui.mode(), Mode::ApproveHooks(_)),
            "the approval modal must be the next mode"
        );
        assert!(tui.pending().is_none(), "nothing runs before approval");
        assert!(
            screen_rows(&mut tui, 120, 40)
                .iter()
                .any(|row| row.contains("unapproved hook command")),
            "the modal must be drawn"
        );
    }

    /// Approving the modal with `approve_key` runs the creation and remembers
    /// the approval.
    fn approve_and_create(approve_key: KeyCode) {
        let (env, root, store, tui) = create_fixture(true, false);
        let identity = tui.app().approval_state.as_ref().unwrap().identity.clone();
        let tui = await_job(confirm_create(tui, "feat"));
        assert!(
            matches!(tui.mode(), Mode::ApproveHooks(_)),
            "the approval modal must be the next mode"
        );
        let tui = press(tui, approve_key);
        assert_eq!(
            running(&tui),
            Some("Creating workspace"),
            "approving runs the creation"
        );
        let tui = await_job(tui);
        assert!(
            registered_workspaces(&env, &root).contains(&"feat".to_string()),
            "the workspace is created: {}",
            tui.app().status.plain_text()
        );
        assert!(store_approves(&store, &identity), "the approval is stored");
    }

    #[test]
    fn approving_with_enter_creates_and_persists() {
        approve_and_create(KeyCode::Enter);
    }

    #[test]
    fn approving_with_y_creates_and_persists() {
        approve_and_create(KeyCode::Char('y'));
    }

    /// The Create confirmation's checks, the approval gate included, run in
    /// its job: an unapproved hook is asked about only after it.
    #[test]
    fn an_approval_needing_create_asks_after_its_job() {
        let (_env, _root, _store, tui) = create_fixture(true, false);
        let release = hold_next_job();
        let tui = confirm_create(tui, "feat");
        assert_eq!(running(&tui), Some("Creating workspace"));
        drop(release);
        let tui = await_job(tui);
        assert!(
            matches!(tui.mode(), Mode::ApproveHooks(_)),
            "the approval modal follows the job"
        );
    }

    /// `default` goes stale while a hook-free Create's job is held: the job's
    /// staleness probe stops it before anything is created, and the alert
    /// shows.
    #[test]
    fn a_create_whose_default_went_stale_stops_at_its_probe() {
        let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
        std::fs::write(root.join("f"), "v1\n").unwrap();
        env.jj(&root, &["status"]);
        let mut app = app_over_env(
            &root,
            vec![],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.refresh();
        app.config.workspace_path = format!("{}/{{{{ bookmark }}}}", env.path().display());
        app.workspace_list.select_by_name("default");
        let release = hold_next_job();
        let tui = confirm_create(Tui::starting_in(app, Mode::List), "feat");
        assert_eq!(running(&tui), Some("Creating workspace"));
        // Rewritten from a sibling: `default`'s working copy is now stale.
        std::fs::write(linked[0].join("f"), "v2\n").unwrap();
        env.jj(&linked[0], &["status"]);
        env.jj(
            &linked[0],
            &["restore", "--from", "@", "--into", "default@", "f"],
        );
        drop(release);
        let tui = await_job(tui);
        assert!(
            matches!(tui.mode(), Mode::StaleAlert),
            "the alert shows: {}",
            tui.app().status.plain_text()
        );
        // Listed from `obs`: jj refuses to run in the stale `default`.
        assert!(
            !registered_workspaces(&env, &linked[0]).contains(&"feat".to_string()),
            "nothing is created"
        );
    }

    /// Each Create's job reads the approval store, so a hook approved for
    /// one creation is not asked about at the next one in the same session.
    #[test]
    fn an_approval_persisted_this_session_is_not_asked_about_again() {
        let (env, root, _store, tui) = create_fixture(true, false);
        let tui = await_job(confirm_create(tui, "feat"));
        assert!(matches!(tui.mode(), Mode::ApproveHooks(_)));
        let tui = await_job(press(tui, KeyCode::Enter));
        assert!(registered_workspaces(&env, &root).contains(&"feat".to_string()));
        let tui = await_job(confirm_create(tui, "second"));
        assert!(
            matches!(tui.mode(), Mode::List),
            "no second question: {}",
            tui.app().status.plain_text()
        );
        assert!(registered_workspaces(&env, &root).contains(&"second".to_string()));
    }

    /// A store that cannot be read refuses the creation, every time it is
    /// asked: an unreadable store never authorizes a hook.
    #[test]
    fn an_unreadable_approval_store_keeps_failing_closed() {
        let (env, root, store, mut tui) = create_fixture(true, false);
        std::fs::write(&store, "not = [valid").unwrap();
        for name in ["feat", "again"] {
            tui = await_job(confirm_create(tui, name));
            assert!(matches!(tui.mode(), Mode::List), "{name}: no modal");
            assert_eq!(
                tui.app().status.marker_level(),
                Some(StatusLevel::Error),
                "{name}: {}",
                tui.app().status.plain_text()
            );
            assert!(!registered_workspaces(&env, &root).contains(&name.to_string()));
        }
    }

    /// `default` goes stale while the approval modal is open: the approval's
    /// job refuses at the involved snapshots, before the approval is
    /// persisted or anything is created.
    #[test]
    fn a_default_gone_stale_under_the_approval_modal_persists_nothing() {
        let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
        std::fs::write(root.join("f"), "v1\n").unwrap();
        env.jj(&root, &["status"]);
        let mut app = app_over_env(
            &root,
            vec![],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.refresh();
        app.config.workspace_path = format!("{}/{{{{ bookmark }}}}", env.path().display());
        app.config
            .pre_start
            .insert("probe".to_string(), "true".to_string());
        let store = env.tmp_dir().join("approvals.toml");
        let identity = approvals::repo_identity(&app.ctx).unwrap();
        app.approval_state = Some(ApprovalState {
            identity: identity.clone(),
            store: store.clone(),
            unusable: None,
        });
        app.workspace_list.select_by_name("obs");
        let tui = await_job(confirm_create(Tui::starting_in(app, Mode::List), "feat"));
        assert!(matches!(tui.mode(), Mode::ApproveHooks(_)));
        // Rewritten from the source, keeping its name, root, `.jj` and change.
        std::fs::write(linked[0].join("f"), "v2\n").unwrap();
        env.jj(&linked[0], &["status"]);
        env.jj(
            &linked[0],
            &["restore", "--from", "@", "--into", "default@", "f"],
        );
        let tui = await_job(press(tui, KeyCode::Enter));
        let status = tui.app().status.plain_text();
        assert!(status.contains("workspace default"), "{status}");
        assert!(status.contains("is stale"), "{status}");
        assert!(!store_approves(&store, &identity), "nothing is persisted");
        assert!(
            !registered_workspaces(&env, &linked[0]).contains(&"feat".to_string()),
            "nothing is created"
        );
        assert!(
            matches!(tui.mode(), Mode::StaleAlert),
            "the typed refusal is an observation: the alert shows"
        );
    }

    /// A Create form over the fixture's `default`, as `n` would open it.
    fn create_form_over(env: &TestEnv, root: &Path) -> CreateForm {
        let change_id = env.jj(
            root,
            &[
                "log",
                "--no-graph",
                "--revisions",
                "@",
                "--template",
                "change_id",
            ],
        );
        let mut dialog = CreateDialog::new();
        dialog.reset(
            "{{ bookmark }}",
            "repo",
            "@",
            "/home/user",
            "/workspaces/repo",
        );
        CreateForm {
            dialog,
            source: commands::create::SourceExpectation::capture("default", root, &change_id)
                .unwrap(),
        }
    }

    /// A refusal that returns to the Create form leaves its reason readable:
    /// the form draws above the status lines, at the terminal size most
    /// people run, and a click maps through the same area.
    #[test]
    fn a_refusal_returned_to_the_form_stays_readable_at_80_by_24() {
        let (env, root, _) = jj_repo_with_workspaces(&[]);
        let mut app = app_over_env(
            &root,
            vec![ws_at("default", &root)],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.refresh();
        let mut form = create_form_over(&env, &root);
        form.dialog.next_field();
        assert_eq!(form.dialog.focus_label(), "Message");
        // An unwind report's shape: the reason first, then its steps.
        let status = std::iter::once("zzreason: Revision `x` doesn't exist".to_string())
            .chain((1..7).map(|i| format!("unwind step {i}")))
            .collect::<Vec<_>>()
            .join("\n");
        app.set_status(status, StatusLevel::Error);
        let mut tui = Tui::starting_in(app, Mode::Create(form));
        let rows = screen_rows(&mut tui, 80, 24);
        // The whole line: its first columns lie left of the dialog either way.
        assert!(
            rows.iter()
                .any(|row| row.contains("zzreason: Revision `x` doesn't exist")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("Create Workspace")),
            "{rows:#?}"
        );

        // The dialog sits in the 17 rows above the status: its Bookmark row
        // is row 7, its value column 21.
        let bookmark = rows[7]
            .find("Bookmark:")
            .expect("the Bookmark row is row 7");
        assert!(bookmark > 0, "{rows:#?}");
        let click = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 21,
            row: 7,
            modifiers: KeyModifiers::NONE,
        };
        let tui = tui.handle_event(Event::Mouse(click));
        let Mode::Create(form) = tui.mode() else {
            panic!("the form stays open");
        };
        assert_eq!(
            form.dialog.focus_label(),
            "Bookmark",
            "the click lands where it was drawn"
        );
    }

    /// The settling of a creation refused for a value the form can fix, with
    /// `default` stale on disk, fresh, or unreadable, and an alert already
    /// pending or not: the stale alert takes the form's place exactly when
    /// the refresh leaves one due.
    #[test]
    fn a_fixable_refusal_with_default_stale_shows_the_alert() {
        for (case, stale_on_disk, pending, unreadable, alert) in [
            ("stale on disk", true, false, false, true),
            ("fresh", false, false, false, false),
            ("pending, then observed fresh", false, true, false, false),
            ("unreadable", false, false, true, false),
            ("pending and unreadable", false, true, true, true),
        ] {
            let (env, root, linked) = jj_repo_with_workspaces(&["obs"]);
            let mut app = app_over_env(
                &root,
                vec![ws_at("default", &root), ws_at("obs", &linked[0])],
                jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
            );
            app.refresh();
            let form = create_form_over(&env, &root);
            if stale_on_disk {
                races::make_stale(&env, &root, &linked[0], "default");
            }
            if pending {
                app.stale = true;
                app.stale_alert_due = true;
            }
            let saved = unreadable.then(|| make_op_head_unreadable(&root));
            let next = effect::apply(
                &mut app,
                effect::create_refusal_reopening(form, "workspace 'feat' already exists"),
            );
            if let Some(saved) = saved {
                restore_op_heads(&root, &saved);
            }
            let next = next.expect("a mode is installed");
            if alert {
                assert!(matches!(next, Mode::StaleAlert), "{case}");
            } else {
                assert!(matches!(next, Mode::Create(_)), "{case}");
            }
        }
    }

    #[test]
    fn confirming_create_with_approved_hooks_skips_the_modal() {
        let (_env, _root, _store, tui) = create_fixture(true, true);
        let release = hold_next_job();
        let tui = confirm_create(tui, "feat");
        assert_eq!(running(&tui), Some("Creating workspace"));
        drop(tui);
        drop(release);
    }

    #[test]
    fn confirming_create_without_hooks_queues_directly() {
        let (_env, _root, _store, tui) = create_fixture(false, false);
        let release = hold_next_job();
        let tui = confirm_create(tui, "feat");
        assert_eq!(running(&tui), Some("Creating workspace"));
        drop(tui);
        drop(release);
    }

    #[test]
    fn enter_resolves_the_destination_against_the_registry_not_the_cached_row() {
        // A workspace whose directory was deleted shows an empty path and jj's
        // `<Error…>` diagnostic. Restoring it repairs the registry answer
        // *without moving the op head*, and the TUI rebuilds its list on op-head
        // movement, so a selection taken from the cached row would keep
        // refusing a destination that is now reachable, with no way to
        // clear it short of restarting.
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs"]);
        // The stale row selected, in a fresh session: a requested switch ends
        // the session, so each answer needs its own.
        let session = || {
            let mut stale_row = ws_at("obs", Path::new(""));
            stale_row.root_diagnostic = Some("Failed to resolve workspace root: gone".to_string());
            let mut app = app_over_env(
                &repo_root,
                vec![stale_row],
                jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
            );
            app.workspace_list.select_by_name("obs");
            Tui::new(app)
        };

        let tui = press(session(), KeyCode::Enter);

        match tui.app().action {
            Some(Action::SwitchTo(ref target)) => {
                assert_eq!(target.name, "obs");
                assert_eq!(target.dir.operational_path(), linked[0]);
                assert!(target.issue.is_none());
            }
            _ => panic!(
                "expected a switch destination; status: {}",
                tui.app().status.plain_text()
            ),
        }

        // And a destination that really is gone is still refused.
        std::fs::remove_dir_all(&linked[0]).unwrap();
        let tui = press(session(), KeyCode::Enter);
        assert!(tui.app().action.is_none());
        assert!(
            tui.app()
                .status
                .plain_text()
                .contains("destination unavailable"),
            "unexpected status: {}",
            tui.app().status.plain_text()
        );
    }

    #[test]
    fn forgetting_stays_reachable_while_another_workspace_is_undetermined() {
        // Forgetting is the repair route for a broken workspace, so an
        // unrelated workspace ji cannot classify must not strand it with a
        // marker, a diagnostic and no way to act on it. Driven through the real
        // `x` handler, `refresh()` included, so what is pinned is the ordering
        // of its gates rather than a hand-assembled state.
        let (env, repo_root, linked) = jj_repo_with_workspaces(&["obs", "other"]);
        let mut app = app_over_env(
            &repo_root,
            vec![ws_at("obs", &linked[0]), ws_at("other", &linked[1])],
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        );
        app.workspace_list.select_by_name("obs");
        let pointer = dangle(&linked[0]);
        loop_repo_entry(&linked[1]);

        let tui = press(Tui::starting_in(app, Mode::List), KeyCode::Char('x'));

        assert_eq!(
            tui.app().dialog_open_block,
            Some(DialogBlock::AttachmentUndetermined),
            "the unrelated workspace still blocks mutating dialogs"
        );
        assert!(
            matches!(tui.mode(), Mode::ConfirmForget(pending) if pending.name == "obs"),
            "the broken row's forget prompt must still open"
        );

        // The close dialog, which the block does protect, stays refused.
        let tui = press(tui, KeyCode::Esc);
        assert!(matches!(tui.mode(), Mode::List), "`Esc` cancels");
        repair(&linked[0], &pointer);
        let tui = press(tui, KeyCode::Char('x'));
        assert!(matches!(tui.mode(), Mode::List));
        assert!(
            tui.app().status.plain_text().contains("retry"),
            "unexpected status: {}",
            tui.app().status.plain_text()
        );
    }

    #[test]
    fn each_modal_footer_reads_as_specified() {
        for (footer, text, role, available) in [
            (
                approve_hooks_footer(),
                "  y/Enter  approve and create   n/Esc  back",
                KeyRole::Proceed,
                true,
            ),
            (
                forget_footer(),
                "  y  forget   n/Esc  cancel",
                KeyRole::Proceed,
                true,
            ),
            (
                remove_files_footer(),
                "  y  remove   n/Esc  keep",
                KeyRole::Destroy,
                true,
            ),
            (
                restore_footer(),
                "  Enter  confirm   Esc  cancel",
                KeyRole::Proceed,
                true,
            ),
            (
                config_warning_footer(false),
                "  Enter  continue   Esc  cancel",
                KeyRole::Proceed,
                true,
            ),
            (
                config_warning_footer(true),
                "  Enter  continue   Esc  back",
                KeyRole::Proceed,
                false,
            ),
            (
                stale_alert_footer(),
                "  r  resolve   q/Esc  exit",
                KeyRole::Proceed,
                true,
            ),
        ] {
            assert_eq!(footer.text(), text);
            assert_eq!(footer.main().role, role, "{text}");
            assert_eq!(footer.main().available, available, "{text}");
        }
    }

    #[test]
    fn remove_files_ignores_unlisted_keys() {
        let (_env, _root, dir, tui) = removal_prompt();
        let mut tui = tui;
        for code in [KeyCode::Char('x'), KeyCode::Enter, KeyCode::Tab] {
            tui = press(tui, code);
            assert!(
                matches!(tui.mode(), Mode::ConfirmRemoveFiles(_)),
                "{code:?} is ignored"
            );
        }
        let tui = await_job(press(tui, KeyCode::Esc));
        assert!(
            !matches!(tui.mode(), Mode::ConfirmRemoveFiles(_)),
            "Esc keeps the files"
        );
        assert!(dir.is_dir(), "the files are kept");
    }

    #[test]
    fn forget_ignores_unlisted_keys() {
        let (_env, root, _) = jj_repo_with_workspaces(&["obs"]);
        let app = app_over(&root, vec![ws_at("default", &root)]);
        let pending = PendingForget {
            name: "obs".to_string(),
            path: root.join("missing"),
            reason: "its .jj is gone".to_string(),
        };
        let mut tui = Tui::starting_in(app, Mode::ConfirmForget(pending));
        for code in [KeyCode::Char('x'), KeyCode::Enter, KeyCode::Tab] {
            tui = press(tui, code);
            assert!(
                matches!(tui.mode(), Mode::ConfirmForget(_)),
                "{code:?} is ignored"
            );
        }
        let tui = press(tui, KeyCode::Char('n'));
        assert!(matches!(tui.mode(), Mode::List), "`n` cancels");
    }

    #[test]
    fn the_forget_prompt_names_what_it_drops_and_what_it_leaves() {
        let app = app_with_revisions();
        let pending = PendingForget {
            name: "zzobs".to_string(),
            path: PathBuf::from("/zzsomewhere/obs"),
            reason: "zzits repository pointer names a path that does not exist".to_string(),
        };
        let mut tui = Tui::starting_in(app, Mode::ConfirmForget(pending));

        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| tui.render(frame)).unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();

        assert!(rendered.contains("Forget workspace?"));
        assert!(rendered.contains("zzobs"));
        assert!(rendered.contains("/zzsomewhere/obs"));
        assert!(rendered.contains("zzits repository pointer"));
        assert!(rendered.contains("Files on disk are NOT touched"));
        assert!(rendered.contains("cancel"));
    }

    /// Foreground color of the first cell of the first occurrence of `needle` in
    /// the rendered buffer. Matched cell-by-cell so multi-byte border glyphs
    /// don't offset the match.
    fn find_fg(buf: &ratatui::buffer::Buffer, needle: &str) -> Option<Color> {
        find_cell(buf, needle).map(|cell| cell.fg)
    }

    /// The background of the first cell of `needle`'s first occurrence.
    fn find_bg(buf: &ratatui::buffer::Buffer, needle: &str) -> Option<Color> {
        find_cell(buf, needle).map(|cell| cell.bg)
    }

    /// The first cell of `needle`'s first occurrence, row by row.
    fn find_cell<'b>(
        buf: &'b ratatui::buffer::Buffer,
        needle: &str,
    ) -> Option<&'b ratatui::buffer::Cell> {
        let width = buf.area.width as usize;
        let needle: Vec<char> = needle.chars().collect();
        if needle.is_empty() {
            return None;
        }
        for row in buf.content().chunks(width) {
            if row.len() < needle.len() {
                continue;
            }
            for start in 0..=(row.len() - needle.len()) {
                let hit = needle
                    .iter()
                    .enumerate()
                    .all(|(j, &ch)| row[start + j].symbol().chars().eq(std::iter::once(ch)));
                if hit {
                    return Some(&row[start]);
                }
            }
        }
        None
    }

    #[test]
    fn status_message_and_marker_share_level_color() {
        let cases = [
            (StatusLevel::Error, Color::Red, "zzsentinelerror"),
            (StatusLevel::Warning, Color::Yellow, "zzsentinelwarn"),
            (StatusLevel::Info, Color::LightBlue, "zzsentinelinfo"),
            (StatusLevel::Success, Color::LightGreen, "zzsentinelok"),
        ];
        for (level, color, sentinel) in cases {
            let mut app = app_with_revisions();
            app.set_status(sentinel.to_string(), level);
            let backend = TestBackend::new(120, 40);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|frame| app.draw(frame, &Mode::List)).unwrap();
            let buf = terminal.backend().buffer();
            assert_eq!(
                find_fg(buf, sentinel),
                Some(color),
                "status message color for {level:?}"
            );
            assert_eq!(
                find_bg(buf, "STATUS:"),
                Some(color),
                "status block background for {level:?}"
            );
            assert_eq!(
                find_fg(buf, "STATUS:"),
                Some(Color::Black),
                "status block text for {level:?}"
            );
        }
    }

    mod colocation;
    mod journeys;
    mod races;
    mod scenario;
    mod table;
    mod worker;

    #[test]
    fn mixed_stack_keeps_per_message_color_and_most_severe_marker() {
        let mut app = app_with_revisions();
        app.set_status("zzgreenmsg".to_string(), StatusLevel::Success);
        app.append_status("zzredmsg".to_string(), StatusLevel::Error);
        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame, &Mode::List)).unwrap();
        let buf = terminal.backend().buffer();
        // Each message keeps its own color; the Success line is not dropped.
        assert_eq!(find_fg(buf, "zzgreenmsg"), Some(Color::LightGreen));
        assert_eq!(find_fg(buf, "zzredmsg"), Some(Color::Red));
        // The single status block follows the most-severe level present.
        assert_eq!(find_bg(buf, "STATUS:"), Some(Color::Red));
    }
}
