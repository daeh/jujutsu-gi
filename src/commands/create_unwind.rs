//! Best-effort unwind for a failed `ji new`.
//!
//! Not a transaction: hook side effects are never undone, a retained directory
//! or a failed step can still block a re-run, and the TUI stops unwinding once
//! `jj workspace add` has succeeded.
//!
//! The shape of the module follows from how it has to be tested. Provoking a
//! half-registered workspace or a lost step identity out of real subprocesses
//! would need a jj fault-injection harness this project deliberately does not
//! have, so every *decision* is a pure function over recorded facts and step
//! outcomes ([`forget_decision`], [`destination_decision`],
//! [`step_abandon_decision`]), and [`run_unwind`] does nothing but call them
//! and carry out what they say.

use crate::mutation_rev::MutationRev;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use super::removal::remove_workspace_files;
use crate::operations::SourceProgress;
use crate::workspace_link::{
    AssessedWorkspace, DirRecheck, GuardedRemoval, RepoContext, RetainedDir,
};
use crate::{jj_utils, jujutsu};

// ---------------------------------------------------------------------------
// Recorded state
// ---------------------------------------------------------------------------

/// What creation has actually done so far.
///
/// Recorded as `create()` proceeds, because the unwind rests on facts that
/// cannot be re-derived once it is running: whether anything was at the
/// destination before ji ran, whether *this* attempt registered the workspace,
/// and where the source sat before it was stepped forward.
#[derive(Debug, Clone)]
pub struct CreationTransaction {
    /// The workspace destination ji was asked to create.
    pub ws_path: PathBuf,
    /// The workspace the new one branches from, as the handle creation
    /// assessed before it touched anything.
    ///
    /// The unwind's source restore runs `jj workspace update-stale` and
    /// `jj edit` inside it, both of which materialize files, so the directory
    /// is re-proved this repository's immediately before each. The separate
    /// `source` [`RetainedDir`] below answers whether it is the same directory
    /// ji started from; neither check subsumes the other.
    pub source_ws: AssessedWorkspace,
    /// The workspace name jj derives from the destination's basename.
    pub attempted_name: String,
    /// ji created the empty leaf itself and retained its identity before add.
    pub destination_created: bool,
    /// Parent directories ji created on the way to the destination, shallowest
    /// first, each with the identity it had immediately after creation.
    ///
    /// Recorded as they are made: after a partial creation, this list is the
    /// only record of what ji made versus what was already there.
    pub created_parents: Vec<RetainedDir>,
    /// The identity retained when ji created the leaf, before `jj workspace add`.
    /// Never replaced with a fresh capture after add.
    ///
    /// Nothing is deleted on the strength of a pathname: this is what the
    /// unwind re-resolves before deciding, and again before deleting.
    pub destination: Option<RetainedDir>,
    /// The source workspace as it was retained before creation touched it.
    pub source: Option<RetainedDir>,
    /// Registration ownership: `jj workspace add` returned success.
    pub workspace_added: bool,
    /// What is known about whose registration currently holds the attempted
    /// name. A successful add alone does not prove it.
    pub registration: RegistrationEvidence,
    /// The bookmark ji created, if it got that far.
    pub bookmark_created: Option<CreatedBookmark>,
    pub source_progress: SourceProgress,
    /// Whether a failed `[pre-start]` hook left output worth keeping. Set only
    /// on that path; every other trigger leaves it at `NoneToKeep`.
    pub hook_output: HookOutput,
}

// ---------------------------------------------------------------------------
// Decisions (pure)
// ---------------------------------------------------------------------------

/// What one registry read said about the attempted workspace name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryFinding {
    /// Registered, at the destination this attempt was creating.
    Registered,
    /// Registered under the attempted name, but somewhere else, so it is not
    /// this attempt's partial registration, whatever else it may be.
    RegisteredElsewhere,
    /// Definitively not registered.
    Absent,
    /// The registry could not be read at all, or the registration's root could
    /// not be compared with the destination.
    Unreadable,
}

/// The four facts that together identify this attempt's registration.
///
/// Name and root identity are not enough: jj accepts a pre-existing empty
/// directory for `workspace add`, so a hook can remove and recreate `.jj`,
/// forget, and re-add at the same root inode, matching both fields. The change
/// ID and a singular op-head checkpoint make that visible.
#[derive(Debug, Clone)]
pub struct RegistrationFingerprint {
    name: String,
    root: RetainedDir,
    change_id: String,
    op_head: jujutsu::OpHeadId,
}

/// What is known about the registration ji created.
///
/// `Unknown` is absorbing: no later observation restores `Proven`, because
/// provenance was unknowable for part of the interval.
#[derive(Debug, Clone)]
pub enum RegistrationEvidence {
    /// `jj workspace add` never succeeded, so there is nothing to have proved.
    Uncaptured,
    Proven(RegistrationFingerprint),
    Unknown(String),
    /// Frozen immediately before the first arbitrary hook ran, the last moment
    /// ji controlled what could move.
    Sealed(RegistrationFingerprint),
}

/// The bookmark and the change ji created it for. A later failure can
/// invalidate ownership of the registration without changing that target.
#[derive(Debug, Clone)]
pub struct CreatedBookmark {
    name: String,
    change_id: Option<String>,
}

impl RegistrationEvidence {
    pub fn bookmark(&self, name: &str) -> CreatedBookmark {
        CreatedBookmark {
            name: name.to_string(),
            change_id: match self {
                Self::Proven(fp) | Self::Sealed(fp) => Some(fp.change_id.clone()),
                Self::Uncaptured | Self::Unknown(_) => None,
            },
        }
    }

    /// Capture the registration facts. Any failure to read them is `Unknown`,
    /// not an absence of evidence: ji looked and could not tell.
    pub fn capture(ctx: &RepoContext, name: &str, root: &RetainedDir) -> Self {
        let entries = match jujutsu::list_workspace_entries(ctx) {
            Ok(entries) => entries,
            Err(e) => {
                return Self::Unknown(format!("could not read the workspace registry: {e:#}"));
            }
        };
        let Some(entry) = entries.iter().find(|e| e.name == name) else {
            return Self::Unknown(format!("workspace '{name}' is not registered"));
        };
        // The error says which: a failed read, zero heads, or divergent heads.
        let op_head = match jujutsu::require_single_op_head(ctx) {
            Ok(id) => id,
            Err(e) => return Self::Unknown(format!("{e:#}")),
        };
        Self::Proven(RegistrationFingerprint {
            name: name.to_string(),
            root: root.clone(),
            change_id: entry.change_id.clone(),
            op_head,
        })
    }

    /// Re-take the facts after a successful ji-controlled mutation that can move
    /// the head or the entry. `Unknown` is absorbing; `Sealed` is past the point
    /// where ji controls what moved and is never refreshed.
    #[must_use]
    pub fn refreshed(self, ctx: &RepoContext) -> Self {
        match self {
            Self::Proven(fingerprint) => Self::capture(ctx, &fingerprint.name, &fingerprint.root),
            other => other,
        }
    }

    /// A dispatched mutation returned an error, so what it did is unknown.
    ///
    /// Distinct from a failed refresh: a command can mutate partially and then
    /// fail, and its effects are unknown even if a later read succeeds.
    #[must_use]
    pub fn degraded(self, why: &str) -> Self {
        match self {
            // Nothing was ever proved, and the add's own failure is already the
            // evidence the registry read will be judged against.
            Self::Uncaptured => Self::Uncaptured,
            Self::Unknown(existing) => Self::Unknown(existing),
            _ => Self::Unknown(why.to_string()),
        }
    }

    /// Freeze the evidence before the first arbitrary hook runs.
    #[must_use]
    pub fn sealed(self) -> Self {
        match self {
            Self::Proven(fingerprint) => Self::Sealed(fingerprint),
            other => other,
        }
    }
}

/// Whether the sealed evidence still describes the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationVerdict {
    /// The fingerprint still matches exactly.
    Proven,
    /// The add never succeeded, so there is nothing to match, and nothing of
    /// ji's ran afterwards either.
    Uncaptured,
    Unknown(String),
}

/// Re-check the sealed fingerprint against the repository.
///
/// This narrows the forget-and-re-add race but does not close it. jj has no
/// compare-and-forget: it takes names only
/// (jj 0.48.0, `cli/src/commands/workspace/forget.rs:35-41`),
/// so a window remains between this check and the command.
pub fn verify_registration(
    ctx: &RepoContext,
    evidence: &RegistrationEvidence,
) -> RegistrationVerdict {
    let fingerprint = match evidence {
        RegistrationEvidence::Uncaptured => return RegistrationVerdict::Uncaptured,
        RegistrationEvidence::Unknown(why) => return RegistrationVerdict::Unknown(why.clone()),
        // A failure before the first hook still has the unsealed evidence.
        RegistrationEvidence::Proven(fingerprint) | RegistrationEvidence::Sealed(fingerprint) => {
            fingerprint
        }
    };
    match jujutsu::require_single_op_head(ctx) {
        Ok(head) if head == fingerprint.op_head => {}
        Ok(_) => {
            return RegistrationVerdict::Unknown(
                if matches!(evidence, RegistrationEvidence::Sealed(_)) {
                    "the repository changed after the hooks started"
                } else {
                    "the repository moved after ji stopped controlling it"
                }
                .to_string(),
            );
        }
        Err(e) => return RegistrationVerdict::Unknown(format!("{e:#}")),
    }
    let entries = match jujutsu::list_workspace_entries(ctx) {
        Ok(entries) => entries,
        Err(e) => {
            return RegistrationVerdict::Unknown(format!(
                "could not read the workspace registry: {e:#}"
            ));
        }
    };
    let Some(entry) = entries.iter().find(|e| e.name == fingerprint.name) else {
        return RegistrationVerdict::Unknown(format!(
            "workspace '{}' is no longer registered",
            fingerprint.name
        ));
    };
    if entry.change_id != fingerprint.change_id {
        return RegistrationVerdict::Unknown(format!(
            "workspace '{}' now points at a different revision",
            fingerprint.name
        ));
    }
    let root = match entry.root_state() {
        Ok(crate::jujutsu::WorkspaceRoot::Resolved(root)) => root,
        Ok(_) => {
            return RegistrationVerdict::Unknown(format!(
                "jj can no longer resolve the root of workspace '{}'",
                fingerprint.name
            ));
        }
        Err(e) => return RegistrationVerdict::Unknown(format!("{e:#}")),
    };
    // The same bracket on the way out: the head is re-read after the registry,
    // so the comparison above is against one state rather than a mixture.
    match jujutsu::require_single_op_head(ctx) {
        Ok(after) if after == fingerprint.op_head => {}
        Ok(_) => {
            return RegistrationVerdict::Unknown(
                "the repository moved while its registration was being checked".to_string(),
            );
        }
        Err(e) => return RegistrationVerdict::Unknown(format!("{e:#}")),
    }
    match fingerprint.root.same_object_at(root) {
        Ok(true) => RegistrationVerdict::Proven,
        Ok(false) => RegistrationVerdict::Unknown(format!(
            "workspace '{}' is registered at a different directory",
            fingerprint.name
        )),
        Err(e) => RegistrationVerdict::Unknown(format!("{e:#}")),
    }
}

/// Whether the unwind may remove the workspace's registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgetDecision {
    Forget,
    /// No registration exists, so there is nothing to forget, which is just
    /// as conclusive as forgetting one.
    NothingToForget,
    /// The registry is unknown; retain and report rather than guess.
    RetainUnknown,
}

/// Decide whether to forget the attempted workspace name.
///
/// A successful add is not proof that the current registration under that name
/// is this attempt's. A `[pre-start]` hook or a concurrent process can forget
/// and re-add the name, and ji would then forget someone else's registration by
/// name, the only thing `jj workspace forget` takes. So the add's evidence must
/// still verify.
///
/// For `Uncaptured` the add failed and nothing of ji's ran afterwards, so the
/// registry read is the only evidence. It covers the
/// ordinary partial registration and the state where jj failed between
/// repo-view and path-store registration, since `jj workspace forget` succeeds
/// even when the path store holds no matching record.
pub fn forget_decision(verdict: &RegistrationVerdict, registry: RegistryFinding) -> ForgetDecision {
    if let RegistrationVerdict::Unknown(_) = verdict {
        return ForgetDecision::RetainUnknown;
    }
    match registry {
        RegistryFinding::Registered => ForgetDecision::Forget,
        // A registry observation proves the name is taken, never by whom. After
        // a failed add, a registration elsewhere may belong to another process
        // that took the name since the preflight; forgetting it would orphan
        // that workspace.
        RegistryFinding::RegisteredElsewhere | RegistryFinding::Unreadable => {
            ForgetDecision::RetainUnknown
        }
        RegistryFinding::Absent => ForgetDecision::NothingToForget,
    }
}

/// What became of the forget step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgetOutcome {
    Succeeded,
    /// Nothing was registered under the attempted name.
    NothingToForget,
    Failed,
    /// Still registered at the destination, but ownership is unproved.
    Retained,
    /// Not attempted, because the registry could not be read.
    NotAttempted,
}

/// What the destination was when the unwind looked, established by re-resolving
/// the retained directory rather than by trusting the pathname.
///
/// `Missing` is its own answer rather than folded into "do not remove": there
/// is nothing left to delete, and reporting the directory as retained would be
/// wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestinationFinding {
    Same,
    Missing,
    Replaced,
    /// No identity was ever captured: creation failed before the destination
    /// existed.
    Uncaptured,
    Unreadable(String),
}

/// Whether the unwind may delete the destination directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestinationDecision {
    Remove,
    /// Add failed; even after a successful forget, only an empty leaf may go.
    RemoveEmpty,
    /// Nothing to do, unlike `Retain`, which reports that something is left
    /// behind.
    NothingToRemove,
    Retain(String),
}

/// Decide whether to remove the destination directory.
///
/// Three independent gates, any one of which keeps it. ji must have created the
/// directory: jj reuses a pre-existing empty one, so a successful add proves
/// nothing about ownership. A failed `[pre-start]` hook must not have left
/// anything behind, judged by [`compare_destination`]. And the registration
/// must be gone, either because the forget succeeded or because the registry
/// definitively held nothing; a failed forget keeps the directory rather than
/// orphaning a still-registered workspace.
/// A failed add permits only non-recursive removal of the empty leaf, even if
/// it left a registration that was successfully forgotten. A non-empty leaf is
/// retained and reported. Recursive removal requires a successful add.
pub fn destination_decision(
    finding: &DestinationFinding,
    destination_created: bool,
    workspace_added: bool,
    forget: ForgetOutcome,
    hook_output: &HookOutput,
) -> DestinationDecision {
    // Checked first: nothing is deleted on the strength of a pathname. Only a
    // directory that is still the one creation made reaches the gates below.
    match finding {
        DestinationFinding::Same => {}
        DestinationFinding::Missing => return DestinationDecision::NothingToRemove,
        DestinationFinding::Replaced => {
            return DestinationDecision::Retain(
                "the directory at that path is no longer the one this creation made".to_string(),
            );
        }
        DestinationFinding::Uncaptured => {
            return DestinationDecision::Retain(
                "this creation never established what was at that path, so it is not ji's to \
                 remove"
                    .to_string(),
            );
        }
        DestinationFinding::Unreadable(why) => {
            return DestinationDecision::Retain(format!(
                "ji could not re-check the directory it created: {why}"
            ));
        }
    }
    if !destination_created {
        return DestinationDecision::Retain(
            "the destination already existed before ji ran, so ji did not create it".to_string(),
        );
    }
    match (forget, hook_output) {
        (ForgetOutcome::Retained, _) => {
            DestinationDecision::Retain("the workspace is still registered".to_string())
        }
        (_, HookOutput::Changed) => DestinationDecision::Retain(
            "a pre-start hook changed it before failing, so its output is kept".to_string(),
        ),
        (_, HookOutput::Unknown(why)) => DestinationDecision::Retain(format!(
            "a pre-start hook failed and ji could not tell whether it left anything behind: \
             {why}"
        )),
        (ForgetOutcome::Succeeded | ForgetOutcome::NothingToForget, _) if !workspace_added => {
            DestinationDecision::RemoveEmpty
        }
        (ForgetOutcome::Succeeded | ForgetOutcome::NothingToForget, _) => {
            DestinationDecision::Remove
        }
        (ForgetOutcome::Failed, _) => DestinationDecision::Retain(
            "the workspace is still registered — removing its directory would orphan it"
                .to_string(),
        ),
        (ForgetOutcome::NotAttempted, _) => DestinationDecision::Retain(
            "the workspace registry could not be read, so the registration is unknown".to_string(),
        ),
    }
}

// ---------------------------------------------------------------------------
// Destination fingerprint
// ---------------------------------------------------------------------------

/// Whether a failed `[pre-start]` hook left the destination changed.
///
/// Only a hook failure consults this. Every other unwind trigger happens before
/// any hook could have written, and carries [`HookOutput::NoneToKeep`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HookOutput {
    /// No hook ran, or none failed; there is nothing to preserve.
    #[default]
    NoneToKeep,
    /// The destination is as ji left it after the template phase, so removing
    /// it loses nothing and `ji new` stays retryable.
    Unchanged,
    Changed,
    /// The comparison could not be made; keep and report.
    Unknown(String),
}

/// The most entries a destination fingerprint will inventory.
///
/// Generous: if ordinary projects routinely exceeded it, every answer would be
/// `Unknown` and the destination would always be kept, defeating
/// retryability. The number is an implementation detail; exceeding it yields
/// `Unknown`, which keeps the destination.
pub const FINGERPRINT_MAX_ENTRIES: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryKind {
    File,
    Dir,
    Symlink { target: PathBuf },
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EntryFacts {
    kind: EntryKind,
    size: u64,
    /// At whatever precision the filesystem reports. Not `Option`, so no
    /// placeholder can stand in for a failed read and compare equal to the next
    /// one; [`recorded_mtime`] turns a failed `Metadata::modified()` into
    /// [`DestinationFingerprint::Unknown`].
    mtime: std::time::SystemTime,
}

/// A bounded, deliberately shallow inventory of the destination tree.
///
/// Per entry: relative path, kind, size, mtime, and a symlink's target. No
/// content hashes, xattr digests or modes: it only answers whether the failed
/// `[pre-start]` hook left the destination changed, which does not justify
/// hashing a freshly materialized checkout twice.
///
/// A metadata-only change (a `chmod`, an xattr write) and a rewrite preserving
/// both size and mtime read as no change. A miss costs hook output on an
/// already failed create, never damage elsewhere. It detects that the hook left
/// the destination changed, not that it wrote: a write restoring the original
/// bytes, or a temp file created and removed again, looks like no write.
///
/// Nothing is excluded, `.jj` included, so a hook that runs jj in the new
/// workspace reads as having changed it, which keeps the destination.
#[derive(Debug, Clone)]
pub enum DestinationFingerprint {
    Known(Inventory),
    /// A traversal error or the entry bound. Never compares equal to anything.
    Unknown(String),
}

/// The inventory itself. It is opaque because the contract is "compare two of
/// these", never "read one".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory(BTreeMap<PathBuf, EntryFacts>);

/// Inventory the destination, bounded by [`FINGERPRINT_MAX_ENTRIES`].
pub fn fingerprint_destination(
    ctx: &RepoContext,
    workspace: &AssessedWorkspace,
) -> DestinationFingerprint {
    fingerprint_within(
        &WalkGuard::guarded(ctx, workspace),
        workspace.root(),
        FINGERPRINT_MAX_ENTRIES,
    )
}

/// The mtime to record for an entry, or the reason the fingerprint is unknown.
///
/// Separate so the failure branch is testable: it cannot be driven through the
/// walk on APFS, which always reports a modification time. Two absent mtimes
/// must never compare equal, since equality reads as "unchanged", which
/// authorizes deleting the destination.
fn recorded_mtime(
    read: std::io::Result<std::time::SystemTime>,
    path: &Path,
) -> Result<std::time::SystemTime, String> {
    read.map_err(|e| format!("{}: modification time is unreadable: {e}", path.display()))
}

/// The walk's filesystem access, with the proof attached to each syscall.
///
/// Every pathname lookup the traversal makes goes through a method here, and
/// each method re-proves before its own single syscall. Proving once per entry
/// is not enough: `symlink_metadata` followed by `read_link` could record a
/// link target for a different object than the metadata beside it. A type whose
/// only filesystem surface proves first cannot grow an unguarded lookup.
///
/// An already-open handle needs no repeated proof, because it is bound to the
/// object that was proved. This walk holds none (`read_dir` yields entries
/// whose paths are resolved afresh), so every step is guarded.
struct WalkGuard<'a> {
    /// `None` only in this module's tests, which walk a bare directory with no
    /// repository at all. [`WalkGuard::guarded`] is the sole constructor that
    /// reaches a context, so no production path can supply `None`.
    guard: Option<(&'a RepoContext, &'a AssessedWorkspace)>,
}

impl<'a> WalkGuard<'a> {
    fn guarded(ctx: &'a RepoContext, workspace: &'a AssessedWorkspace) -> Self {
        Self {
            guard: Some((ctx, workspace)),
        }
    }

    #[cfg(test)]
    fn unguarded() -> Self {
        Self { guard: None }
    }

    fn prove(&self) -> std::result::Result<(), String> {
        if let Some((ctx, workspace)) = self.guard
            && let Err(e) = ctx.ensure_workspace(workspace)
        {
            return Err(format!("{e:#}"));
        }
        Ok(())
    }

    fn read_dir(&self, dir: &Path) -> std::result::Result<std::fs::ReadDir, String> {
        self.prove()?;
        std::fs::read_dir(dir).map_err(|e| format!("could not read {}: {e}", dir.display()))
    }

    fn symlink_metadata(&self, path: &Path) -> std::result::Result<std::fs::Metadata, String> {
        self.prove()?;
        std::fs::symlink_metadata(path)
            .map_err(|e| format!("could not inspect {}: {e}", path.display()))
    }

    fn read_link(&self, path: &Path) -> std::result::Result<PathBuf, String> {
        self.prove()?;
        std::fs::read_link(path).map_err(|e| format!("could not read link {}: {e}", path.display()))
    }
}

/// Inventory `root`, giving up at `max_entries`.
///
/// Symlinks are recorded and never followed, so neither a loop nor a link out
/// of the workspace can widen the walk.
///
/// Private, and takes a mandatory [`WalkGuard`], so no production caller can
/// walk a directory nobody has proved.
fn fingerprint_within(
    guard: &WalkGuard<'_>,
    root: &Path,
    max_entries: usize,
) -> DestinationFingerprint {
    let unknown = |msg: String| DestinationFingerprint::Unknown(msg);
    let mut entries: BTreeMap<PathBuf, EntryFacts> = BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        // `WalkGuard` proves before every syscall: an arbitrary hook is about
        // to run (or has just run) in this workspace, and a walk that started
        // in ji's workspace must not finish in someone else's. A refusal yields
        // `Unknown`, which never compares equal, so the destination is kept.
        let listing = match guard.read_dir(&dir) {
            Ok(listing) => listing,
            Err(e) => return unknown(e),
        };
        for entry in listing {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    return unknown(format!("could not read an entry of {}: {e}", dir.display()));
                }
            };
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(root) else {
                return unknown(format!("{} escaped the destination", path.display()));
            };
            // The inventory authorizes a recursive delete in the unwind, so
            // proving per entry bounds how much of a replacement can enter it.
            // The walk is capped by `FINGERPRINT_MAX_ENTRIES` and runs only on a
            // creation failure, so the extra `stat`s are cheap.
            let meta = match guard.symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) => return unknown(e),
            };
            let kind = if meta.is_symlink() {
                match guard.read_link(&path) {
                    Ok(target) => EntryKind::Symlink { target },
                    Err(e) => return unknown(e),
                }
            } else if meta.is_dir() {
                dirs.push(path.clone());
                EntryKind::Dir
            } else if meta.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            entries.insert(
                rel.to_path_buf(),
                EntryFacts {
                    kind,
                    size: meta.len(),
                    mtime: match recorded_mtime(meta.modified(), &path) {
                        Ok(t) => t,
                        Err(why) => return unknown(why),
                    },
                },
            );
            if entries.len() > max_entries {
                return unknown(format!(
                    "{} holds more than {max_entries} entries",
                    root.display()
                ));
            }
        }
    }
    DestinationFingerprint::Known(Inventory(entries))
}

/// Compare two inventories of the same destination.
///
/// An `Unknown` on either side stays unknown rather than collapsing to
/// "changed" or "unchanged": the point of the distinction is that ji did not
/// look, and the caller keeps the destination for a different reason than it
/// keeps a genuinely modified one.
pub fn compare_destination(
    before: &DestinationFingerprint,
    after: &DestinationFingerprint,
) -> HookOutput {
    match (before, after) {
        (DestinationFingerprint::Unknown(why), _) => {
            HookOutput::Unknown(format!("the state before the hook is unknown: {why}"))
        }
        (_, DestinationFingerprint::Unknown(why)) => {
            HookOutput::Unknown(format!("the state after the hook is unknown: {why}"))
        }
        (DestinationFingerprint::Known(before), DestinationFingerprint::Known(after)) => {
            if before == after {
                HookOutput::Unchanged
            } else {
                HookOutput::Changed
            }
        }
    }
}

/// Whether the unwind may put the source workspace back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceDecision {
    /// The source was never moved.
    Untouched,
    Restore {
        restore_commit: String,
        step: jujutsu::WorkspaceHeadRecord,
    },
    /// The source moved but cannot be identified; retain and report.
    RetainUnidentified,
}

/// Decide whether to restore the source workspace.
///
/// Without the step's identity there is no way to establish that the source is
/// still where ji left it, and `jj edit` is a live working-copy mutation, so
/// an unnamed step means issuing no source command at all, not a best guess.
pub fn source_decision(progress: &SourceProgress) -> SourceDecision {
    match progress {
        SourceProgress::NotProgressed => SourceDecision::Untouched,
        SourceProgress::Progressed { step: None, .. } => SourceDecision::RetainUnidentified,
        SourceProgress::Progressed {
            restore_commit,
            step: Some(step),
        } => SourceDecision::Restore {
            restore_commit: restore_commit.clone(),
            step: step.clone(),
        },
    }
}

/// Whether the recorded step is still safe to abandon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AbandonDecision {
    /// Already hidden or never created: nothing to do, and not a failure.
    AlreadyGone,
    Abandon,
    Retain(String),
}

/// Decide whether the recorded step may be abandoned.
///
/// This is what stops the unwind from destroying the user's own work.
/// Restoring the source runs `jj edit`, which snapshots whatever is on disk,
/// so edits made after progression land *in the step*, and abandoning it would
/// take them with it. The step must therefore still be the empty,
/// trivially-described, ji-written revision it was recorded as, unreferenced,
/// and a graph head. The head check is not redundant with the reference checks:
/// an anonymous descendant is neither a workspace nor a named reference, and
/// abandoning the step would rewrite it.
///
/// `facts` is `None` when the change is not visible; a divergent change id
/// never reaches here, because jj refuses to resolve it (see
/// [`jujutsu::revision_facts`]) and the caller reports that failure instead.
pub fn step_abandon_decision(
    facts: Option<&jujutsu::RevisionFacts>,
    expected_description: &str,
) -> AbandonDecision {
    let Some(facts) = facts else {
        return AbandonDecision::AlreadyGone;
    };
    if !facts.is_empty {
        return AbandonDecision::Retain(
            "it is no longer empty — work was added to it after ji stepped the source forward"
                .to_string(),
        );
    }
    if facts.description != expected_description {
        return AbandonDecision::Retain(format!(
            "its description is no longer the one ji wrote ({:?})",
            facts.description
        ));
    }
    if facts.parent_count != 1 {
        return AbandonDecision::Retain("it is a merge or the root revision".to_string());
    }
    if !facts.is_head {
        return AbandonDecision::Retain("another revision descends from it".to_string());
    }
    if !facts.refs.is_empty() {
        return AbandonDecision::Retain(format!("it is named by {}", facts.refs.join(", ")));
    }
    if !facts.working_copies.is_empty() {
        return AbandonDecision::Retain(format!(
            "it is the working-copy revision of {}",
            facts.working_copies.join(", ")
        ));
    }
    AbandonDecision::Abandon
}

// ---------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------

/// What one unwind step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// The step ran and did what it set out to.
    Done(String),
    /// The step deliberately did nothing, with the reason.
    Skipped(String),
    /// The step was attempted and failed; the message names the residue.
    Failed(String),
}

/// One named step of the unwind and its outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnwindStep {
    pub name: &'static str,
    pub outcome: StepOutcome,
}

/// Everything the unwind did, in the order it did it.
///
/// Steps that decided to do nothing are recorded too: "the destination is still
/// there" and "the destination was removed" are the difference between a
/// retryable `ji new` and a manual cleanup, and the user learns which only from
/// here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnwindReport {
    pub steps: Vec<UnwindStep>,
}

impl UnwindReport {
    fn push(&mut self, name: &'static str, outcome: StepOutcome) {
        self.steps.push(UnwindStep { name, outcome });
    }

    /// Whether any step failed outright.
    pub fn had_failure(&self) -> bool {
        self.steps
            .iter()
            .any(|s| matches!(s.outcome, StepOutcome::Failed(_)))
    }
}

impl fmt::Display for UnwindReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, step) in self.steps.iter().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            let (marker, detail) = match &step.outcome {
                StepOutcome::Done(d) => ("", d),
                StepOutcome::Skipped(d) => ("skipped: ", d),
                StepOutcome::Failed(d) => ("FAILED: ", d),
            };
            write!(f, "  {}: {marker}{detail}", step.name)?;
        }
        Ok(())
    }
}

/// The failure that stopped `ji new`, plus everything the unwind then did.
///
/// A bare `?` on the triggering error loses the unwind entirely: the user is
/// told the hook failed, not whether the workspace is still on disk. This keeps
/// both, and still converts into `anyhow::Error` and takes `.context()`, so the
/// create path goes on returning `anyhow::Result`.
#[derive(Debug)]
pub struct CreateFailureReport {
    trigger: anyhow::Error,
    unwind: UnwindReport,
    warnings: Vec<String>,
    failures: Vec<String>,
}

impl CreateFailureReport {
    pub fn new(
        trigger: anyhow::Error,
        unwind: UnwindReport,
        warnings: Vec<String>,
        failures: Vec<String>,
    ) -> Self {
        Self {
            trigger,
            unwind,
            warnings,
            failures,
        }
    }

    /// The failure that triggered the unwind.
    pub fn trigger(&self) -> &anyhow::Error {
        &self.trigger
    }

    pub fn unwind(&self) -> &UnwindReport {
        &self.unwind
    }

    /// Warnings accumulated before the failure (snapshots, Finder metadata).
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Failures, not warnings, found on a workspace this command was about,
    /// separate from the `trigger` that caused the unwind.
    ///
    /// The Finder-metadata passes' identity refusals for the source or the
    /// destination are involved-workspace failures, so rendering them as
    /// `warning:` would mislabel them. One channel also lets the caller's
    /// `errors` and the unwind's fresh restore be deduplicated together.
    pub fn failures(&self) -> &[String] {
        &self.failures
    }
}

impl fmt::Display for CreateFailureReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The trigger's own context chain is rendered here rather than exposed
        // through `source()`, so `{:#}` on the wrapping `anyhow::Error` prints
        // it once instead of twice.
        write!(f, "{:#}", self.trigger)?;
        // Before the warnings, and worded so it cannot read as one: these are
        // additional failures on a workspace the command was about, not notes.
        for e in &self.failures {
            write!(f, "\nalso failed: {e}")?;
        }
        for w in &self.warnings {
            write!(f, "\nwarning: {w}")?;
        }
        if !self.unwind.steps.is_empty() {
            write!(
                f,
                "\nunwound the partial workspace creation:\n{}",
                self.unwind
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for CreateFailureReport {}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

/// Reacquiring the lock failed after a hook. No observation can authorize
/// cleanup without it. Report what ji left alone from the transaction itself.
pub(super) fn retained_after_lock_failure(
    txn: &CreationTransaction,
    trigger: anyhow::Error,
    why: anyhow::Error,
    warnings: Vec<String>,
    earlier_errors: &[super::types::PostOperationError],
) -> anyhow::Error {
    use crate::approvals::{render_line, render_path};
    use std::fmt::Write as _;

    let mut failures: Vec<_> = earlier_errors
        .iter()
        .map(super::types::PostOperationError::display_block)
        .collect();
    let mut residue = format!(
        "could not undo the creation: {why:#}. ji left the registration of workspace '{}' and its directory {} untouched.",
        render_line(&txn.attempted_name),
        render_path(&txn.ws_path)
    );
    if let Some(bookmark) = &txn.bookmark_created {
        let _ = write!(
            residue,
            " It kept bookmark '{}'.",
            render_line(&bookmark.name)
        );
    }
    if let SourceProgress::Progressed {
        restore_commit,
        step,
    } = &txn.source_progress
    {
        let _ = write!(
            residue,
            " It left the source {} stepped forward from {restore_commit} to {}.",
            render_path(txn.source_ws.root()),
            step.as_ref()
                .map_or("an unidentified revision", |s| &s.change_id)
        );
    }
    failures.push(residue);
    CreateFailureReport::new(trigger, UnwindReport::default(), warnings, failures).into()
}

/// Undo what creation managed to do, in reverse order, best-effort.
///
/// Every step is attempted independently of the ones before it except where the
/// policy above says otherwise, and no step's failure aborts the rest. The
/// point is to leave as little residue as possible and to name whatever
/// remains.
pub fn run_unwind(ctx: &RepoContext, txn: &CreationTransaction) -> UnwindReport {
    let mut report = UnwindReport::default();

    // The transaction freezes the evidence at the first hook or, if creation
    // failed earlier, at this point. No later observation can refresh it.
    // Registration first: deleting the bookmark moves the op head, which would
    // invalidate the checkpoint the registration step compares against.
    // Refreshing the fingerprint afterwards is no substitute, because post-hook
    // state must never become trusted evidence.
    //
    // Forget while the directory and gitlink are intact; only then delete the
    // directory. jj unlinks the gitlink and prunes its worktree metadata while
    // the recorded root is reachable
    // (jj 0.48.0, `cli/src/commands/workspace/forget.rs:79-122`)
    // (jj 0.48.0, `lib/src/git.rs:2060-2080`).
    let forget = unwind_registration(ctx, txn, &mut report);
    unwind_bookmark(ctx, txn, &mut report);
    unwind_destination(ctx, txn, forget, &mut report);
    unwind_source(ctx, txn, &mut report);
    unwind_created_parents(txn, &mut report);

    report
}

/// Remove the parent directories ji created, in reverse, and only while each is
/// still the directory it made and still empty.
///
/// Last, because the destination lives inside them. Anything left behind is
/// named so the user can remove it by hand.
fn unwind_created_parents(txn: &CreationTransaction, report: &mut UnwindReport) {
    if txn.created_parents.is_empty() {
        report.push(
            "parents",
            StepOutcome::Skipped("ji created none".to_string()),
        );
        return;
    }
    let left = super::creation_target::remove_created_parents(&txn.created_parents);
    if left.is_empty() {
        report.push(
            "parents",
            StepOutcome::Done(format!("removed {}", txn.created_parents.len())),
        );
    } else {
        report.push(
            "parents",
            StepOutcome::Failed(format!("still present: {}", left.join(", "))),
        );
    }
}

/// Delete the bookmark ji created, after the registration check and forget so
/// this mutation cannot invalidate the registration fingerprint's op head.
fn unwind_bookmark(ctx: &RepoContext, txn: &CreationTransaction, report: &mut UnwindReport) {
    let Some(CreatedBookmark {
        name: bookmark,
        change_id,
    }) = &txn.bookmark_created
    else {
        report.push(
            "bookmark",
            StepOutcome::Skipped("ji created none".to_string()),
        );
        return;
    };
    // A hook can run long enough for someone to move this bookmark.
    match jujutsu::bookmark_target(ctx, bookmark) {
        Ok(Some(actual)) if Some(&actual) == change_id.as_ref() => {}
        Ok(None) => {
            report.push(
                "bookmark",
                StepOutcome::Skipped(format!("'{bookmark}' is already gone")),
            );
            return;
        }
        Ok(Some(_)) => {
            report.push(
                "bookmark",
                StepOutcome::Skipped(format!(
                    "kept '{bookmark}': it could not be confirmed on the new workspace's revision"
                )),
            );
            return;
        }
        Err(e) => {
            report.push(
                "bookmark",
                StepOutcome::Failed(format!("kept '{bookmark}': {e:#}")),
            );
            return;
        }
    }
    match jujutsu::bookmark_delete(ctx, bookmark) {
        Ok(()) => report.push(
            "bookmark",
            StepOutcome::Done(format!("deleted '{bookmark}'")),
        ),
        Err(e) => report.push(
            "bookmark",
            StepOutcome::Failed(format!("bookmark '{bookmark}' remains: {e:#}")),
        ),
    }
}

/// Forget the workspace registration, without snapshotting: the unwind is
/// undoing a materialization, so folding the on-disk state into a revision is
/// the opposite of what it is for.
fn unwind_registration(
    ctx: &RepoContext,
    txn: &CreationTransaction,
    report: &mut UnwindReport,
) -> ForgetOutcome {
    let verdict = verify_registration(ctx, &txn.registration);
    let mut read_error = match &verdict {
        RegistrationVerdict::Unknown(why) => Some(why.clone()),
        _ => None,
    };
    // The registry read still decides: the fingerprint says whether the
    // registration is this attempt's, not whether one exists.
    let registry = match jujutsu::list_workspace_entries(ctx) {
        Ok(entries) => match entries.iter().find(|e| e.name == txn.attempted_name) {
            None => RegistryFinding::Absent,
            Some(entry) => match registered_at_destination(txn, entry) {
                Ok(finding) => finding,
                Err(e) => {
                    read_error = Some(e);
                    RegistryFinding::Unreadable
                }
            },
        },
        Err(e) => {
            read_error = Some(format!("{e:#}"));
            RegistryFinding::Unreadable
        }
    };

    // Even a refusal before add can leave an empty directory to remove.
    let decision = if !txn.workspace_added && registry == RegistryFinding::Absent {
        ForgetDecision::NothingToForget
    } else {
        forget_decision(&verdict, registry)
    };
    match decision {
        ForgetDecision::Forget => {
            match jujutsu::workspace_forget_without_snapshot(ctx, &txn.attempted_name) {
                Ok(warnings) => {
                    for line in warnings {
                        report.push(
                            "warning",
                            StepOutcome::Done(format!(
                                "jj: {}",
                                crate::approvals::render_line(&line)
                            )),
                        );
                    }
                    report.push(
                        "registration",
                        StepOutcome::Done(format!("forgot workspace '{}'", txn.attempted_name)),
                    );
                    ForgetOutcome::Succeeded
                }
                Err(e) => {
                    report.push(
                        "registration",
                        StepOutcome::Failed(format!(
                            "workspace '{}' is still registered: {e:#}",
                            txn.attempted_name
                        )),
                    );
                    ForgetOutcome::Failed
                }
            }
        }
        ForgetDecision::NothingToForget => {
            report.push(
                "registration",
                StepOutcome::Skipped(format!("'{}' was never registered", txn.attempted_name)),
            );
            ForgetOutcome::NothingToForget
        }
        ForgetDecision::RetainUnknown if registry == RegistryFinding::Registered => {
            let reason = read_error.unwrap_or_else(|| "it could not prove ownership".into());
            report.push(
                "registration",
                StepOutcome::Failed(format!(
                    "workspace '{}' is still registered at {} — ji left it because {reason}",
                    crate::approvals::render_line(&txn.attempted_name),
                    crate::approvals::render_path(&txn.ws_path)
                )),
            );
            ForgetOutcome::Retained
        }
        ForgetDecision::RetainUnknown => {
            let uncaptured = if matches!(verdict, RegistrationVerdict::Uncaptured) {
                "registration evidence was never captured; "
            } else {
                ""
            };
            report.push(
                "registration",
                StepOutcome::Failed(format!(
                    "could not tell whether workspace '{}' is registered: {uncaptured}{}",
                    txn.attempted_name,
                    read_error
                        .unwrap_or_else(|| "the workspace registry is unreadable".to_string())
                )),
            );
            ForgetOutcome::NotAttempted
        }
    }
}

/// Whether the registration under the attempted name is at the destination this
/// attempt was creating.
///
/// By directory identity, not path strings: the registry reports a canonical
/// spelling that need not match the frozen destination's string.
///
/// `Err` when the question cannot be answered, most often because neither the
/// registered root nor the destination is on disk any more, which leaves no way
/// to tell ji's own partial registration from a name another process took in
/// the window since the preflight looked. The caller reads that as
/// `Unreadable`, which retains and reports.
fn registered_at_destination(
    txn: &CreationTransaction,
    entry: &jujutsu::WorkspaceEntry,
) -> std::result::Result<RegistryFinding, String> {
    let crate::jujutsu::WorkspaceRoot::Resolved(root) =
        entry.root_state().map_err(|e| format!("{e:#}"))?
    else {
        return Err(format!(
            "jj cannot resolve the root registered for '{}', so ji cannot tell whether that \
             registration is this attempt's",
            txn.attempted_name
        ));
    };
    let registered = crate::workspace_link::DirIdentity::of_existing(root)
        .map_err(|e| format!("{e:#}"))?
        .ok_or_else(|| {
            format!(
                "the directory registered for '{}' is gone, so ji cannot tell whether that \
                 registration is this attempt's",
                txn.attempted_name
            )
        })?;
    let destination = txn
        .destination
        .as_ref()
        .ok_or_else(|| "no destination identity was retained for this creation".to_string())?;
    if destination.recheck().map_err(|e| format!("{e:#}"))? != DirRecheck::Same {
        return Err(
            "the retained destination was replaced or is gone; registration ownership is unknown"
                .into(),
        );
    }
    Ok(if destination.same_identity(&registered) {
        RegistryFinding::Registered
    } else {
        RegistryFinding::RegisteredElsewhere
    })
}

/// Remove the destination directory when ji created it and nothing is
/// registered against it any more. Templates written into it go with it.
fn unwind_destination(
    ctx: &RepoContext,
    txn: &CreationTransaction,
    forget: ForgetOutcome,
    report: &mut UnwindReport,
) {
    let finding = destination_finding(txn.destination.as_ref());
    let shown = txn.ws_path.display();
    match destination_decision(
        &finding,
        txn.destination_created,
        txn.workspace_added,
        forget,
        &txn.hook_output,
    ) {
        DestinationDecision::NothingToRemove => report.push(
            "destination",
            StepOutcome::Skipped(format!("{shown} was already gone")),
        ),
        DestinationDecision::Retain(reason) => report.push(
            "destination",
            StepOutcome::Skipped(format!("{shown} remains — {reason}")),
        ),
        DestinationDecision::RemoveEmpty => {
            let retained = txn.destination.as_ref().expect("the leaf was retained");
            let removal = (|| -> Result<()> {
                crate::workspace_link::ensure_creation_destination(retained)?;
                std::fs::remove_dir(retained.operational_path())?;
                Ok(())
            })();
            report.push(
                "destination",
                match removal {
                    Ok(()) => StepOutcome::Done(format!("removed empty leaf {shown}")),
                    Err(e) => StepOutcome::Skipped(format!(
                        "{shown} remains — could not remove the empty leaf: {e:#}"
                    )),
                },
            );
        }
        DestinationDecision::Remove => {
            // Retained, not a bare path: this call deletes recursively, and the
            // path may have changed since the decision above.
            let retained = txn
                .destination
                .as_ref()
                .expect("a `Remove` decision requires a retained destination");
            match remove_workspace_files(ctx, retained) {
                GuardedRemoval::Removed => {
                    report.push("destination", StepOutcome::Done(format!("removed {shown}")));
                }
                GuardedRemoval::NothingToRemove => report.push(
                    "destination",
                    StepOutcome::Skipped(format!("{shown} was already gone")),
                ),
                GuardedRemoval::Refused(why) => report.push(
                    "destination",
                    StepOutcome::Failed(format!("{shown} remains: {why}")),
                ),
            }
        }
    }
}

/// Re-resolve the retained destination. `None` means creation never got far
/// enough to capture one.
fn destination_finding(retained: Option<&RetainedDir>) -> DestinationFinding {
    let Some(retained) = retained else {
        return DestinationFinding::Uncaptured;
    };
    match retained.recheck() {
        Ok(DirRecheck::Same) => DestinationFinding::Same,
        Ok(DirRecheck::Missing) => DestinationFinding::Missing,
        Ok(DirRecheck::Replaced) => DestinationFinding::Replaced,
        Err(e) => DestinationFinding::Unreadable(format!("{e:#}")),
    }
}

/// Put the source workspace back where it was, as a strict dependency chain:
/// prove ownership, repair staleness, re-prove ownership, move `@`, and only
/// then consider abandoning the step.
fn unwind_source(ctx: &RepoContext, txn: &CreationTransaction, report: &mut UnwindReport) {
    let (restore_commit, step) = match source_decision(&txn.source_progress) {
        SourceDecision::Untouched => {
            report.push(
                "source",
                StepOutcome::Skipped("it was never stepped forward".to_string()),
            );
            return;
        }
        SourceDecision::RetainUnidentified => {
            report.push(
                "source",
                StepOutcome::Failed(format!(
                    "{} was stepped forward but the new revision could not be identified, \
                     so it was left untouched",
                    txn.source_ws.root().display()
                )),
            );
            return;
        }
        SourceDecision::Restore {
            restore_commit,
            step,
        } => (restore_commit, step),
    };

    // Ownership before mutation. `update_workspace_stale` rewrites files and
    // can create a recovery commit, so it must not run against a workspace the
    // user has since moved elsewhere.
    let failure = |e: anyhow::Error| {
        StepOutcome::Failed(format!(
            "ji could not restore {}: {e:#}",
            txn.source_ws.root().display()
        ))
    };
    let name = match verify_source_ownership(ctx, txn, &step).and_then(|name| {
        anyhow::ensure!(
            jujutsu::workspace_head_commit_id(ctx, &txn.source_ws)? == step.commit_id,
            "the step revision {} changed, so ji left it alone and kept the source in place",
            step.change_id
        );
        Ok(name)
    }) {
        Ok(name) => name,
        Err(e) => {
            report.push("source", failure(e));
            return;
        }
    };
    if let Err(e) = jujutsu::update_workspace_stale(ctx, &txn.source_ws) {
        report.push(
            "source",
            failure(e.context("resolving its staleness failed")),
        );
        return;
    }
    // The stale repair is itself a working-copy mutation, so ownership is
    // re-proved rather than assumed to have survived it.
    let before_edit = || {
        verify_source_ownership(ctx, txn, &step)?;
        crate::mutation_rev::refuse_id_shaped_refs(ctx)
    };
    if let Err(e) = MutationRev::commit(&restore_commit).and_then(|rev| {
        jj_utils::edit_workspace_head(
            ctx,
            &txn.source_ws,
            &rev,
            (&name, &step.commit_id),
            before_edit,
        )
    }) {
        let e = if e.is::<jujutsu::ChangedHead>() {
            e.context("the step revision changed, so ji left it alone")
        } else {
            e
        };
        report.push("source", failure(e));
        return;
    }
    report.push(
        "source",
        StepOutcome::Done(format!(
            "{} restored to {restore_commit}",
            txn.source_ws.root().display()
        )),
    );

    unwind_step_revision(ctx, &step, report);
}

/// Abandon the step ji created, if it is still exactly what ji created.
fn unwind_step_revision(
    ctx: &RepoContext,
    step: &jujutsu::WorkspaceHeadRecord,
    report: &mut UnwindReport,
) {
    let step_change = step.change_id.as_str();
    let facts = match jujutsu::revision_facts(ctx, step_change) {
        Ok(facts) => facts,
        Err(e) => {
            report.push(
                "step revision",
                StepOutcome::Failed(format!("{step_change} remains: {e:#}")),
            );
            return;
        }
    };
    let expected = jj_utils::make_desc(jj_utils::Op::Step, None);
    match step_abandon_decision(facts.as_ref(), &expected) {
        AbandonDecision::AlreadyGone => report.push(
            "step revision",
            StepOutcome::Skipped(format!("{step_change} is already gone")),
        ),
        AbandonDecision::Retain(reason) => report.push(
            "step revision",
            StepOutcome::Skipped(format!("{step_change} kept — {reason}")),
        ),
        AbandonDecision::Abandon => match crate::mutation_rev::refuse_id_shaped_refs(ctx)
            .and_then(|()| MutationRev::change(step_change))
            .and_then(|rev| jujutsu::abandon_revisions(ctx, &[rev], Some(&step.commit_id)))
            .and_then(|()| jj_utils::filter_existing_revisions(ctx, &[step_change]))
        {
            Ok(remaining) if !remaining.is_empty() => report.push(
                "step revision",
                StepOutcome::Skipped(format!("{step_change} kept by jj")),
            ),
            Ok(_) => report.push(
                "step revision",
                StepOutcome::Done(format!("abandoned {step_change}")),
            ),
            Err(e) => report.push(
                "step revision",
                StepOutcome::Failed(format!("could not confirm removal of {step_change}: {e:#}")),
            ),
        },
    }
}

/// Prove the source workspace is still where ji left it.
///
/// The registration and retained directory identity exclude a different
/// workspace at the same path. Two spellings of one APFS object can compare
/// unequal. The change id catches a user moving on to a new revision, and
/// the commit id catches edits or a rebase of the same change.
fn verify_source_ownership(
    ctx: &RepoContext,
    txn: &CreationTransaction,
    step: &jujutsu::WorkspaceHeadRecord,
) -> Result<String> {
    let Some(retained) = &txn.source else {
        anyhow::bail!(
            "ji never established which directory it was, so it will not run a mutation there"
        );
    };
    match retained.recheck()? {
        DirRecheck::Same => {}
        other => anyhow::bail!(
            "the directory there is no longer the source this creation started from ({other:?})"
        ),
    }
    let entries = jujutsu::list_workspace_entries(ctx)
        .context("reading the workspace registry to confirm the source workspace")?;
    // Matched by directory identity, not path string. A registry root that
    // cannot be resolved is skipped.
    let mut found = None;
    for entry in &entries {
        let crate::jujutsu::WorkspaceRoot::Resolved(root) = entry.root_state()? else {
            continue;
        };
        if retained.same_object_at(root).unwrap_or(false) {
            found = Some(entry);
            break;
        }
    }
    let Some(entry) = found else {
        anyhow::bail!("it is no longer a registered workspace");
    };
    anyhow::ensure!(
        entry.change_id == step.change_id,
        "it has moved on to {} since, so ji left it alone",
        entry.change_id
    );
    Ok(entry.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(desc: &str) -> jujutsu::RevisionFacts {
        jujutsu::RevisionFacts {
            change_id: "abcdef".to_string(),
            is_empty: true,
            parent_count: 1,
            is_head: true,
            refs: Vec::new(),
            working_copies: Vec::new(),
            description: desc.to_string(),
        }
    }

    const STEP_DESC: &str = "(ji::step-forward)";

    // -- destination identity --

    #[test]
    fn nothing_is_deleted_on_the_strength_of_a_pathname() {
        // Checked before the ownership gates: whatever the registry and the
        // hooks say, a directory that is not the one this creation made is not
        // its to remove.
        for finding in [
            DestinationFinding::Replaced,
            DestinationFinding::Uncaptured,
            DestinationFinding::Unreadable("io".to_string()),
        ] {
            assert!(
                matches!(
                    destination_decision(
                        &finding,
                        true,
                        true,
                        ForgetOutcome::Succeeded,
                        &HookOutput::NoneToKeep
                    ),
                    DestinationDecision::Retain(_)
                ),
                "{finding:?} must not authorize a deletion"
            );
        }
        // Gone is conclusive; it must not be reported as retained.
        assert_eq!(
            destination_decision(
                &DestinationFinding::Missing,
                true,
                true,
                ForgetOutcome::Succeeded,
                &HookOutput::NoneToKeep
            ),
            DestinationDecision::NothingToRemove
        );
    }

    // -- forget_decision --

    #[test]
    fn a_successful_add_no_longer_owns_the_registration_forever() {
        // The add alone is not enough: a `[pre-start]` hook can forget and
        // re-add the name in between, and `jj workspace forget` takes only a
        // name, so the registration must still verify as this attempt's.
        assert_eq!(
            forget_decision(
                &RegistrationVerdict::Unknown("a hook moved the repository".to_string()),
                RegistryFinding::Registered
            ),
            ForgetDecision::RetainUnknown,
            "an unproved registration is never forgotten by name"
        );
        assert_eq!(
            forget_decision(&RegistrationVerdict::Proven, RegistryFinding::Registered),
            ForgetDecision::Forget
        );
        assert_eq!(
            forget_decision(&RegistrationVerdict::Proven, RegistryFinding::Unreadable),
            ForgetDecision::RetainUnknown
        );
    }

    #[test]
    fn a_failed_add_forgets_only_what_the_registry_confirms() {
        // For `Uncaptured` the add failed and nothing of ji's ran afterwards, so
        // the registry read is the best evidence there is.
        assert_eq!(
            forget_decision(
                &RegistrationVerdict::Uncaptured,
                RegistryFinding::Registered
            ),
            ForgetDecision::Forget
        );
        assert_eq!(
            forget_decision(&RegistrationVerdict::Uncaptured, RegistryFinding::Absent),
            ForgetDecision::NothingToForget
        );
        assert_eq!(
            forget_decision(
                &RegistrationVerdict::Uncaptured,
                RegistryFinding::Unreadable
            ),
            ForgetDecision::RetainUnknown
        );
        // A registry observation proves the name is taken, never by whom. Taken
        // somewhere else means another process claimed it since the preflight,
        // and forgetting it would orphan that workspace.
        assert_eq!(
            forget_decision(
                &RegistrationVerdict::Uncaptured,
                RegistryFinding::RegisteredElsewhere
            ),
            ForgetDecision::RetainUnknown
        );
        assert_eq!(
            forget_decision(
                &RegistrationVerdict::Proven,
                RegistryFinding::RegisteredElsewhere
            ),
            ForgetDecision::RetainUnknown
        );
    }

    #[test]
    fn unknown_evidence_is_absorbing() {
        // No later observation restores `Proven`: a failed refresh followed by
        // a successful one must still refuse to forget.
        let degraded = RegistrationEvidence::Proven(RegistrationFingerprint {
            name: "feat".to_string(),
            root: RetainedDir::capture(Path::new("/")).unwrap(),
            change_id: "k".repeat(32),
            op_head: jujutsu::OpHeadId::parse(&"0".repeat(128)).unwrap(),
        })
        .degraded("a mutation failed part-way");
        assert!(matches!(degraded, RegistrationEvidence::Unknown(_)));
        assert!(matches!(
            degraded
                .clone()
                .refreshed(&RepoContext::for_test(PathBuf::from("/nonexistent"))),
            RegistrationEvidence::Unknown(_)
        ));
        assert!(matches!(
            degraded.sealed(),
            RegistrationEvidence::Unknown(_)
        ));

        // An add that never succeeded stays `Uncaptured`, not `Unknown`.
        assert!(matches!(
            RegistrationEvidence::Uncaptured.degraded("x"),
            RegistrationEvidence::Uncaptured
        ));
    }

    #[test]
    fn degraded_registration_stays_unknown_when_a_fresh_capture_would_succeed() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        let dest = env.path().join("feat");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                dest.to_str().unwrap(),
                "--name",
                "feat",
            ],
        );
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let retained = RetainedDir::capture(&dest).unwrap();
        let registration = RegistrationEvidence::capture(&ctx, "feat", &retained);
        assert!(matches!(registration, RegistrationEvidence::Proven(_)));

        let why = "a mutation failed part-way";
        let refreshed = registration.degraded(why).refreshed(&ctx);

        // Show a fresh capture would succeed here. Unlike the pure test's
        // /nonexistent context, this cannot mask a recapture by making it fail
        // for an unrelated reason.
        let fresh = RegistrationEvidence::capture(&ctx, "feat", &retained);
        assert!(matches!(fresh, RegistrationEvidence::Proven(_)));
        let fresh_verdict = verify_registration(&ctx, &fresh);
        assert_eq!(fresh_verdict, RegistrationVerdict::Proven);
        assert_eq!(
            forget_decision(&fresh_verdict, RegistryFinding::Registered),
            ForgetDecision::Forget,
            "fresh evidence would authorize forgetting in this healthy repository"
        );

        let sealed = refreshed.clone().sealed();
        assert_eq!(
            forget_decision(
                &verify_registration(&ctx, &sealed),
                RegistryFinding::Registered,
            ),
            ForgetDecision::RetainUnknown,
            "a successful observation cannot restore provenance lost by a failed mutation"
        );
        assert!(matches!(refreshed, RegistrationEvidence::Unknown(reason) if reason == why));
        assert!(matches!(sealed, RegistrationEvidence::Unknown(reason) if reason == why));
    }

    #[test]
    fn unwinding_the_destination_keeps_a_workspace_inside_it() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        let dest = env.path().join("feat");
        let kid = dest.join("kid");
        for path in [&dest, &kid] {
            let add = [
                "workspace",
                "add",
                "--revision",
                "@-",
                path.to_str().unwrap(),
            ];
            env.jj(&root, &add);
        }
        env.jj(&root, &["workspace", "forget", "feat"]);
        let jj_env = jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf());
        let ctx = RepoContext::anchor_between_with_env(&root, &root, jj_env).unwrap();
        let txn = CreationTransaction {
            ws_path: dest.clone(),
            source_ws: jujutsu::assess_default_workspace(&ctx).unwrap(),
            attempted_name: "feat".to_string(),
            destination_created: true,
            created_parents: Vec::new(),
            destination: RetainedDir::capture(&dest).ok(),
            source: None,
            workspace_added: true,
            registration: RegistrationEvidence::Uncaptured,
            bookmark_created: None,
            source_progress: SourceProgress::NotProgressed,
            hook_output: HookOutput::NoneToKeep,
        };

        let mut report = UnwindReport::default();
        unwind_destination(&ctx, &txn, ForgetOutcome::Succeeded, &mut report);

        assert!(kid.join(".jj").is_dir() && dest.join(".jj").is_dir());
        let [step] = report.steps.as_slice() else {
            panic!("one step: {report}");
        };
        assert_eq!(step.name, "destination");
        let StepOutcome::Failed(why) = &step.outcome else {
            panic!("the leftover directory is a failure: {report}");
        };
        assert!(
            why.contains(&format!("{} remains", dest.display()))
                && why.contains(&format!("kid at {}", kid.display())),
            "{why}"
        );
    }

    #[test]
    fn the_unwind_retains_a_same_root_forget_and_readd() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        env.jj(&root, &["describe", "--message", "base revision"]);
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let source_ws = jujutsu::assess_default_workspace(&ctx).unwrap();
        let source = source_ws.retained();
        let dest = env.path().join("feat");
        assert!(!dest.exists());
        std::fs::create_dir(&dest).unwrap();
        let leaf = RetainedDir::capture(&dest).unwrap();
        let (source_progress, added) = crate::operations::create_workspace(
            &ctx,
            &source_ws,
            &source_ws,
            "@",
            &leaf,
            "feat start",
            None,
            None,
        );
        added.expect("create the workspace through ji's creation path");
        let destination = ctx
            .assess_workspace("feat", jujutsu::WorkspaceRoot::Resolved(&dest))
            .unwrap()
            .unwrap();
        let retained = destination.retained();
        let registration = RegistrationEvidence::capture(&ctx, "feat", &retained);
        assert!(matches!(registration, RegistrationEvidence::Proven(_)));
        jujutsu::update_workspace_stale(&ctx, &source_ws).unwrap();
        let registration = registration.refreshed(&ctx);
        jujutsu::create_bookmark(&ctx, "feat", "feat").unwrap();
        let registration = registration.refreshed(&ctx).sealed();
        let RegistrationEvidence::Sealed(fingerprint) = &registration else {
            panic!("setup must seal proven registration evidence: {registration:?}");
        };
        let SourceProgress::Progressed {
            restore_commit,
            step: Some(step),
        } = &source_progress
        else {
            panic!("setup must step the source forward: {source_progress:?}");
        };
        let restore_commit = restore_commit.clone();
        let step = step.change_id.clone();
        let baseline = fingerprint_destination(&ctx, &destination);

        // An external hook empties the destination, including .jj, but never
        // removes the root itself. Forget/re-add therefore reuses its inode.
        for entry in std::fs::read_dir(&dest).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                std::fs::remove_dir_all(entry.path()).unwrap();
            } else {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        assert!(std::fs::read_dir(&dest).unwrap().next().is_none());
        env.jj(&root, &["workspace", "forget", "feat"]);
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                dest.to_str().unwrap(),
                "--name",
                "feat",
            ],
        );
        let marker = dest.join("new-owner.txt");
        std::fs::write(&marker, "the replacement owner's data\n").unwrap();

        // These preconditions rule out the easier different-name/path/inode
        // cases. Read jj directly so a broken ji reader cannot bless itself.
        assert!(fingerprint.root.same_object_at(&dest).unwrap());
        let registry = || {
            env.jj(
                &root,
                &[
                    "--ignore-working-copy",
                    "workspace",
                    "list",
                    "--template",
                    r#"if(name == "feat", name ++ "\n" ++ self.root() ++ "\n" ++ self.target().change_id())"#,
                ],
            )
        };
        let replacement = registry();
        let fields: Vec<_> = replacement.lines().collect();
        assert_eq!(fields.len(), 3, "replacement registration: {replacement}");
        assert_eq!(fields[0], fingerprint.name);
        assert_eq!(Path::new(fields[1]), dest);
        assert_ne!(fields[2], fingerprint.change_id);
        assert_ne!(
            jujutsu::require_single_op_head(&ctx).unwrap(),
            fingerprint.op_head
        );
        let hook_output =
            compare_destination(&baseline, &fingerprint_destination(&ctx, &destination));
        assert_eq!(hook_output, HookOutput::Changed);
        let txn = CreationTransaction {
            ws_path: dest.clone(),
            source_ws,
            attempted_name: "feat".to_string(),
            destination_created: true,
            created_parents: Vec::new(),
            destination: Some(retained),
            source: Some(source),
            workspace_added: true,
            bookmark_created: Some(registration.bookmark("feat")),
            registration,
            source_progress,
            hook_output,
        };

        let report = run_unwind(&ctx, &txn);

        assert_eq!(
            registry(),
            replacement,
            "the replacement must remain registered at the same root and change:\n{report}"
        );
        assert!(
            dest.is_dir(),
            "the replacement directory must survive:\n{report}"
        );
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "the replacement owner's data\n",
            "unwind must preserve the new owner's data"
        );
        let registration_step = &report.steps[0];
        assert_eq!(registration_step.name, "registration");
        assert!(
            matches!(&registration_step.outcome, StepOutcome::Failed(why)
                if why.starts_with("workspace 'feat' is still registered at ")),
            "RetainUnknown must be reported, not a successful forget:\n{report}"
        );
        assert!(
            report.had_failure(),
            "retained registration is residue:\n{report}"
        );
        for name in ["bookmark", "source"] {
            assert!(
                report
                    .steps
                    .iter()
                    .any(|s| s.name == name && matches!(s.outcome, StepOutcome::Done(_))),
                "registration retention must not abort {name} cleanup:\n{report}"
            );
        }
        assert!(
            env.jj(
                &root,
                &[
                    "--ignore-working-copy",
                    "bookmark",
                    "list",
                    "--template",
                    "name"
                ],
            )
            .is_empty(),
            "the created bookmark must be deleted"
        );
        assert_eq!(
            env.jj(
                &root,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "--revisions",
                    "\"default\"@",
                    "--template",
                    "commit_id",
                ],
            ),
            restore_commit,
            "the source must return to its exact original commit"
        );
        assert!(
            env.jj(
                &root,
                &[
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "--revisions",
                    &format!("present({step})"),
                    "--template",
                    "change_id",
                ],
            )
            .is_empty(),
            "the untouched source step must be abandoned:\n{report}"
        );
    }

    // -- destination_decision --

    #[test]
    fn a_failed_add_only_removes_an_empty_leaf_after_forgetting() {
        for forget in [ForgetOutcome::Succeeded, ForgetOutcome::NothingToForget] {
            assert_eq!(
                destination_decision(
                    &DestinationFinding::Same,
                    true,
                    false,
                    forget,
                    &HookOutput::NoneToKeep
                ),
                DestinationDecision::RemoveEmpty,
                "{forget:?} must not authorize recursive deletion after a failed add"
            );
        }
    }

    #[test]
    fn a_pre_existing_destination_is_never_removed() {
        // Not even when everything else went ji's way: jj reuses an existing
        // empty directory, so a successful add proves nothing about ownership.
        for forget in [
            ForgetOutcome::Succeeded,
            ForgetOutcome::NothingToForget,
            ForgetOutcome::Failed,
            ForgetOutcome::NotAttempted,
        ] {
            assert!(
                matches!(
                    destination_decision(
                        &DestinationFinding::Same,
                        false,
                        true,
                        forget,
                        &HookOutput::NoneToKeep
                    ),
                    DestinationDecision::Retain(_)
                ),
                "{forget:?} must not authorize removing a pre-existing destination"
            );
        }
    }

    #[test]
    fn an_owned_destination_goes_when_no_registration_survives() {
        assert_eq!(
            destination_decision(
                &DestinationFinding::Same,
                true,
                true,
                ForgetOutcome::Succeeded,
                &HookOutput::NoneToKeep
            ),
            DestinationDecision::Remove
        );
        // "Nothing was registered" is as conclusive as a successful forget.
        assert_eq!(
            destination_decision(
                &DestinationFinding::Same,
                true,
                true,
                ForgetOutcome::NothingToForget,
                &HookOutput::NoneToKeep
            ),
            DestinationDecision::Remove
        );
    }

    #[test]
    fn an_owned_destination_stays_while_a_registration_might_survive() {
        // Removing it would orphan a registered workspace, or act on an
        // unknown registry.
        for forget in [
            ForgetOutcome::Failed,
            ForgetOutcome::Retained,
            ForgetOutcome::NotAttempted,
        ] {
            assert!(
                matches!(
                    destination_decision(
                        &DestinationFinding::Same,
                        true,
                        true,
                        forget,
                        &HookOutput::NoneToKeep
                    ),
                    DestinationDecision::Retain(_)
                ),
                "{forget:?} must keep the directory"
            );
        }
    }

    #[test]
    fn hook_output_decides_between_retryability_and_keeping_what_a_hook_wrote() {
        // A hook that failed without changing anything leaves a removable
        // destination, so `ji new` can simply be run again.
        assert_eq!(
            destination_decision(
                &DestinationFinding::Same,
                true,
                true,
                ForgetOutcome::Succeeded,
                &HookOutput::Unchanged
            ),
            DestinationDecision::Remove
        );
        // One that wrote first keeps it, output and all.
        assert!(matches!(
            destination_decision(
                &DestinationFinding::Same,
                true,
                true,
                ForgetOutcome::Succeeded,
                &HookOutput::Changed
            ),
            DestinationDecision::Retain(_)
        ));
        // And an answer ji could not work out is not treated as either.
        assert!(matches!(
            destination_decision(
                &DestinationFinding::Same,
                true,
                true,
                ForgetOutcome::Succeeded,
                &HookOutput::Unknown("bounded out".to_string())
            ),
            DestinationDecision::Retain(_)
        ));
    }

    // -- destination fingerprint --

    /// Two fingerprints of an unchanged tree, taken far enough apart that a
    /// same-second mtime cannot be what makes them agree.
    #[test]
    fn an_untouched_destination_compares_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join("nested/file.txt"), "contents").unwrap();
        std::os::unix::fs::symlink("nested/file.txt", dir.path().join("link")).unwrap();

        let before =
            fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES);
        let after =
            fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES);
        assert_eq!(compare_destination(&before, &after), HookOutput::Unchanged);
    }

    #[test]
    fn a_written_file_a_new_entry_and_a_deletion_all_read_as_changed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kept.txt"), "one").unwrap();
        let before =
            fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES);

        std::fs::write(dir.path().join("kept.txt"), "one and more").unwrap();
        assert_eq!(
            compare_destination(
                &before,
                &fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES)
            ),
            HookOutput::Changed,
            "a size change must be visible"
        );

        std::fs::write(dir.path().join("kept.txt"), "one").unwrap();
        std::fs::write(dir.path().join("added.txt"), "hook output").unwrap();
        assert_eq!(
            compare_destination(
                &before,
                &fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES)
            ),
            HookOutput::Changed,
            "a new entry must be visible"
        );

        std::fs::remove_file(dir.path().join("added.txt")).unwrap();
        std::fs::remove_file(dir.path().join("kept.txt")).unwrap();
        assert_eq!(
            compare_destination(
                &before,
                &fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES)
            ),
            HookOutput::Changed,
            "a deletion must be visible"
        );
    }

    #[test]
    fn a_symlink_is_recorded_by_target_and_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "not ours").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();

        let before =
            fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES);
        // Everything the link points at can change without the walk noticing:
        // it is outside the destination, and the walk does not follow it.
        std::fs::write(outside.path().join("secret.txt"), "changed elsewhere").unwrap();
        assert_eq!(
            compare_destination(
                &before,
                &fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES)
            ),
            HookOutput::Unchanged
        );

        // Re-pointing the link is a change to the destination itself.
        std::fs::remove_file(dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), dir.path().join("link"))
            .unwrap();
        assert_eq!(
            compare_destination(
                &before,
                &fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES)
            ),
            HookOutput::Changed
        );
    }

    #[test]
    fn exceeding_the_entry_bound_is_unknown_and_therefore_keeps_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..4 {
            std::fs::write(dir.path().join(format!("f{i}")), "x").unwrap();
        }
        let bounded = fingerprint_within(&WalkGuard::unguarded(), dir.path(), 2);
        assert!(matches!(bounded, DestinationFingerprint::Unknown(_)));

        let verdict = compare_destination(
            &bounded,
            &fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES),
        );
        assert!(matches!(verdict, HookOutput::Unknown(_)));
        assert!(
            matches!(
                destination_decision(
                    &DestinationFinding::Same,
                    true,
                    true,
                    ForgetOutcome::Succeeded,
                    &verdict
                ),
                DestinationDecision::Retain(_)
            ),
            "an unknown answer must never authorize a deletion"
        );
    }

    #[test]
    fn an_unreadable_mtime_makes_the_whole_fingerprint_unknown() {
        // The conversion that turns a failed mtime read into `Unknown`. It is
        // unreachable through the walk on APFS, so it is asserted directly.
        let path = std::path::Path::new("/some/entry");
        assert!(recorded_mtime(Ok(std::time::SystemTime::UNIX_EPOCH), path).is_ok());

        let err = recorded_mtime(
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
            path,
        )
        .expect_err("a failed read is not a modification time");
        assert!(
            err.contains("modification time is unreadable") && err.contains("/some/entry"),
            "the reason must name the entry, since it becomes the Unknown's own: {err}"
        );
    }

    #[test]
    fn two_unknown_fingerprints_never_compare_equal() {
        // Equal fingerprints read as "unchanged", which authorizes deleting the
        // destination. Two `Unknown`s never compare equal, not even an
        // `Unknown` against itself. This is why a failed `Metadata::modified()`
        // makes the whole fingerprint `Unknown` rather than recording a
        // placeholder mtime (see
        // `an_unreadable_mtime_makes_the_whole_fingerprint_unknown`).
        let a = DestinationFingerprint::Unknown("first".to_string());
        let b = DestinationFingerprint::Unknown("second".to_string());
        for (before, after) in [(&a, &b), (&a, &a), (&b, &a)] {
            assert!(
                matches!(compare_destination(before, after), HookOutput::Unknown(_)),
                "an unknown fingerprint must never read as unchanged"
            );
        }
        assert!(
            matches!(
                destination_decision(
                    &DestinationFinding::Same,
                    true,
                    true,
                    ForgetOutcome::Succeeded,
                    &compare_destination(&a, &b)
                ),
                DestinationDecision::Retain(_)
            ),
            "and must never authorize a deletion"
        );
    }

    #[test]
    fn an_unreadable_destination_is_unknown_rather_than_empty() {
        let missing = std::path::Path::new("/definitely/not/here/at/all");
        assert!(matches!(
            fingerprint_within(&WalkGuard::unguarded(), missing, FINGERPRINT_MAX_ENTRIES),
            DestinationFingerprint::Unknown(_)
        ));
    }

    #[test]
    fn a_metadata_only_change_is_a_documented_blind_spot() {
        // The inventory records no mode, so a chmod reads as no change. This is the
        // limitation the docs state, asserted so it cannot drift silently into
        // something else.
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("script.sh");
        std::fs::write(&file, "#!/bin/sh\n").unwrap();
        let before =
            fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES);

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            compare_destination(
                &before,
                &fingerprint_within(&WalkGuard::unguarded(), dir.path(), FINGERPRINT_MAX_ENTRIES)
            ),
            HookOutput::Unchanged
        );
    }

    // -- source_decision --

    #[test]
    fn an_unprogressed_source_needs_no_repair() {
        assert_eq!(
            source_decision(&SourceProgress::NotProgressed),
            SourceDecision::Untouched
        );
    }

    #[test]
    fn a_step_that_was_never_named_leaves_the_source_alone() {
        // No identity means no way to prove the source is still where ji left
        // it, and `jj edit` is a live mutation, so no source command runs.
        assert_eq!(
            source_decision(&SourceProgress::Progressed {
                restore_commit: "c0ffee".to_string(),
                step: None,
            }),
            SourceDecision::RetainUnidentified
        );
    }

    #[test]
    fn a_named_step_authorizes_the_restore() {
        let step = jujutsu::WorkspaceHeadRecord {
            change_id: "zzzz".into(),
            commit_id: "feed".into(),
        };
        assert_eq!(
            source_decision(&SourceProgress::Progressed {
                restore_commit: "c0ffee".to_string(),
                step: Some(step.clone()),
            }),
            SourceDecision::Restore {
                restore_commit: "c0ffee".to_string(),
                step,
            }
        );
    }

    // -- step_abandon_decision --

    #[test]
    fn an_untouched_step_is_abandoned() {
        assert_eq!(
            step_abandon_decision(Some(&facts(STEP_DESC)), STEP_DESC),
            AbandonDecision::Abandon
        );
    }

    #[test]
    fn a_hidden_step_is_not_a_failure() {
        assert_eq!(
            step_abandon_decision(None, STEP_DESC),
            AbandonDecision::AlreadyGone
        );
    }

    #[test]
    fn a_step_that_gained_work_is_kept() {
        // `jj edit` snapshots the working copy, so edits made after the step
        // land *in* it. Abandoning would discard the user's work.
        let mut f = facts(STEP_DESC);
        f.is_empty = false;
        assert!(matches!(
            step_abandon_decision(Some(&f), STEP_DESC),
            AbandonDecision::Retain(_)
        ));
    }

    #[test]
    fn a_redescribed_step_is_kept() {
        assert!(matches!(
            step_abandon_decision(Some(&facts("real work")), STEP_DESC),
            AbandonDecision::Retain(_)
        ));
    }

    #[test]
    fn a_step_redescribed_only_with_whitespace_is_kept() {
        // Exact equality all the way down: a trimmed description would make
        // these indistinguishable from the original and let the unwind abandon
        // a revision the user had edited.
        for redescribed in [
            " (ji::step-forward)",
            "(ji::step-forward) ",
            "\t(ji::step-forward)",
            // Trailing blank lines survive only because `revision_facts` does
            // not parse this record with `records()`, which trims newlines at
            // record edges.
            "(ji::step-forward)\n",
            "(ji::step-forward)\n\n",
        ] {
            assert!(
                matches!(
                    step_abandon_decision(Some(&facts(redescribed)), STEP_DESC),
                    AbandonDecision::Retain(_)
                ),
                "{redescribed:?} must not be treated as ji's own description"
            );
        }
    }

    #[test]
    fn a_step_with_an_anonymous_descendant_is_kept() {
        // Not covered by the reference checks: a descendant is neither a
        // workspace nor a named reference, and abandoning would rewrite it.
        let mut f = facts(STEP_DESC);
        f.is_head = false;
        assert!(matches!(
            step_abandon_decision(Some(&f), STEP_DESC),
            AbandonDecision::Retain(_)
        ));
    }

    #[test]
    fn a_named_or_occupied_step_is_kept() {
        let mut bookmarked = facts(STEP_DESC);
        bookmarked.refs = vec!["feature".to_string()];
        assert!(matches!(
            step_abandon_decision(Some(&bookmarked), STEP_DESC),
            AbandonDecision::Retain(_)
        ));

        let mut occupied = facts(STEP_DESC);
        occupied.working_copies = vec!["other".to_string()];
        assert!(matches!(
            step_abandon_decision(Some(&occupied), STEP_DESC),
            AbandonDecision::Retain(_)
        ));
    }

    #[test]
    fn a_merged_step_is_kept() {
        let mut f = facts(STEP_DESC);
        f.parent_count = 2;
        assert!(matches!(
            step_abandon_decision(Some(&f), STEP_DESC),
            AbandonDecision::Retain(_)
        ));
    }

    // -- report rendering --

    #[test]
    fn the_report_names_the_trigger_the_warnings_and_every_step() {
        let mut unwind = UnwindReport::default();
        unwind.push(
            "registration",
            StepOutcome::Done("forgot 'feat'".to_string()),
        );
        unwind.push(
            "destination",
            StepOutcome::Failed("/tmp/feat remains: busy".to_string()),
        );
        assert!(unwind.had_failure());

        let report = CreateFailureReport::new(
            anyhow::anyhow!("pre-start hook").context("create workspace"),
            unwind,
            vec!["could not snapshot /tmp/src".to_string()],
            vec!["did not restore Finder metadata in src".to_string()],
        );
        let rendered = format!("{:#}", anyhow::Error::from(report));
        assert!(
            rendered.contains("create workspace: pre-start hook"),
            "{rendered}"
        );
        assert!(
            rendered.contains("warning: could not snapshot /tmp/src"),
            "{rendered}"
        );
        // A failure on a workspace the command was about must not render as a
        // warning.
        assert!(
            rendered.contains("also failed: did not restore Finder metadata in src"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("warning: did not restore Finder metadata in src"),
            "{rendered}"
        );
        assert!(
            rendered.contains("registration: forgot 'feat'"),
            "{rendered}"
        );
        assert!(
            rendered.contains("destination: FAILED: /tmp/feat remains: busy"),
            "{rendered}"
        );
        // The trigger is rendered once, not once per anyhow context layer.
        assert_eq!(rendered.matches("pre-start hook").count(), 1, "{rendered}");
    }
}
