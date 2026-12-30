use crate::{
    jj_utils::WorkspaceHeadInfo,
    jujutsu::{JjCommandError, OpHeadId},
    workspace_link::RetainedDir,
};
use std::path::PathBuf;

// ---------------------------------------------------------------------------
// Sync mode detection
// ---------------------------------------------------------------------------

/// Sync state between two workspaces, determined by comparing effective heads
/// to their most-recent common ancestor.
#[derive(Clone, PartialEq, Eq)]
pub enum SyncMode {
    /// Both at last common ancestor; nothing to do.
    InSync,
    /// Only source has new work.
    SourceOnly,
    /// Only target has new work.
    TargetOnly,
    /// Both have new work.
    Diverged,
    /// Failed to determine sync state.
    Error(String),
}

impl SyncMode {
    /// Derive sync mode from whether source/target are at the last common ancestor.
    pub fn from_heads(src_at_lca: bool, tgt_at_lca: bool) -> Self {
        match (src_at_lca, tgt_at_lca) {
            (true, true) => Self::InSync,
            (false, true) => Self::SourceOnly,
            (true, false) => Self::TargetOnly,
            (false, false) => Self::Diverged,
        }
    }
}

/// Cached head data for sync-mode detection between two workspaces.
#[derive(Clone)]
pub struct SyncModeInfo {
    pub mode: SyncMode,
    pub src_effective_head: String,
    pub tgt_effective_head: String,
    pub src_actual_head: String,
    pub tgt_actual_head: String,
    pub src_actual_commit: String,
    pub tgt_actual_commit: String,
    pub src_trivial_id: Option<String>,
    pub tgt_trivial_id: Option<String>,
    pub src_trivial_ids: Vec<String>,
    pub tgt_trivial_ids: Vec<String>,
    /// Last common ancestor of src and tgt effective heads.
    pub lca: String,
    /// Operation head when this info was computed (for staleness detection).
    ///
    /// Exactly one operation by type: the freshness comparison this feeds is
    /// meaningless against zero or several.
    pub op_head: OpHeadId,
}

impl SyncModeInfo {
    /// Extract source workspace head info for passing to operations.
    pub fn src_head_info(&self) -> WorkspaceHeadInfo {
        WorkspaceHeadInfo {
            effective_head: self.src_effective_head.clone(),
            actual_head: self.src_actual_head.clone(),
            actual_commit: self.src_actual_commit.clone(),
            trivial_id: self.src_trivial_id.clone(),
            trivial_ids: self.src_trivial_ids.clone(),
        }
    }

    /// Extract target workspace head info for passing to operations.
    pub fn tgt_head_info(&self) -> WorkspaceHeadInfo {
        WorkspaceHeadInfo {
            effective_head: self.tgt_effective_head.clone(),
            actual_head: self.tgt_actual_head.clone(),
            actual_commit: self.tgt_actual_commit.clone(),
            trivial_id: self.tgt_trivial_id.clone(),
            trivial_ids: self.tgt_trivial_ids.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Workspace target (shared between TUI and CLI)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct TargetWorkspace {
    pub name: String,
    pub change_id: String,
    pub path: PathBuf,
}

// ---------------------------------------------------------------------------
// Operation types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operation {
    // Transfer operations (push/pull, both workspaces kept)
    Merge,
    AdaptiveMerge,
    FastForwardTarget,
    FastForwardSource,
    MergeAbandonOld,
    Rebase,
    Squash,
    // Close (merge into target, forget source)
    AdaptiveClose,
    MergeClose,
    SquashClose,
    FastForwardTargetClose,
    // Disposal (close only)
    Detach,
    Abandon,
}

impl Operation {
    pub fn close_method_label(self) -> Option<&'static str> {
        match self {
            Self::MergeClose => Some("merge"),
            Self::SquashClose => Some("squash"),
            Self::FastForwardTargetClose => Some("fast-forward"),
            Self::Detach => Some("detach"),
            Self::Abandon => Some("abandon"),
            _ => None,
        }
    }
}

/// The manual action the user picks in the close dialog for the *non-singular*
/// bookmarks left over after automatic placement. Distinct from
/// [`crate::commands::BookmarkAction`], which is one planned automatic
/// singular-bookmark placement and carries its destination.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum BookmarkAction {
    #[default]
    NoAction,
    Advance,
    Delete,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DialogIntent {
    Transfer,
    Close,
}

// ---------------------------------------------------------------------------
// CLI method enums (map to Operation for execution)
// ---------------------------------------------------------------------------

/// CLI-facing close method selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum CloseMethod {
    #[default]
    Adaptive,
    Merge,
    Squash,
    FastForward,
    Detach,
    Abandon,
}

/// CLI-facing transfer method selection.
#[derive(Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum TransferMethod {
    #[default]
    Adaptive,
    Merge,
    FastForwardTarget,
    FastForwardSource,
    /// Disabled: `#[value(skip)]` removes it from the parser and from `--help`,
    /// so `--method merge-abandon-old` is rejected. The variant and its
    /// execution path stay in the tree for development use only.
    #[value(skip)]
    MergeAbandonOld,
    Rebase,
    Squash,
}

// ---------------------------------------------------------------------------
// Operation → method conversions
// ---------------------------------------------------------------------------

impl TryFrom<Operation> for CloseMethod {
    type Error = Operation;
    fn try_from(op: Operation) -> Result<Self, Operation> {
        match op {
            Operation::AdaptiveClose => Ok(Self::Adaptive),
            Operation::MergeClose => Ok(Self::Merge),
            Operation::SquashClose => Ok(Self::Squash),
            Operation::FastForwardTargetClose => Ok(Self::FastForward),
            Operation::Detach => Ok(Self::Detach),
            Operation::Abandon => Ok(Self::Abandon),
            other => Err(other),
        }
    }
}

impl TryFrom<Operation> for TransferMethod {
    type Error = Operation;
    fn try_from(op: Operation) -> Result<Self, Operation> {
        match op {
            Operation::AdaptiveMerge => Ok(Self::Adaptive),
            Operation::Merge => Ok(Self::Merge),
            Operation::FastForwardTarget => Ok(Self::FastForwardTarget),
            Operation::FastForwardSource => Ok(Self::FastForwardSource),
            Operation::MergeAbandonOld => Ok(Self::MergeAbandonOld),
            Operation::Rebase => Ok(Self::Rebase),
            Operation::Squash => Ok(Self::Squash),
            other => Err(other),
        }
    }
}

// ---------------------------------------------------------------------------
// Command results
// ---------------------------------------------------------------------------

/// Result of close/transfer execution.
pub struct CloseTransferResult {
    /// Workspaces that remained stale after post-op cleanup.
    pub stale_warnings: Vec<String>,
    /// Non-fatal informational warnings unrelated to workspace staleness.
    pub warnings: Vec<String>,
    /// Commands or checks that failed after the primary operation completed.
    pub post_errors: Vec<PostOperationError>,
    /// Concrete operation executed after resolving an adaptive request.
    pub resolved_operation: Operation,
    /// Third-party workspaces predicted to become stale by this operation.
    /// Production resolves these internally; integration tests read the set
    /// to pin the prediction logic.
    pub predicted_stale: Vec<String>,
    /// The workspace directory to remove if the user confirms file deletion.
    ///
    /// A retained directory rather than a path: the removal is deferred (past
    /// a confirmation prompt on the TUI surface), and by then the pathname
    /// alone cannot say whether it still leads to the directory close decided
    /// on. It is captured before the operation forgets the workspace.
    /// Forget keeps the directory but unlinks a colocated `.git` file and prunes
    /// Git metadata (jj 0.48.0, `cli/src/commands/workspace/forget.rs:79-122`)
    /// (jj 0.48.0, `lib/src/git.rs:2060-2080`). ji deletes files only after forget succeeds.
    pub pending_remove_path: Option<RetainedDir>,
    /// Decided from the retained source identity before the workspace is forgotten.
    pub closes_current: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostOperationError {
    Command { command: String, stderr: String },
    Message(String),
}

impl PostOperationError {
    pub fn from_anyhow(error: &anyhow::Error) -> Self {
        if let Some(command_error) = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<JjCommandError>())
        {
            Self::Command {
                command: command_error.command().to_string(),
                stderr: command_error.stderr().to_string(),
            }
        } else {
            Self::Message(format!("{error:#}"))
        }
    }

    pub fn display_block(&self) -> String {
        match self {
            Self::Command { command, stderr } => format!("Cmd: `{command}`\n{stderr}"),
            Self::Message(message) => format!("Error: {message}"),
        }
    }
}

pub fn format_post_close_errors(workspace_name: &str, errors: &[PostOperationError]) -> String {
    let blocks = errors
        .iter()
        .map(PostOperationError::display_block)
        .collect::<Vec<_>>()
        .join("\n\n");
    format!("workspace '{workspace_name}' closed with error.\n{blocks}")
}

/// The CLI's stderr form of an operation's warnings: each on its own
/// `(ji)::warning:` line, with a multi-line warning's further lines (a grouped
/// Finder-metadata warning's paths) following its first.
pub fn format_warnings(warnings: &[String]) -> String {
    warnings
        .iter()
        .map(|warning| format!("(ji)::warning: {warning}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Result of create execution.
#[derive(Debug)]
pub struct CreateResult {
    /// Operation immediately before the step forward or workspace add.
    pub undo_start: Option<crate::jujutsu::OpHeadId>,
    pub workspace_name: String,
    pub workspace_path: PathBuf,
    /// The destination as it was assessed immediately after `jj workspace add`.
    ///
    /// Carried out rather than re-derived so the CLI's follow-up `cd` can prove
    /// the directory it points the shell at is still the one creation made. A
    /// fresh assessment would accept a *different* workspace of this repository
    /// swapped in at that pathname.
    pub destination: crate::workspace_link::AssessedWorkspace,
    /// Non-fatal fidelity notes from the Finder-metadata restore pass
    /// (see `finder_xattrs`).
    pub warnings: Vec<String>,
    /// Failures on a workspace creation was *about* (the source it read from
    /// or the destination it made) that were discovered after the workspace
    /// existed.
    ///
    /// Separate from `warnings` because they are not advisories: an identity
    /// refusal here means ji declined to finish handling a directory this
    /// command had already committed to. It cannot abort, because the workspace
    /// exists and deleting it over a metadata pass would be worse, so it
    /// takes the same channel `close`/`sync`/`transfer` use for the same shape
    /// of failure, and makes the CLI exit non-zero.
    pub errors: Vec<PostOperationError>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ValueEnum;

    /// Both subcommands spell it `squash`; the subcommand disambiguates. The
    /// `merge-squash` and `squash-merge` spellings have no aliases and must not
    /// parse.
    #[test]
    fn squash_is_the_only_accepted_spelling() {
        assert_eq!(
            CloseMethod::from_str("squash", true).unwrap(),
            CloseMethod::Squash
        );
        assert!(CloseMethod::from_str("squash-merge", true).is_err());
        assert!(CloseMethod::from_str("merge-squash", true).is_err());

        assert!(TransferMethod::from_str("squash", true).is_ok());
        assert!(TransferMethod::from_str("merge-squash", true).is_err());
        assert!(TransferMethod::from_str("squash-merge", true).is_err());
    }

    #[test]
    fn close_method_label_matches_the_parsed_value() {
        assert_eq!(Operation::SquashClose.close_method_label(), Some("squash"));
    }

    #[test]
    fn post_close_command_error_matches_status_contract() {
        let error = PostOperationError::Command {
            command: "jj bookmark set --revision abc -- recovery".into(),
            stderr: "Error: refused\nHint: retry".into(),
        };
        assert_eq!(
            format_post_close_errors("recovery", &[error]),
            "workspace 'recovery' closed with error.\n\
             Cmd: `jj bookmark set --revision abc -- recovery`\n\
             Error: refused\n\
             Hint: retry"
        );
    }

    /// One prefixed line per warning, never one line for all of them: a
    /// grouped warning's own lines follow it unprefixed.
    #[test]
    fn each_cli_warning_starts_its_own_line() {
        assert_eq!(
            format_warnings(&["a".to_string(), "b\n  c".to_string()]),
            "(ji)::warning: a\n(ji)::warning: b\n  c"
        );
        assert_eq!(format_warnings(&[]), "");
    }
}
