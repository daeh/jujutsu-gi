//! A queued effect, in two halves: [`execute`] runs it with no `App`, on a
//! worker thread (or, for Split, on the UI thread with the terminal handed
//! over), and [`apply`] settles what it returned on the UI thread.
//!
//! The split is what lets an operation run while the screen stays drawn:
//! everything that talks to jj or the filesystem is in `execute`, and
//! everything that touches the session (history, the lists, the next mode, the
//! status) is in `apply`.

use super::{
    App, Authorize, BookmarksSubject, CloseDialog, CreateChecked, CreateForm, DialogBlock, Gate,
    LeftPanel, Mode, Operation, PendingApproval, PendingHandoff, RemovePrompt, StaleRead,
    StatusLevel, SyncDialog, check_create, close_effect, dialog_common, gate_close, gate_sync,
    post_close_action, revalidate_forget, stale_sequence_status, stale_update_status, sync_effect,
    update_stale_dialog,
};
use crate::jujutsu::OpHeadId;
use crate::mutation_rev::MutationRev;
use crate::{approvals, commands, jj_utils, jujutsu, operations, workspace_link};

/// One status message an effect reports.
struct Notice {
    text: String,
    level: StatusLevel,
    /// Drawn shortened when long: an operation's warnings, which can list
    /// many files.
    shortened: bool,
}

/// The status lines an effect reports, published only after its settling
/// work, so a refresh cannot overwrite them.
#[derive(Default)]
pub(super) struct Notices(Vec<Notice>);

impl Notices {
    /// Replace everything reported so far.
    fn set(&mut self, text: String, level: StatusLevel) {
        self.0.clear();
        self.append(text, level);
    }

    fn append(&mut self, text: String, level: StatusLevel) {
        self.0.push(Notice {
            text,
            level,
            shortened: false,
        });
    }

    /// Report an operation's warnings after what was reported so far, each as
    /// its own message, so one cannot run into the next on a single row.
    fn append_warnings(&mut self, warnings: &[String]) {
        self.0.extend(warnings.iter().map(|warning| Notice {
            text: warning.clone(),
            level: StatusLevel::Warning,
            shortened: true,
        }));
    }

    /// [`Self::append_warnings`], replacing everything reported so far. An
    /// empty list replaces nothing.
    fn set_warnings(&mut self, warnings: &[String]) {
        if warnings.is_empty() {
            return;
        }
        self.0.clear();
        self.append_warnings(warnings);
    }

    fn log_err<T, E: std::fmt::Display>(&mut self, result: Result<T, E>, context: &str) {
        if let Err(e) = result {
            self.append(format!("{context}: {e}"), StatusLevel::Error);
        }
    }
}

/// What an effect left for the action history.
struct History {
    label: String,
    pre: Option<OpHeadId>,
    post: Option<OpHeadId>,
}

/// The session-side work an effect's result calls for.
enum After {
    /// The common post-sequence; the mode under the overlay stays.
    Settle,
    /// Stopped at its confirm-time checks, before the operation: the list,
    /// with no refresh, and a block if the checks could not determine an
    /// attachment.
    Stopped {
        block: Option<DialogBlock>,
    },
    /// A confirmation's freshness gate found the repository moved: the
    /// dialog is refreshed in place and shown again for a fresh confirm.
    RefreshDialog(Reopen),
    /// A confirmation's gate refused; the dialog is shown again with the
    /// reason in its notice, refreshing nothing.
    Reopen(Reopen),
    /// A Create confirmation's probe found `default` stale: the alert,
    /// before anything is persisted or created.
    StaleStop,
    /// A Create confirmation needs these hooks approved first.
    AskApproval(PendingApproval),
    /// The post-sequence, then the list.
    List,
    /// No baseline could be read; nothing ran and nothing is refreshed.
    NoBaseline,
    /// The undo/redo authorization does not hold; ask, refreshing nothing.
    ConfirmAgain {
        is_redo: bool,
    },
    /// An undo/redo restored: move the history cursor, then re-enter the op
    /// log.
    Undone {
        is_redo: bool,
        head: Option<OpHeadId>,
    },
    EnterOpLog,
    /// The default workspace's update: `Ok` clears the stale state, `Err`
    /// keeps the error for the alert.
    StaleSequence(Result<(), String>),
    WorkspaceStale {
        updated: bool,
        default: bool,
    },
    Bookmarks(BookmarksSubject),
    /// A creation settled: the new workspace's name to select, or, for a
    /// creation refused over a value the form can change, the form to show
    /// again after the refresh.
    Create {
        created: Option<String>,
        reopen: Option<CreateForm>,
    },
    Closed {
        name: String,
        remove: Option<workspace_link::RetainedDir>,
        closes_current: bool,
    },
}

/// A dialog a confirmation's job hands back.
pub(super) enum Reopen {
    Sync(SyncDialog),
    Close(CloseDialog, Operation),
    /// The Create form, for a refusal over one of its values; the reason is
    /// in the status, not the dialog.
    Create(CreateForm),
}

impl Reopen {
    fn into_mode(self) -> Mode {
        match self {
            Self::Sync(dialog) => Mode::Sync(dialog),
            Self::Close(dialog, _) => Mode::Close(dialog),
            Self::Create(form) => Mode::Create(form),
        }
    }
}

/// What [`execute`] hands back for [`apply`].
pub(super) struct EffectOutput {
    /// What a confirmation's staleness probe read, recorded before anything
    /// else.
    observed: Option<StaleRead>,
    /// The job was refused with the typed error for a stale `default`, at
    /// its checks or at execution: an observation, recorded before the
    /// settling work, so the refresh's own probe can still clear it.
    refused_stale_default: bool,
    notices: Notices,
    history: Option<History>,
    after: After,
}

fn stopped(notices: Notices, after: After) -> EffectOutput {
    EffectOutput {
        observed: None,
        refused_stale_default: false,
        notices,
        history: None,
        after,
    }
}

/// Run `effect` against `ctx`. Touches no session state, so it can run on a
/// worker.
pub(super) fn execute(effect: PendingHandoff, ctx: &workspace_link::RepoContext) -> EffectOutput {
    let mut notices = Notices::default();
    // Confirmation probes can snapshot files. Hold one lock from the
    // first probe through execution. Split can leave an editor open.
    let repo_lock =
        if effect.mutates_repository() && !matches!(effect, PendingHandoff::Split { .. }) {
            match commands::repo_lock::RepoLock::acquire(ctx, true) {
                Ok(lock) => Some(lock),
                Err(e)
                    if !matches!(
                        effect,
                        PendingHandoff::Create { .. } | PendingHandoff::ConfirmCreate(_)
                    ) =>
                {
                    if let PendingHandoff::WorkspaceForget { pending } = &effect
                        && workspace_link::is_identity_refusal(&e)
                    {
                        let name = approvals::render_line(&pending.name);
                        notices.set(
                            format!("refused to forget {name}: {e:#}"),
                            StatusLevel::Warning,
                        );
                        return stopped(
                            notices,
                            After::Stopped {
                                block: Some(DialogBlock::AttachmentUndetermined),
                            },
                        );
                    }
                    notices.set(format!("cannot proceed: {e:#}"), StatusLevel::Error);
                    return stopped(notices, After::NoBaseline);
                }
                Err(e) => {
                    notices.set(super::create_failure_status(&e, None), StatusLevel::Error);
                    return stopped(
                        notices,
                        After::Create {
                            created: None,
                            reopen: None,
                        },
                    );
                }
            }
        } else {
            None
        };
    let effect = match effect {
        PendingHandoff::ConfirmCreate(confirm) => {
            let super::ConfirmCreate {
                form,
                config,
                repo_name,
                approval,
                probe,
            } = *confirm;
            // The staleness probe first: a stale `default` stops the job
            // before anything is checked further, persisted or created.
            let read = probe.run(ctx);
            let default_stale = matches!(
                &read,
                StaleRead::Probed { outcome, .. }
                    if outcome.stale.iter().any(|name| name == jujutsu::ANCHOR_WORKSPACE)
            );
            let mut output = if default_stale {
                stopped(notices, After::StaleStop)
            } else {
                match check_create(ctx, &form, config, repo_name, approval) {
                    Ok(CreateChecked::Run(params)) => execute_checked(
                        PendingHandoff::Create {
                            params,
                            form: Box::new(form),
                        },
                        ctx,
                        repo_lock,
                    ),
                    Ok(CreateChecked::Ask { params, unapproved }) => stopped(
                        notices,
                        After::AskApproval(PendingApproval {
                            params,
                            unapproved,
                            form: Box::new(form),
                        }),
                    ),
                    Err(refusal) => {
                        notices.set(refusal.text, StatusLevel::Error);
                        if refusal.input.is_some() {
                            // A value the form can change: back to it.
                            stopped(notices, After::Reopen(Reopen::Create(form)))
                        } else {
                            let block = refusal
                                .undetermined
                                .then_some(DialogBlock::AttachmentUndetermined);
                            stopped(notices, After::Stopped { block })
                        }
                    }
                }
            };
            output.observed = Some(read);
            return output;
        }
        PendingHandoff::ConfirmSync(confirm) => {
            let super::ConfirmSync {
                mut dialog,
                settings,
                blocked,
                label,
            } = *confirm;
            // A dialog-open block means the list behind the plan may predate
            // a snapshot; the refresh is the retry.
            let gate = if blocked {
                Gate::Refresh
            } else {
                gate_sync(ctx, &mut dialog, &settings)
            };
            match gate {
                Gate::Proceed => match sync_effect(&dialog, &settings, label) {
                    Ok(effect) => effect,
                    Err(why) => {
                        notices.set(why, StatusLevel::Error);
                        return stopped(notices, After::Stopped { block: None });
                    }
                },
                Gate::Refresh => {
                    return stopped(notices, After::RefreshDialog(Reopen::Sync(dialog)));
                }
                Gate::Refuse { stale_default } => {
                    let mut out = stopped(notices, After::Reopen(Reopen::Sync(dialog)));
                    out.refused_stale_default = stale_default;
                    return out;
                }
            }
        }
        PendingHandoff::ConfirmClose(confirm) => {
            let super::ConfirmClose {
                mut dialog,
                op,
                settings,
                blocked,
                label,
            } = *confirm;
            let gate = if blocked {
                Gate::Refresh
            } else {
                gate_close(ctx, &mut dialog, op, &settings)
            };
            match gate {
                Gate::Proceed => match close_effect(ctx, &dialog, op, &settings, label) {
                    Ok(effect) => effect,
                    Err(why) => {
                        notices.set(why, StatusLevel::Error);
                        return stopped(notices, After::Stopped { block: None });
                    }
                },
                Gate::Refresh => {
                    return stopped(notices, After::RefreshDialog(Reopen::Close(dialog, op)));
                }
                Gate::Refuse { stale_default } => {
                    let mut out = stopped(notices, After::Reopen(Reopen::Close(dialog, op)));
                    out.refused_stale_default = stale_default;
                    return out;
                }
            }
        }
        other => other,
    };
    execute_checked(effect, ctx, repo_lock)
}

fn execute_checked(
    effect: PendingHandoff,
    ctx: &workspace_link::RepoContext,
    repo_lock: Option<commands::repo_lock::RepoLock>,
) -> EffectOutput {
    let mut notices = Notices::default();
    if let PendingHandoff::WorkspaceForget { pending } = &effect
        && let Err(refusal) = revalidate_forget(ctx, pending)
    {
        notices.set(refusal.text, StatusLevel::Warning);
        let block = refusal
            .undetermined
            .then_some(DialogBlock::AttachmentUndetermined);
        return stopped(notices, After::Stopped { block });
    }
    // A mutating effect without a baseline does not run: nothing downstream
    // could notice that the operation had executed against a repository whose
    // state ji never established.
    //
    // Read only for a mutating effect. `require_single_op_head` resolves
    // several markers by asking jj, which removes eliminated markers and can
    // write a merge operation, a repository mutation. Doing that on behalf of
    // `SaveDiff`/`SaveAllDiffs` would make the rescue path mutate the very
    // repository it is rescuing work from, and `DiffKind::DiskOnly` makes no jj
    // call at all. The read itself is gated, not just its error handling.
    // Commands with protective snapshots supply a later start for undo.
    let mut pre = if effect.mutates_repository() {
        match jujutsu::require_single_op_head(ctx) {
            Ok(id) => Some(id),
            Err(e) => {
                let what = match effect {
                    PendingHandoff::OpRestore { .. } => "cannot undo or redo",
                    _ => "cannot proceed",
                };
                notices.set(format!("{what}: {e:#}"), StatusLevel::Error);
                return EffectOutput {
                    observed: None,
                    refused_stale_default: false,
                    notices,
                    history: None,
                    after: After::NoBaseline,
                };
            }
        }
    } else {
        None
    };

    // `jj split` runs live in default and snapshots it first. Do that here, so
    // undoing the split keeps an edit saved before it. Bookmark changes ignore
    // the working copy, and a snapshot before them would import a branch that
    // Git moved after the dialog opened, and then delete or move it.
    if matches!(effect, PendingHandoff::Split { .. }) {
        let start = jujutsu::assess_default_workspace(ctx)
            .and_then(|ws| jujutsu::snapshot_ws(ctx, &ws))
            .and_then(|()| jujutsu::require_single_op_head(ctx));
        match start {
            Ok(head) => pre = Some(head),
            Err(e) => {
                notices.set(
                    format!("cannot snapshot default: {e:#}"),
                    StatusLevel::Error,
                );
                return stopped(notices, After::Settle);
            }
        }
    }

    let mut history_label: Option<String> = None;
    let mut create_post = None;
    let mut refused_stale_default = false;
    let after = match effect {
        PendingHandoff::Split { change_id } => {
            notices.log_err(jujutsu::split_revision(ctx, &change_id), "split");
            history_label = Some(format!("split {change_id}"));
            After::Settle
        }
        PendingHandoff::OpRestore {
            op_id,
            label,
            is_redo,
            authorize,
        } => {
            // jj op restore snapshots the working copy itself. Do that
            // before deciding, including on confirmation: a save while the
            // question was open must also be visible to the head check.
            let baseline = match commands::snapshot_for_history(ctx)
                .and_then(|()| jujutsu::require_single_op_head(ctx))
            {
                Ok(head) => head,
                Err(e) => {
                    notices.set(
                        format!("could not check for pending edits: {e:#}"),
                        StatusLevel::Error,
                    );
                    return stopped(
                        notices,
                        match authorize {
                            Authorize::History { .. } => After::ConfirmAgain { is_redo },
                            Authorize::Observed(_) => After::Stopped { block: None },
                        },
                    );
                }
            };
            // `Err` is "cannot determine", which asks, as a "no" does.
            let only_exports = |start: &OpHeadId, end: &OpHeadId| {
                matches!(
                    jujutsu::only_git_exports_between(ctx, start, end, 200),
                    Ok(true)
                )
            };
            let authorized_at = match authorize {
                // The history rule, anchored to the history rather than to the
                // moment of the key: authorized at the recorded head when the
                // heads match or only Git exports intervened.
                Authorize::History { expected, gap } => {
                    let unchanged = baseline == expected || only_exports(&expected, &baseline);
                    // A restore records a fresh operation. Its live history
                    // cannot tell us what the next undo crosses between the
                    // original actions, so check that interval separately.
                    if !unchanged || gap.is_some_and(|(start, end)| !only_exports(&start, &end)) {
                        return stopped(notices, After::ConfirmAgain { is_redo });
                    }
                    baseline
                }
                Authorize::Observed(observed) => match observed_head(&observed, baseline) {
                    Some(head) => head,
                    None => {
                        notices.set(
                            "the repository changed since this undo was selected — confirm again"
                                .to_string(),
                            StatusLevel::Warning,
                        );
                        return EffectOutput {
                            observed: None,
                            refused_stale_default: false,
                            notices,
                            history: None,
                            after: After::ConfirmAgain { is_redo },
                        };
                    }
                },
            };
            // The restore happens an unbounded interval after the key.
            // Re-run the check immediately before the mutation rather than
            // trusting that the authorization still holds.
            let still_authorized = match jujutsu::require_single_op_head(ctx) {
                Ok(now) if now == authorized_at => true,
                Ok(now) => only_exports(&authorized_at, &now),
                Err(_) => false,
            };
            if !still_authorized {
                // Re-prompt rather than refuse outright: the action is still a
                // legitimate one to want, and the user is the one who can say
                // whether the intervening work changes their mind.
                notices.set(
                    "the repository changed since this undo was selected — confirm again"
                        .to_string(),
                    StatusLevel::Warning,
                );
                return EffectOutput {
                    observed: None,
                    refused_stale_default: false,
                    notices,
                    history: None,
                    after: After::ConfirmAgain { is_redo },
                };
            }
            match jujutsu::op_restore(ctx, &op_id) {
                Ok(_) => {
                    let verb = if is_redo { "redid" } else { "undid" };
                    notices.set(format!("{verb}: {label}"), StatusLevel::Success);
                    // Preserved, not overwritten, on a failed read: a read
                    // failure here cannot undo a restore that already happened,
                    // and erasing `last_op_head` while the records remain would
                    // silently disarm the guard on the next `jj op restore`.
                    let head = match jujutsu::require_single_op_head(ctx) {
                        Ok(id) => Some(id),
                        Err(e) => {
                            notices.set(
                                format!(
                                    "{verb}: {label} (could not re-read the operation head: {e:#})"
                                ),
                                StatusLevel::Warning,
                            );
                            None
                        }
                    };
                    After::Undone { is_redo, head }
                }
                Err(e) => {
                    let verb = if is_redo { "redo" } else { "undo" };
                    notices.set(format!("{verb} failed: {e}"), StatusLevel::Error);
                    After::EnterOpLog
                }
            }
        }
        PendingHandoff::RemoveDirAll { dir } => {
            // The confirmation prompt sat between close's decision and this
            // deletion, so the pathname is re-proved rather than trusted, and
            // the directory is searched again for other workspaces.
            match commands::removal::remove_workspace_files(ctx, &dir) {
                workspace_link::GuardedRemoval::Removed => {}
                workspace_link::GuardedRemoval::NothingToRemove => notices.set(
                    format!("{} was already gone", dir.operational_path().display()),
                    StatusLevel::Info,
                ),
                workspace_link::GuardedRemoval::Refused(why) => notices.set(
                    format!(
                        "the workspace was closed, but its directory was not removed: {why} — {}",
                        approvals::render_path(dir.operational_path())
                    ),
                    StatusLevel::Error,
                ),
            }
            After::Settle
        }
        PendingHandoff::SaveDiff {
            ws,
            commit_id,
            kind,
            rel_path,
        } => {
            match update_stale_dialog::save_diff_inline(ctx, &ws, &commit_id, kind, &rel_path) {
                Ok(update_stale_dialog::SaveDiffOutcome::Saved(path)) => {
                    notices.set(format!("Saved: {path}"), StatusLevel::Success);
                }
                Ok(update_stale_dialog::SaveDiffOutcome::Skipped(reason)) => {
                    notices.set(format!("Skipped {reason}"), StatusLevel::Warning);
                }
                Err(e) => notices.set(format!("Diff failed: {e:#}"), StatusLevel::Error),
            }
            After::Settle
        }
        PendingHandoff::SaveAllDiffs {
            ws,
            commit_id,
            items,
            skipped_directories,
        } => {
            match update_stale_dialog::save_all_diffs_inline(
                ctx,
                &ws,
                &skipped_directories,
                &commit_id,
                &items,
            ) {
                Ok(outcome) => {
                    let level =
                        if !outcome.skipped.is_empty() || !outcome.skipped_directories.is_empty() {
                            StatusLevel::Warning
                        } else if outcome.saved == 0 {
                            StatusLevel::Info
                        } else {
                            StatusLevel::Success
                        };
                    notices.set(outcome.message(), level);
                }
                Err(e) => notices.set(format!("Diff failed: {e:#}"), StatusLevel::Error),
            }
            After::Settle
        }
        PendingHandoff::KeepFiles => After::Settle,
        PendingHandoff::ConfirmSync(_)
        | PendingHandoff::ConfirmClose(_)
        | PendingHandoff::ConfirmCreate(_) => {
            unreachable!("a confirmation becomes its operation above")
        }
        PendingHandoff::WorkspaceForget { pending } => {
            match jujutsu::workspace_forget_without_snapshot(ctx, &pending.name) {
                Ok(lines) if !lines.is_empty() => notices.set(
                    lines
                        .iter()
                        .map(|line| format!("jj: {}", approvals::render_line(line)))
                        .collect::<Vec<_>>()
                        .join("; "),
                    StatusLevel::Warning,
                ),
                Ok(_) => {}
                Err(e) => notices.log_err::<(), _>(Err(e), "forget workspace"),
            }
            // Intentionally no history record.
            After::Settle
        }
        PendingHandoff::BookmarkCreate { name, change_id } => {
            notices.log_err(
                crate::mutation_rev::refuse_id_shaped_name(&name)
                    .and_then(|()| crate::mutation_rev::refuse_id_shaped_refs(ctx))
                    .and_then(|()| MutationRev::change(&change_id))
                    .and_then(|rev| jujutsu::create_bookmark_at(ctx, &name, &rev)),
                "create bookmark",
            );
            history_label = Some(format!("bookmark create {name}"));
            After::Settle
        }
        PendingHandoff::UpdateStaleSequence => {
            // jj snapshots the stale disk itself. Resolve its operation before
            // a refresh can create a later snapshot of the updated working copy.
            match jujutsu::update_stale(ctx) {
                Ok(_) => {
                    let preserved =
                        pre.as_ref()
                            .map_or(jujutsu::StalePreservation::Unknown, |pre| {
                                jujutsu::preserved_stale_working_copy(
                                    ctx,
                                    jujutsu::ANCHOR_WORKSPACE,
                                    pre,
                                )
                                .unwrap_or(jujutsu::StalePreservation::Unknown)
                            });
                    let (text, level) = stale_sequence_status(None, &preserved);
                    notices.set(text, level);
                    After::StaleSequence(Ok(()))
                }
                Err(e) => {
                    let error = format!("{e:#}");
                    let (text, level) =
                        stale_sequence_status(Some(&error), &jujutsu::StalePreservation::Unknown);
                    notices.set(text, level);
                    After::StaleSequence(Err(error))
                }
            }
        }
        PendingHandoff::UpdateWorkspaceStale { ws } => {
            let update = jujutsu::update_workspace_stale(ctx, &ws);
            // A failed lookup is advisory: the workspace has already updated.
            let preserved = if update.is_ok() {
                pre.as_ref()
                    .map_or(jujutsu::StalePreservation::Unknown, |pre| {
                        jujutsu::preserved_stale_working_copy(ctx, ws.name(), pre)
                            .unwrap_or(jujutsu::StalePreservation::Unknown)
                    })
            } else {
                jujutsu::StalePreservation::Unknown
            };
            let update_err = update.as_ref().err().map(|e| format!("{e:#}"));
            let (text, level) = stale_update_status(ws.name(), update_err.as_deref(), &preserved);
            notices.set(text, level);
            After::WorkspaceStale {
                updated: update.is_ok(),
                default: ws.name() == jujutsu::ANCHOR_WORKSPACE,
            }
        }
        PendingHandoff::OpRestoreFromLog { op_id, observed } => {
            let baseline = pre
                .clone()
                .expect("a restore mutates, so it has a baseline");
            let Some(authorized_at) = observed_head(&observed, baseline) else {
                notices.set(
                    "the repository changed since this operation was selected — \
                     select and confirm again"
                        .to_string(),
                    StatusLevel::Warning,
                );
                return EffectOutput {
                    observed: None,
                    refused_stale_default: false,
                    notices,
                    history: None,
                    after: After::Stopped { block: None },
                };
            };
            // Exact equality, not the action-history route's
            // Git export exception: an operation selected out of a
            // rendered log is a selection about a state the user was shown. A
            // read failure refuses for the same reason.
            let still_authorized = super::op_log_restore_still_authorized(
                jujutsu::require_single_op_head(ctx),
                &authorized_at,
            );
            if still_authorized {
                notices.log_err(jujutsu::op_restore(ctx, &op_id), "op restore");
            } else {
                notices.set(
                    "the repository changed since this operation was selected — \
                     select and confirm again"
                        .to_string(),
                    StatusLevel::Warning,
                );
            }
            // Records nothing in action history. The op-log pane is re-entered
            // regardless of result, including after a refusal, where the log
            // the user must re-select from is the one that moved.
            After::EnterOpLog
        }
        PendingHandoff::BookmarkTug {
            names,
            head_id,
            subject,
        } => {
            // One check for the batch: every tug passes the same bare id.
            match crate::mutation_rev::refuse_id_shaped_refs(ctx) {
                Err(e) => notices.log_err::<(), _>(Err(e), "tug bookmark"),
                Ok(()) => {
                    for bm in &names {
                        notices.log_err(
                            MutationRev::change(&head_id)
                                .and_then(|rev| jujutsu::bookmark_set_exact(ctx, bm, &rev)),
                            "tug bookmark",
                        );
                    }
                }
            }
            history_label = Some(format!("bookmark tug {}", names.join(", ")));
            After::Bookmarks(subject)
        }
        PendingHandoff::BookmarkDelete { names, subject } => {
            for bm in &names {
                notices.log_err(jujutsu::bookmark_delete(ctx, bm), "delete bookmark");
            }
            history_label = Some(format!("bookmark delete {}", names.join(", ")));
            After::Bookmarks(subject)
        }
        PendingHandoff::Sync { params, label } => {
            let sync_params = commands::sync::SyncParams {
                ctx,
                source_name: &params.source_name,
                source_path: &params.source_path,
                target_name: &params.target_name,
                target_path: &params.target_path,
                workspace_path_template: &params.workspace_path_template,
                repo_name: &params.repo_name,
                author: params.author.as_deref(),
                preserve_finder_xattrs: params.preserve_finder_xattrs,
            };
            match commands::sync::sync_with_undo(&sync_params, &params.info, &mut pre) {
                Ok(operations::SyncOutcome::AlreadyInSync {
                    warnings,
                    post_errors,
                }) => {
                    // Errors outrank the advisory, as on the `Done` branch: the
                    // sync mutated nothing, but the protection phase and the
                    // Finder-metadata restore both ran, and a failure on the
                    // source or target must not be painted as "already in sync".
                    if post_errors.is_empty() {
                        notices.set("already in sync".to_string(), StatusLevel::Info);
                    } else {
                        let blocks: Vec<String> = post_errors
                            .iter()
                            .map(crate::commands::types::PostOperationError::display_block)
                            .collect();
                        notices.set(blocks.join("\n\n"), StatusLevel::Error);
                    }
                    notices.append_warnings(&warnings);
                }
                Ok(operations::SyncOutcome::Done {
                    warnings,
                    post_errors,
                    merge_id: _,
                }) => {
                    // Post-operation errors outrank warnings, but do not replace
                    // them: a protection-phase advisory saying pending edits went
                    // uncaptured must not be displaced by an unrelated failure.
                    if post_errors.is_empty() {
                        notices.set_warnings(&warnings);
                    } else {
                        let blocks: Vec<String> = post_errors
                            .iter()
                            .map(crate::commands::types::PostOperationError::display_block)
                            .collect();
                        notices.set(blocks.join("\n\n"), StatusLevel::Error);
                        notices.append_warnings(&warnings);
                    }
                }
                Err(e) => {
                    refused_stale_default = super::refuses_stale_default(&e);
                    notices.set(
                        dialog_common::command_error_lines(&e).join("\n"),
                        StatusLevel::Error,
                    );
                }
            }
            history_label = Some(label);
            After::Settle
        }
        PendingHandoff::Create { params, form } => {
            let create_params = commands::create::CreateParams {
                ctx: &params.ctx,
                config: &params.config,
                repo_name: &params.repo_name,
                bookmark: &params.bookmark,
                revision: &params.revision,
                entry_ws_root: &params.entry_ws_root,
                source_ws_root: &params.source_ws_root,
                ws_path: &params.ws_path,
                msg: &params.msg,
                hooks: &params.gate.plan,
                quiet: true,
                source_expect: params.source_expect.as_ref(),
                contained_in: None,
            };
            // Held rather than posted: the creation warnings below would
            // otherwise overwrite it, and "your approval was not saved" is not
            // a message to lose to "that bookmark was already taken".
            let mut persist_warning = None;
            // A fixed sequence. A source that no longer matches, a withdrawn
            // approval and a stale involved workspace are all refused before
            // anything is persisted, and a withdrawn approval before any
            // snapshot.
            let result = params
                .source_expect
                .as_ref()
                .map_or(Ok(()), |expect| expect.verify(&params.ctx).map(drop))
                // The just-confirmed templates are accepted without being read
                // from the store, so this can run before they are persisted;
                // it is the check before the first mutation, and the snapshots
                // are mutations.
                .and_then(|()| params.gate.revalidate())
                .and_then(|()| {
                    commands::create::prepare(
                        &create_params,
                        repo_lock.expect("Create holds the lock"),
                    )
                })
                .and_then(|prepared| {
                    // A failure to persist permits exactly the run the user
                    // just confirmed and warns: nothing is remembered, so the
                    // next run asks again.
                    if let (Some(identity), Some(store)) =
                        (&params.gate.identity, &params.gate.store)
                        && !params.gate.just_confirmed.is_empty()
                    {
                        persist_warning =
                            approvals::persist(identity, &params.gate.just_confirmed, store);
                    }
                    // Point-in-time, against the written store: an approval
                    // this run relies on could have been withdrawn meanwhile.
                    params.gate.revalidate()?;
                    commands::create::run(&create_params, prepared, || {
                        // Anything a hook or another creator does after the
                        // release needs a separate undo confirmation.
                        create_post = Some(jujutsu::require_single_op_head(ctx));
                    })
                });
            let mut reopen = None;
            let created = match result {
                Ok(create_result) => {
                    let warnings: Vec<String> = persist_warning
                        .iter()
                        .cloned()
                        .chain(create_result.warnings.iter().cloned())
                        .collect();
                    // Errors first and warnings appended, matching sync/close/
                    // transfer.
                    if create_result.errors.is_empty() {
                        notices.set_warnings(&warnings);
                    } else {
                        let blocks: Vec<String> = create_result
                            .errors
                            .iter()
                            .map(commands::types::PostOperationError::display_block)
                            .collect();
                        notices.set(blocks.join("\n\n"), StatusLevel::Error);
                        notices.append_warnings(&warnings);
                    }
                    pre = create_result.undo_start;
                    history_label = Some(format!("create {}", create_result.workspace_name));
                    Some(create_result.workspace_name)
                }
                Err(e) => {
                    refused_stale_default = super::refuses_stale_default(&e);
                    notices.set(
                        super::create_failure_status(&e, persist_warning.as_deref()),
                        StatusLevel::Error,
                    );
                    // Refused over a value the form can change: the form comes
                    // back once the refresh has settled what the attempt did.
                    if commands::create::refused_input(&e).is_some() {
                        reopen = Some(*form);
                    }
                    None
                }
            };
            After::Create { created, reopen }
        }
        PendingHandoff::Close {
            params,
            info,
            label,
        } => {
            let close_params = commands::close::CloseParams {
                ctx,
                source_name: &params.source_name,
                source_path: &params.source_path,
                target_name: &params.target_name,
                target_path: &params.target_path,
                target_change_id: &params.target_change_id,
                method: params.method,
                delete_files: params.delete_files,
                bookmark_action: params.bookmark_action,
                bookmarks: params.bookmarks,
                revisions: &params.revisions,
                workspace_path_template: &params.workspace_path_template,
                repo_name: &params.repo_name,
                author: params.author.as_deref(),
                preserve_finder_xattrs: params.preserve_finder_xattrs,
            };
            let mut recorded_label = label;
            let after = match commands::close::close_with_undo(&close_params, &info, &mut pre) {
                Ok(outcome) => {
                    if let Some(method) = outcome.resolved_operation.close_method_label() {
                        recorded_label = format!("close {} ({method})", close_params.source_name);
                    }
                    if !outcome.post_errors.is_empty() {
                        notices.set(
                            commands::types::format_post_close_errors(
                                close_params.source_name,
                                &outcome.post_errors,
                            ),
                            StatusLevel::Error,
                        );
                    }
                    if outcome.post_errors.is_empty() {
                        notices.set_warnings(&outcome.warnings);
                    } else {
                        notices.append_warnings(&outcome.warnings);
                    }
                    if !outcome.stale_warnings.is_empty() {
                        let text =
                            format!("stale workspaces: {}", outcome.stale_warnings.join(", "));
                        if outcome.post_errors.is_empty() && outcome.warnings.is_empty() {
                            notices.set(text, StatusLevel::Warning);
                        } else {
                            notices.append(text, StatusLevel::Warning);
                        }
                    }
                    After::Closed {
                        name: params.source_name,
                        remove: outcome.pending_remove_path,
                        closes_current: outcome.closes_current,
                    }
                }
                Err(e) => {
                    refused_stale_default = super::refuses_stale_default(&e);
                    notices.set(
                        dialog_common::command_error_lines(&e).join("\n"),
                        StatusLevel::Error,
                    );
                    After::List
                }
            };
            history_label = Some(recorded_label);
            after
        }
        PendingHandoff::Transfer {
            params,
            info,
            label,
        } => {
            let transfer_params = commands::transfer::TransferParams {
                ctx,
                source_name: &params.source_name,
                source_path: &params.source_path,
                target_name: &params.target_name,
                target_path: &params.target_path,
                method: params.method,
                workspace_path_template: &params.workspace_path_template,
                repo_name: &params.repo_name,
                author: params.author.as_deref(),
                preserve_finder_xattrs: params.preserve_finder_xattrs,
            };
            match commands::transfer::transfer_with_undo(&transfer_params, &info, &mut pre) {
                Ok(outcome) => {
                    if !outcome.post_errors.is_empty() {
                        let blocks = outcome
                            .post_errors
                            .iter()
                            .map(commands::types::PostOperationError::display_block)
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        notices.set(
                            format!(
                                "transfer '{}' → '{}' completed with error.\n{blocks}",
                                transfer_params.source_name, transfer_params.target_name
                            ),
                            StatusLevel::Error,
                        );
                    }
                    if outcome.post_errors.is_empty() {
                        notices.set_warnings(&outcome.warnings);
                    } else {
                        notices.append_warnings(&outcome.warnings);
                    }
                    if !outcome.stale_warnings.is_empty() {
                        let text =
                            format!("stale workspaces: {}", outcome.stale_warnings.join(", "));
                        if outcome.post_errors.is_empty() && outcome.warnings.is_empty() {
                            notices.set(text, StatusLevel::Warning);
                        } else {
                            notices.append(text, StatusLevel::Warning);
                        }
                    }
                }
                Err(e) => {
                    refused_stale_default = super::refuses_stale_default(&e);
                    notices.set(
                        dialog_common::command_error_lines(&e).join("\n"),
                        StatusLevel::Error,
                    );
                }
            }
            history_label = Some(label);
            After::List
        }
    };

    match commands::export_git_refs_if_colocated(ctx) {
        Ok(warnings) => {
            for warning in warnings {
                notices.append(warning, StatusLevel::Warning);
            }
        }
        Err(e) => notices.append(
            format!("could not export Git refs: {e:#}"),
            StatusLevel::Warning,
        ),
    }

    // Same rule on the way out, and for the same reason: the operation has
    // already run, so a failed read can only be reported. `maybe_record`
    // no-ops without both ids, which leaves `last_op_head` and the existing
    // records untouched: the undo stack loses this one action rather than the
    // whole guard. Read here, in the job, before anything else this session
    // runs can snapshot, and only when there is a record to make, because the
    // read resolves divergence and resolving mutates.
    let history = history_label.map(|label| {
        let post = match create_post.unwrap_or_else(|| jujutsu::require_single_op_head(ctx)) {
            Ok(id) => Some(id),
            Err(e) => {
                notices.set(
                    format!("completed, but this action was not recorded for undo: {e:#}"),
                    StatusLevel::Warning,
                );
                None
            }
        };
        History { label, pre, post }
    });
    EffectOutput {
        observed: None,
        refused_stale_default,
        notices,
        history,
        after,
    }
}

/// Settle `out` on the UI thread: record it, refresh, and publish its notices
/// last. Returns the mode to install next, or `None` to keep the one under
/// the overlay.
pub(super) fn apply(app: &mut App, out: EffectOutput) -> Option<Mode> {
    let EffectOutput {
        observed,
        refused_stale_default,
        notices,
        history,
        after,
    } = out;
    // Observations first, so the settling work below sees them.
    if let Some(read) = observed {
        app.record_stale_read(read);
    }
    if refused_stale_default {
        #[cfg(test)]
        {
            app.typed_stale_refusals += 1;
        }
        app.record_default_stale(Some(jujutsu::StaleProbe::Stale), super::Origin::Session);
    }
    // An outcome with notices starts from a clear status, so what the refresh
    // reports is followed by the outcome's own lines rather than replaced by
    // them.
    if !notices.0.is_empty() {
        app.clear_status();
    }
    let mut next = None;
    let mut enter_op_log_after = false;
    let mut select_workspace_after = None;
    let mut rebuild_bookmarks_after = None;
    let mut reopen_create_after = None;
    match after {
        After::NoBaseline => {
            app.block(DialogBlock::OpHeadUnavailable);
            publish(app, notices);
            return None;
        }
        After::ConfirmAgain { is_redo } => {
            publish(app, notices);
            return Some(Mode::UndoRedoConfirm { is_redo });
        }
        After::Stopped { block } => {
            if let Some(block) = block {
                app.block(block);
            }
            publish(app, notices);
            return Some(Mode::List);
        }
        After::RefreshDialog(mut reopen) => {
            match &mut reopen {
                Reopen::Sync(dialog) => app.stale_refresh_sync_dialog(dialog),
                Reopen::Close(dialog, op) => app.stale_refresh_close_dialog(dialog, *op),
                // The form holds no repository state to refresh.
                Reopen::Create(_) => {}
            }
            publish(app, notices);
            return Some(alert_or(app, reopen));
        }
        After::Reopen(reopen) => {
            publish(app, notices);
            return Some(alert_or(app, reopen));
        }
        After::StaleStop => {
            // The probe's observation, recorded above, set `stale`.
            app.stale_alert_due = false;
            publish(app, notices);
            return Some(Mode::StaleAlert);
        }
        After::AskApproval(pending) => {
            publish(app, notices);
            return Some(Mode::ApproveHooks(pending));
        }
        After::Settle => {}
        After::List => next = Some(Mode::List),
        After::Undone { is_redo, head } => {
            // The cursor moves here and only here: a refused or failed
            // restore leaves the stack describing what is actually on disk.
            app.action_history.commit(is_redo);
            if let Some(id) = head {
                app.action_history.last_op_head = Some(id);
            }
            app.save_history();
            enter_op_log_after = true;
        }
        After::EnterOpLog => enter_op_log_after = true,
        After::StaleSequence(Ok(())) => {
            app.stale = false;
            app.stale_alert_due = false;
            app.stale_error = None;
            next = Some(Mode::List);
        }
        After::StaleSequence(Err(error)) => app.stale_error = Some(error),
        After::WorkspaceStale { updated, default } => {
            if updated && default {
                app.stale = false;
                app.stale_alert_due = false;
            }
            if updated {
                app.refresh_staleness();
            }
        }
        After::Bookmarks(subject) => rebuild_bookmarks_after = Some(subject),
        After::Create { created, reopen } => {
            select_workspace_after = created;
            reopen_create_after = reopen;
        }
        After::Closed {
            name,
            remove,
            closes_current,
        } => {
            next = Some(match remove {
                Some(dir) => Mode::ConfirmRemoveFiles(RemovePrompt {
                    name,
                    dir,
                    closes_current,
                }),
                None => {
                    if closes_current {
                        app.action = Some(post_close_action(&app.close_cd));
                    }
                    Mode::List
                }
            });
        }
    }

    if let Some(History { label, pre, post }) = history {
        app.action_history.maybe_record(label, pre, post);
        app.save_history();
    }
    app.refresh();
    // Only after the refresh does a newly created workspace exist in the list.
    if let Some(name) = select_workspace_after {
        app.workspace_list.select_by_name(&name);
    }
    // A restore may have changed the op log; re-entered after the refresh so
    // the pane reflects it.
    if enter_op_log_after && app.left_panel == LeftPanel::OpLog {
        app.enter_op_log();
    }
    // A refused creation's form, after the refresh: the stale alert takes its
    // place if the refresh left one due.
    if let Some(form) = reopen_create_after {
        next = Some(alert_or(app, Reopen::Create(form)));
    }
    // Bookmark batches keep the dialog open against the refreshed state.
    if let Some(subject) = rebuild_bookmarks_after {
        let ctx = app.ctx.clone();
        next =
            Some(app.rebuild_bookmarks_dialog(&subject, |name| {
                jj_utils::find_effective_head(&ctx, name)
            }));
    }
    publish(app, notices);
    next
}

/// What a job refused with the typed stale-`default` error hands back, for
/// tests of its settling that cannot arrange the refusal and a failing
/// refresh together.
#[cfg(test)]
pub(super) fn stale_default_refusal(text: &str) -> EffectOutput {
    let mut notices = Notices::default();
    notices.set(text.to_string(), StatusLevel::Error);
    EffectOutput {
        observed: None,
        refused_stale_default: true,
        notices,
        history: None,
        after: After::List,
    }
}

/// A job stopped at its checks shows its dialog again, unless those checks
/// observed `default` stale: then the alert takes the dialog's place, and the
/// dialog's notice (the repair text, for a typed refusal) goes to the status.
fn alert_or(app: &mut App, reopen: Reopen) -> Mode {
    if !app.stale_alert_due {
        return reopen.into_mode();
    }
    app.stale_alert_due = false;
    let notice = match &reopen {
        Reopen::Sync(dialog) => dialog.notice.clone(),
        Reopen::Close(dialog, _) => dialog.notice.clone(),
        Reopen::Create(_) => Vec::new(),
    };
    if !notice.is_empty() {
        app.append_status(notice.join("\n"), StatusLevel::Error);
    }
    Mode::StaleAlert
}

/// What a creation refused over a value the form can change hands back, for
/// tests of its settling against `default`'s state.
#[cfg(test)]
pub(super) fn create_refusal_reopening(form: CreateForm, text: &str) -> EffectOutput {
    let mut notices = Notices::default();
    notices.set(text.to_string(), StatusLevel::Error);
    EffectOutput {
        observed: None,
        refused_stale_default: false,
        notices,
        history: None,
        after: After::Create {
            created: None,
            reopen: Some(form),
        },
    }
}

/// The head a confirmation authorized, given the markers it observed and the
/// head the job's baseline read resolved. One marker is that head. With
/// several, a resolved head among them means jj only removed stale ancestor
/// markers and wrote no operation; any other is a merge the user never saw,
/// so there is none.
fn observed_head(observed: &jujutsu::OpHeads, resolved: OpHeadId) -> Option<OpHeadId> {
    match observed.single() {
        Some(only) => Some(only.clone()),
        None => observed.as_slice().contains(&resolved).then_some(resolved),
    }
}

fn publish(app: &mut App, notices: Notices) {
    for notice in notices.0 {
        if notice.shortened {
            app.append_status_shortened(notice.text, notice.level);
        } else {
            app.append_status(notice.text, notice.level);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Notices, StatusLevel, observed_head};
    use crate::jujutsu::{OpHeadId, OpHeads};

    fn reported(notices: &Notices) -> Vec<(&str, StatusLevel, bool)> {
        notices
            .0
            .iter()
            .map(|notice| (notice.text.as_str(), notice.level, notice.shortened))
            .collect()
    }

    /// An operation's warnings are reported one message each, drawn shortened,
    /// replacing or following what was reported before as the caller chooses.
    #[test]
    fn each_operation_warning_is_its_own_shortened_notice() {
        let mut notices = Notices::default();
        notices.set("done".into(), StatusLevel::Info);
        notices.set_warnings(&[]);
        assert_eq!(
            reported(&notices),
            [("done", StatusLevel::Info, false)],
            "an empty list replaces nothing"
        );
        notices.append_warnings(&["a".into(), "b\n  c".into()]);
        assert_eq!(
            reported(&notices),
            [
                ("done", StatusLevel::Info, false),
                ("a", StatusLevel::Warning, true),
                ("b\n  c", StatusLevel::Warning, true),
            ]
        );
        notices.set_warnings(&["d".into()]);
        assert_eq!(reported(&notices), [("d", StatusLevel::Warning, true)]);
    }

    fn id(fill: char) -> OpHeadId {
        OpHeadId::parse(&fill.to_string().repeat(128)).unwrap()
    }

    #[test]
    fn a_confirmation_authorizes_only_a_head_it_observed() {
        let one = OpHeads::sorted_for_test(vec![id('a')]);
        assert_eq!(
            observed_head(&one, id('b')),
            Some(id('a')),
            "one marker is the head"
        );
        let two = OpHeads::sorted_for_test(vec![id('a'), id('b')]);
        assert_eq!(
            observed_head(&two, id('b')),
            Some(id('b')),
            "a stale ancestor marker removed"
        );
        assert_eq!(observed_head(&two, id('c')), None, "a merge nobody saw");
    }
}
