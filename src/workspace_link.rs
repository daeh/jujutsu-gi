//! Is a workspace directory attached to the repository ji is operating on?
//!
//! One question, answered with pure filesystem I/O: does this workspace root's
//! `.jj/repo` resolve to the repository directory this operation was anchored
//! to? No subprocess, and no parsing of jj's English error text, so "could not
//! even ask" can never read as "not stale".
//!
//! `Attached` does not mirror jj's `WorkspaceLoadError` surface. It proves one
//! thing: the repo pointer resolves to the expected repository directory. jj
//! also opens the repo store and the working-copy state, so a workspace whose
//! `.jj/working_copy` is missing or corrupt classifies `Attached` here,
//! `snapshot_ws` then fails, and the stale-check-then-abort path handles it.
//! Conversely `DifferentRepoDir` has no `WorkspaceLoadError` counterpart: it is
//! a ji-level relationship, not a jj load failure, and asserts only that the
//! reference resolves to some directory that is not this repository's. Nothing
//! checks that the directory is a jj repository, so an arbitrary empty
//! directory classifies that way too.
//!
//! Two rules run through every function here.
//!
//! *Identity is dev/ino, never the canonical path.* On macOS `/Users/<name>` and
//! `/System/Volumes/Data/Users/<name>` canonicalize to different strings and are
//! the same object (APFS firmlink), so comparing canonical paths would call a
//! healthy workspace foreign. The canonical path is kept for diagnostics, and is
//! evidence of same-path replacement, never proof of difference.
//!
//! *Anything short of positive proof aborts*, with one named exception.
//! `WorkspaceIssue::RootUnavailable` covers jj supplying no root and ji being
//! unable to resolve the recorded root itself. Skipping an uninvolved root in
//! that state is a deliberate exception, never proof of non-attachment.
//! Errors inside a resolvable root still abort. Classification comes from the
//! observed state, never from the wording of a diagnostic.
//! `fs::metadata` (which follows
//! symlinks, matching jj's `is_dir()`/`is_file()`) is used throughout;
//! `Path::exists`/`is_file`/`is_dir` are banned in these decisions because they
//! collapse a metadata error into `false`. Calling `is_dir()` on already-obtained `Metadata` is fine.
//! `symlink_metadata` is equally banned: jj follows symlinks, so it would
//! falsely reject a legitimately symlinked `.jj`.

use crate::approvals::{render_bytes, render_line, render_path};
use crate::jujutsu::{self, ForgetRoot, WorkspaceRoot};
use anyhow::{Context, Result};
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

/// A directory's diagnostic path and its dev/ino, so a different directory
/// swapped in at the same pathname is not mistaken for the same one.
///
/// No derived `PartialEq`/`Eq`: deriving it would compare
/// `path`, which contradicts the dev/ino rule (two spellings of one APFS object
/// canonicalize differently). Object identity is [`Self::same_object`]; `path` is
/// diagnostics only and must never appear in an identity comparison.
#[derive(Clone, Debug)]
pub struct DirIdentity {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl DirIdentity {
    /// Canonicalize, take symlink-following metadata, and reject a
    /// non-directory.
    pub fn of(path: &Path) -> Result<Self> {
        let canonical = fs::canonicalize(path)
            .with_context(|| format!("resolving directory {}", render_path(path)))?;
        let metadata = fs::metadata(&canonical)
            .with_context(|| format!("reading directory {}", render_path(&canonical)))?;
        if !metadata.is_dir() {
            anyhow::bail!("{} is not a directory", render_path(&canonical));
        }
        Ok(Self {
            path: canonical,
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }

    /// [`Self::of`] where absence is an answer rather than a failure.
    ///
    /// For "is this registered root an ancestor of that directory?", a root that
    /// positively is not there cannot be one, while an indeterminate
    /// error still aborts, because a directory whose existence is unknown must
    /// not be silently dropped from the candidate set.
    pub fn of_existing(path: &Path) -> Result<Option<Self>> {
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => Ok(Some(Self::of(path)?)),
            Ok(_) => Ok(None),
            Err(err) if is_absence(&err) => Ok(None),
            Err(err) => {
                Err(anyhow::Error::new(err)
                    .context(format!("reading directory {}", render_path(path))))
            }
        }
    }

    /// The canonical path at capture. For messages and for building paths below
    /// it. Never call this to decide identity.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// dev/ino equality, the only identity predicate.
    ///
    /// A strong signal, not a proof: inode numbers are reusable after deletion.
    /// macOS exposes `st_gen` for this, but on APFS `stat -f '%v'` reports `0`
    /// for every path tested, including across a `mkdir`/`rmdir`/`mkdir`
    /// cycle, so inode reuse remains a residual window. Do not add `st_gen`
    /// without re-verifying it on the target filesystem.
    pub fn same_object(&self, other: &Self) -> bool {
        self.dev == other.dev && self.ino == other.ino
    }
}

/// The result of re-checking a retained directory. Three states, not two:
/// "gone" and "replaced" call for different responses at the close-`cd` and
/// deferred-deletion sites, and collapsing them into one `false` is what makes a
/// rescue indistinguishable from a swap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirRecheck {
    Same,
    Missing,
    Replaced,
}

/// A directory some *deferred* action will act on: `cd` into it, or
/// `remove_dir_all` it.
///
/// It keeps two paths. `identity` was taken from the canonical path, but the
/// deferred action is handed `operational_path`, the spelling the caller
/// holds. Re-checking only the canonical target would miss a symlink inside
/// `operational_path` being retargeted, which would send `remove_dir_all` at
/// a different tree, so revalidation re-resolves `operational_path` from
/// scratch.
///
/// Fields are private so an operational path is never paired with an identity
/// captured from a different path. Three sites build one, all inside this
/// module: [`Self::capture`], which resolves the path
/// it is given; [`Self::from_parts`], used only by
/// [`RepoContext::retained_root`], whose two halves `anchor_with` captured
/// together; and [`AssessedWorkspace::retained`], which carries across an
/// identity the assessment already took from that same root.
#[derive(Clone, Debug)]
pub struct RetainedDir {
    operational_path: PathBuf,
    identity: DirIdentity,
    // A close retains the workspace marker as well as the outer directory.
    workspace_admin: Option<DirIdentity>,
}

impl RetainedDir {
    /// Resolve `operational_path` now and retain both it and the identity it
    /// currently has.
    pub fn capture(operational_path: &Path) -> Result<Self> {
        Ok(Self {
            operational_path: operational_path.to_path_buf(),
            identity: DirIdentity::of(operational_path)?,
            workspace_admin: None,
        })
    }

    /// Pair an operational path with an identity already captured from that
    /// same path.
    ///
    /// Private: like `AssessedWorkspace::retained`, it cannot check
    /// its own precondition, so it stays where its caller is visible. See the
    /// type doc above.
    fn from_parts(operational_path: PathBuf, identity: DirIdentity) -> Self {
        Self {
            operational_path,
            identity,
            workspace_admin: None,
        }
    }

    pub(crate) fn with_workspace_admin(mut self) -> Result<Self> {
        self.workspace_admin = Some(DirIdentity::of(&self.operational_path.join(".jj"))?);
        Ok(self)
    }

    pub fn operational_path(&self) -> &Path {
        &self.operational_path
    }

    pub(crate) fn same_identity(&self, identity: &DirIdentity) -> bool {
        self.identity.same_object(identity)
    }

    /// Re-resolve `operational_path` from scratch and compare dev/ino. Every
    /// caller treats `Err` as refusal, quoting the error text.
    ///
    /// `NotFound` is not split by which component was missing:
    /// `fs::metadata`/`canonicalize` do not report that, and "the path resolves
    /// nowhere" is the close-`cd` rescue case either way, including when the
    /// removed workspace root was an ancestor of the launch subdirectory.
    pub fn recheck(&self) -> Result<DirRecheck> {
        let canonical = match fs::canonicalize(&self.operational_path) {
            Ok(canonical) => canonical,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(DirRecheck::Missing),
            Err(err) if err.kind() == ErrorKind::NotADirectory => return Ok(DirRecheck::Replaced),
            Err(err) => {
                return Err(anyhow::Error::new(err).context(format!(
                    "re-resolving {}",
                    render_path(&self.operational_path)
                )));
            }
        };
        let metadata = match fs::metadata(&canonical) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(DirRecheck::Missing),
            Err(err) if err.kind() == ErrorKind::NotADirectory => return Ok(DirRecheck::Replaced),
            Err(err) => {
                return Err(anyhow::Error::new(err)
                    .context(format!("re-reading {}", render_path(&canonical))));
            }
        };
        if !metadata.is_dir() {
            return Ok(DirRecheck::Replaced);
        }
        // Through `same_object`, the module's one identity predicate.
        let current = DirIdentity {
            path: canonical,
            dev: metadata.dev(),
            ino: metadata.ino(),
        };
        Ok(if current.same_object(&self.identity) {
            DirRecheck::Same
        } else {
            DirRecheck::Replaced
        })
    }

    /// Resolve `other` now and compare it to the retained identity.
    ///
    /// Needed wherever a freshly discovered path must be proved to be the
    /// retained directory: [`Self::recheck`] only re-resolves the path already
    /// held, so it cannot see a workspace re-registered at a different path.
    pub fn same_object_at(&self, other: &Path) -> Result<bool> {
        Ok(DirIdentity::of(other)?.same_object(&self.identity))
    }
}

/// What a guarded recursive delete actually did.
///
/// Separate from whatever decided to delete, because [`remove_retained_dir`]
/// rechecks again immediately before the deletion: without its own type the
/// caller could not report what happened in that interval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardedRemoval {
    Removed,
    NothingToRemove,
    Refused(String),
}

/// Return `Ok(())` if the path still identifies the directory selected for
/// deletion. Otherwise, return the reason to skip deletion.
///
/// A missing directory means there's nothing left to remove. Refuse deletion
/// if the directory was replaced, if we can't verify a retained `.jj` directory,
/// or if an I/O error prevents the check.
///
/// The last path component can't be a symlink because `remove_dir_all` would
/// remove only the link. Symlinks higher up the path are fine.
pub(crate) fn removal_verdict(retained: &RetainedDir) -> Result<(), GuardedRemoval> {
    match retained.recheck() {
        Ok(DirRecheck::Same) => match fs::symlink_metadata(retained.operational_path()) {
            Ok(metadata) if metadata.is_symlink() => Err(GuardedRemoval::Refused(format!(
                "it is a symlink, and the files were kept at {}",
                render_path(retained.identity.path())
            ))),
            Ok(_)
                if let Some(admin) = &retained.workspace_admin
                    && !DirIdentity::of(&retained.operational_path.join(".jj"))
                        .is_ok_and(|now| now.same_object(admin)) =>
            {
                Err(GuardedRemoval::Refused(
                    "could not verify the original .jj directory, so the files were kept".into(),
                ))
            }
            Ok(_) => Ok(()),
            Err(e) => Err(GuardedRemoval::Refused(format!("{e}"))),
        },
        Ok(DirRecheck::Missing) => Err(GuardedRemoval::NothingToRemove),
        Ok(DirRecheck::Replaced) => Err(GuardedRemoval::Refused(
            "it was replaced between the check and the deletion".to_string(),
        )),
        Err(e) => Err(GuardedRemoval::Refused(format!("{e:#}"))),
    }
}

/// Recheck the retained directory immediately before `remove_dir_all`.
///
/// Forget the workspace while the directory and colocated gitlink are still
/// intact so jj can unlink and prune the Git worktree before deletion.
///
/// Every deferred recursive delete in ji goes through this, by way of
/// [`crate::commands::removal::remove_workspace_files`], which first looks for
/// other workspaces in the directory: close's pending workspace-file removal on
/// both surfaces, and the creation unwind's destination cleanup. Deciding to
/// delete and deleting can be separated by a user confirmation and a redraw,
/// and `remove_dir_all` cannot be undone, so the interval gets its own check.
pub fn remove_retained_dir(retained: &RetainedDir) -> GuardedRemoval {
    if let Err(verdict) = removal_verdict(retained) {
        return verdict;
    }
    match fs::remove_dir_all(retained.operational_path()) {
        Ok(()) => GuardedRemoval::Removed,
        Err(e) => GuardedRemoval::Refused(format!("{e}")),
    }
}

/// How `.jj/repo` referred to a repository. Both forms are legitimate, so a
/// variant reachable from either must not claim pointer bytes it never read.
///
/// `stored` is raw bytes: the pointer need not be UTF-8, and decoding it
/// lossily would destroy the injectivity the diagnostics depend on. A message
/// names exactly the fields its variant carries, so interpolating an absent
/// one is a compile error rather than an empty string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoReference {
    Directory { resolved: PathBuf },
    Pointer { stored: Vec<u8>, resolved: PathBuf },
}

impl RepoReference {
    /// The repository directory this reference resolved to.
    pub fn resolved(&self) -> &Path {
        match self {
            Self::Directory { resolved } | Self::Pointer { resolved, .. } => resolved,
        }
    }

    /// The pointer bytes, when the reference came from a pointer file.
    pub fn stored(&self) -> Option<&[u8]> {
        match self {
            Self::Directory { .. } => None,
            Self::Pointer { stored, .. } => Some(stored),
        }
    }
}

impl fmt::Display for RepoReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Directory { resolved } => {
                write!(f, "the repository directory {}", render_path(resolved))
            }
            Self::Pointer { stored, resolved } => write!(
                f,
                "the pointer {}, which resolves to {}",
                render_bytes(stored),
                render_path(resolved)
            ),
        }
    }
}

/// Positively established non-attachment. Every variant is *proof*; an
/// indeterminate observation is an `Err`, never one of these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkBreak {
    /// `.jj` absent, or metadata says it is not a directory.
    NoJjDir,
    /// `.jj` is present but `.jj/repo` is absent or a dangling symlink.
    MissingRepoEntry { path: PathBuf },
    /// `.jj/repo` is neither a regular file nor a directory.
    InvalidRepoEntry { path: PathBuf },
    /// The pointer was read and names a path that does not exist, so there is
    /// nothing resolved to report.
    DanglingPointer { stored: Vec<u8> },
    /// The reference resolves to something that is not a directory.
    NotARepoDir { reference: RepoReference },
    /// The reference resolves to a *different* repository directory.
    DifferentRepoDir { reference: RepoReference },
}

impl fmt::Display for LinkBreak {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoJjDir => write!(f, "it has no .jj directory"),
            Self::MissingRepoEntry { path } => {
                write!(f, "its repository entry {} is missing", render_path(path))
            }
            Self::InvalidRepoEntry { path } => write!(
                f,
                "its repository entry {} is neither a file nor a directory",
                render_path(path)
            ),
            Self::DanglingPointer { stored } => write!(
                f,
                "its repository pointer {} names a path that does not exist",
                render_bytes(stored)
            ),
            Self::NotARepoDir { reference } => {
                write!(f, "{reference} is not a directory")
            }
            Self::DifferentRepoDir { reference } => {
                write!(f, "{reference} belongs to a different repository")
            }
        }
    }
}

/// Why a workspace is not usable as a workspace *of this repository*.
/// A diagnostic explains a state to the user; its wording never selects one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceIssue {
    /// No usable root. `None` means jj supplied no recorded or renderable path.
    /// `Some` means resolving the recorded root itself failed with an error
    /// other than NotFound/NotADirectory. Neither is positive proof of absence.
    RootUnavailable {
        root: Option<PathBuf>,
        diagnostic: String,
    },
    /// A known path whose metadata positively reports absence or a
    /// non-directory.
    MissingRoot { root: PathBuf },
    /// The root exists and is positively established as not attached here.
    Unlinked(LinkBreak),
}

impl WorkspaceIssue {
    /// Whether there is still a directory to `cd` into.
    ///
    /// `switch` runs no jj command in the destination; it resolves a name and
    /// writes a shell `cd` directive. A workspace that is broken but present is
    /// where the user needs to go to repair it, so `switch` warns and proceeds.
    /// `MissingRoot` has no directory: that is positive proof of absence.
    /// `RootUnavailable` establishes neither a usable directory nor absence:
    /// jj supplied no path, or ji could not resolve the recorded path.
    pub fn has_usable_root(&self) -> bool {
        match self {
            Self::RootUnavailable { .. } | Self::MissingRoot { .. } => false,
            Self::Unlinked(_) => true,
        }
    }
}

impl fmt::Display for WorkspaceIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootUnavailable {
                root: None,
                diagnostic,
            } => write!(f, "jj supplied no root for it: {}", render_line(diagnostic)),
            Self::RootUnavailable {
                root: Some(root),
                diagnostic,
            } => write!(
                f,
                "its root {} cannot be resolved: {}",
                render_path(root),
                render_line(diagnostic)
            ),
            Self::MissingRoot { root } => {
                write!(f, "its root {} is missing", render_path(root))
            }
            Self::Unlinked(break_) => write!(f, "{break_}"),
        }
    }
}

/// Only offer a command when its argument can be copied literally.
/// The close preview also delimits plain names with quotes.
pub(crate) fn forget_command(name: &str, quote_plain: bool) -> Option<String> {
    let mut word = jujutsu::shell_quote_name(name)?;
    if quote_plain && word == name {
        word = format!("'{name}'");
    }
    let end_options = if name.starts_with('-') { "-- " } else { "" };
    Some(format!("jj workspace forget {end_options}{word}"))
}

/// The repair for one issue. Per variant because the right action differs, and
/// for `DifferentRepoDir` the obvious action is the wrong one.
///
/// Every caller shows it right after the issue's own text, so it adds to the
/// diagnosis instead of restating it.
///
/// The protection phase's advisory, the involved-workspace error, the TUI's
/// selected-row guidance and the switch warning all read from here.
///
/// jj has no relink command: its workspace commands are add, forget, list,
/// remove, rename, root and update-stale
/// (jj 0.48.0, `cli/src/commands/workspace/mod.rs:57-65`). Every repair remains
/// the user's to perform; ji describes the choices without rewriting pointers.
/// Advice follows the state, not the diagnostic's words: `MissingRoot` is
/// positive proof of absence, so restoring it is appropriate. An unresolvable
/// root may still be present, so first check its path and readability.
pub fn repair_advice(name: &str, issue: &WorkspaceIssue) -> String {
    let forget = match forget_command(name, false) {
        Some(command) => format!("`{command}` drops the registration in this repository."),
        None => "forget this workspace to drop its registration in this repository.".to_string(),
    };
    match issue {
        WorkspaceIssue::MissingRoot { .. } => format!("Restore the directory, or {forget}"),
        WorkspaceIssue::RootUnavailable { root: None, .. } => {
            format!("There is no recorded or renderable path for this workspace; {forget}")
        }
        WorkspaceIssue::RootUnavailable { root: Some(_), .. } => format!(
            "Check that the path exists and is readable (a symbolic-link loop or permissions \
             problem may prevent resolution), restore it, or {forget}"
        ),
        WorkspaceIssue::Unlinked(LinkBreak::DanglingPointer { .. }) => format!(
            "This usually means the repository directory was renamed or moved. Correct the \
             pointer, then run `jj workspace update-stale` there; alternatively {forget}"
        ),
        WorkspaceIssue::Unlinked(LinkBreak::MissingRepoEntry { .. }) => format!(
            "Its `.jj` directory survived but the repository pointer inside it is gone. Recreate \
             the pointer, or {forget}"
        ),
        WorkspaceIssue::Unlinked(LinkBreak::NoJjDir) => format!(
            "Its working-copy state is gone too, so repointing is not enough. Restore the \
             directory from a backup, or {forget}"
        ),
        WorkspaceIssue::Unlinked(
            LinkBreak::InvalidRepoEntry { .. } | LinkBreak::NotARepoDir { .. },
        ) => format!(
            "That entry is not a usable repository reference. Inspect it before replacing it — \
             something other than jj may be using the name. Otherwise {forget}"
        ),
        WorkspaceIssue::Unlinked(LinkBreak::DifferentRepoDir { .. }) => format!(
            "Do NOT simply repoint it: it currently belongs to another repository, and \
             repointing could damage a legitimate workspace of that one. Verify which repository \
             owns the directory first; if this repository's registration is the stale one, {forget}"
        ),
    }
}

/// A `cd` destination, not an [`AssessedWorkspace`].
///
/// `switch` may land on a broken workspace, while an `AssessedWorkspace` can
/// only exist for `Attached`. This carries the retained directory identity, to
/// detect replacement before the directive is emitted, plus the issue that made
/// it broken, so the warning can name it.
///
/// `issue` is what was true when the row was selected. It is never the basis
/// for the decision: [`RepoContext::revalidate_switch_target`] re-derives it.
#[derive(Clone, Debug)]
pub struct SwitchTarget {
    pub name: String,
    /// The exact path the `cd` will use.
    pub dir: RetainedDir,
    /// `None` ⇒ attached at selection time.
    pub issue: Option<WorkspaceIssue>,
}

/// What [`RepoContext::revalidate_switch_target`] decided.
///
/// Three outcomes: a bare `bool` cannot carry warn-and-proceed, and a `Result`
/// would make "go there, it is broken" look like a failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwitchDisposition {
    Proceed,
    ProceedWithWarning(String),
    Refuse(String),
}

/// The outcome of one assessment.
///
/// `Attached` carries the assessed root's [`DirIdentity`], because attachment
/// alone answers "does this pointer lead to my repo?", not "is this still the
/// directory I assessed?": a root replaced by another workspace of the same
/// repo classifies `Attached` either way, and a path comparison misses it.
#[derive(Clone, Debug)]
pub enum WorkspaceAssessment {
    Attached(DirIdentity),
    Issue(WorkspaceIssue),
}

/// The retained handle for an attached workspace. Re-assessment compares the
/// current identity against the one captured here; a fresh `Attached(..)` on
/// its own proves nothing.
///
/// Fields are private, with [`RepoContext::assess_workspace`] as the sole
/// construction boundary, so no caller can assemble a handle from an arbitrary
/// name/root/identity triple.
#[derive(Clone, Debug)]
pub struct AssessedWorkspace {
    name: String,
    root: PathBuf,
    identity: DirIdentity,
}

impl AssessedWorkspace {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn identity(&self) -> &DirIdentity {
        &self.identity
    }

    /// The same directory as a [`RetainedDir`], without re-resolving it.
    ///
    /// A fresh `capture` could retain a directory swapped in after the
    /// assessment; this carries the assessed identity across unchanged.
    pub fn retained(&self) -> RetainedDir {
        RetainedDir::from_parts(self.root.clone(), self.identity.clone())
    }
}

/// The repository ji is operating on, discovered once and threaded everywhere.
///
/// Holds the default workspace root (what `--repository` points at), the
/// resolved `<default>/.jj/repo` directory, the root directory's own identity,
/// and the current workspace it was anchored from. The first three are what a
/// repo-root call needs: the repo directory is what a workspace's pointer must
/// lead to, and the root's identity is what catches the root itself being
/// replaced at the same pathname. The fourth is for the directories ji reads and
/// writes without ever spawning jj against them.
#[derive(Clone, Debug)]
pub struct RepoContext {
    root: PathBuf,
    repo_dir: DirIdentity,
    root_identity: DirIdentity,
    /// The workspace this operation was anchored from, retained for the same
    /// reason as `root_identity`: `JI_LOG=1` writes `.ji/subprocess.log` there
    /// and spawns no jj doing it, so no command builder guards that write.
    ///
    /// Not an [`AssessedWorkspace`]: that type carries a `name`,
    /// which jj commands use (`jj workspace forget -- <name>`, the `<name>@`
    /// revset), and the current workspace's name is not derivable from
    /// `jj workspace root`; recovering it would cost a `jj workspace list` on
    /// every ji invocation. The guard is as strong without it.
    current_root: PathBuf,
    current_identity: DirIdentity,
    /// The environment every jj subprocess built from this context runs with.
    ///
    /// `Inherited` in the application. Tests supply `JjEnv::exact(..)` so the
    /// hermetic boundary reaches the in-process `ji::jujutsu`/`ji::commands`
    /// calls that never spawn the `ji` binary. See [`JjEnv`].
    env: jujutsu::JjEnv,
    /// One templates.log read per anchored session, shared by cloned contexts.
    log_template: std::sync::Arc<std::sync::OnceLock<Result<String, String>>>,
    /// Shared with effect workers; only an actual ignore-WC dispatch arms it.
    iwc_mutation_dispatched: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Test-only seam: runs immediately before each identity proof, with the
    /// 0-based index of that proof. See [`Self::set_phase_hook`].
    #[cfg(test)]
    phase_hook: Option<PhaseHook>,
    /// Let the worker's caller know it encountered a held repository lock.
    #[cfg(test)]
    pub(crate) repo_wait: std::sync::Arc<std::sync::OnceLock<std::sync::mpsc::Sender<()>>>,
}

/// Registered roots sorted by what one identity read established.
#[derive(Clone, Debug)]
pub struct RegisteredRoots {
    pub identified: Vec<(usize, DirIdentity)>,
    pub unresolvable: Vec<UnresolvableRoot>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnresolvableRoot {
    pub index: usize,
    pub root: PathBuf,
    pub error: String,
}

/// Which registered root is the workspace this operation was anchored from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CurrentMatch {
    One(usize),
    NoMatch { unresolvable: Vec<UnresolvableRoot> },
    Ambiguous(Vec<usize>),
}

/// The nearest ancestor holding a `.jj` directory, read fresh on canonical ancestry.
/// Mirrors workspace discovery (jj 0.48.0, `cli/src/cli_util.rs:3321-3325`),
/// but preserves errors when an ancestor cannot be read.
pub fn nearest_jj_ancestor(dir: &Path) -> Result<Option<DirIdentity>> {
    let canonical =
        fs::canonicalize(dir).with_context(|| format!("resolving {}", render_path(dir)))?;
    for ancestor in canonical.ancestors() {
        let marker = ancestor.join(".jj");
        match fs::metadata(&marker) {
            Ok(metadata) if metadata.is_dir() => return DirIdentity::of(ancestor).map(Some),
            Ok(_) => {}
            Err(err) if is_absence(&err) => {}
            Err(err) => {
                return Err(err).with_context(|| format!("reading {}", render_path(&marker)));
            }
        }
    }
    Ok(None)
}

/// A hook fired before every identity proof, and the count of proofs so far.
///
/// Some properties are about when a check runs, not whether it passes: that a
/// phase re-proves between two of its own steps, that `UpdateStaleSequence`
/// refuses at its backup read and again at its update, that a directory
/// replaced after an assessment is caught. A repoint made before a phase begins
/// cannot distinguish "checked twice" from "checked once"; both produce one
/// refusal.
///
/// Rather than a flaky end-to-end race, the test names which proof to break on
/// and asserts the phase's behavior after that point.
///
/// Cloned with the context: an effect's job runs on a clone of it, and a hook
/// lost in the clone would stop firing where the deferred phases run.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct PhaseHook {
    proofs: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    #[allow(clippy::type_complexity)]
    run: std::sync::Arc<dyn Fn(usize) + Send + Sync>,
}

#[cfg(test)]
impl std::fmt::Debug for PhaseHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhaseHook")
            .field("proofs", &self.proofs)
            .finish_non_exhaustive()
    }
}

/// The outcome of re-proving a retained directory against this repository.
///
/// Three states rather than a `bool` because the wordings differ per site: a
/// directory that is no longer a workspace of this repository is a different
/// report from one swapped for a genuinely attached sibling.
enum Attachment {
    Same,
    Replaced,
    Issue(WorkspaceIssue),
}

impl RepoContext {
    /// Read each root's dev/ino once, following symlinks. Empty paths,
    /// NotFound/NotADirectory and present non-directories count as absent.
    pub fn registered_roots<'p>(
        &self,
        roots: impl IntoIterator<Item = &'p Path>,
    ) -> RegisteredRoots {
        let mut registered = RegisteredRoots {
            identified: Vec::new(),
            unresolvable: Vec::new(),
        };
        for (index, root) in roots.into_iter().enumerate() {
            if root.as_os_str().is_empty() {
                continue;
            }
            match fs::metadata(root) {
                Ok(metadata) if metadata.is_dir() => registered.identified.push((
                    index,
                    DirIdentity {
                        path: root.to_path_buf(),
                        dev: metadata.dev(),
                        ino: metadata.ino(),
                    },
                )),
                Ok(_) => {}
                Err(err) if is_absence(&err) => {}
                Err(err) => registered.unresolvable.push(UnresolvableRoot {
                    index,
                    root: root.to_path_buf(),
                    error: err.to_string(),
                }),
            }
        }
        registered
    }

    pub fn match_current_root<'p>(
        &self,
        roots: impl IntoIterator<Item = &'p Path>,
    ) -> CurrentMatch {
        let registered = self.registered_roots(roots);
        let matches: Vec<usize> = registered
            .identified
            .iter()
            .filter(|(_, identity)| identity.same_object(&self.current_identity))
            .map(|(index, _)| *index)
            .collect();
        match matches.as_slice() {
            [] => CurrentMatch::NoMatch {
                unresolvable: registered.unresolvable,
            },
            [index] => CurrentMatch::One(*index),
            _ => CurrentMatch::Ambiguous(matches),
        }
    }

    /// Whether a retained directory is the workspace this operation was anchored from.
    pub fn is_current_workspace(&self, dir: &RetainedDir) -> bool {
        dir.identity.same_object(&self.current_identity)
    }

    /// The only constructor.
    ///
    /// There is no `anchor(root: &Path)`: a caller-supplied root cannot be
    /// trusted, because `jujutsu::workspace_root()` runs from the current
    /// workspace, loads repository A, and merely reads A's registered path for
    /// `default`. If that path has already become a valid workspace of
    /// repository B, anchoring on it would authenticate B and every guarded call
    /// afterwards would be consistently wrong. So discovery is one operation:
    ///
    /// 1. bootstrap the current workspace root (the pre-context exception);
    /// 2. resolve and retain the repository directory reached through it (= A),
    ///    and retain that workspace root's own identity: ji writes into it
    ///    (`JI_LOG=1`) without spawning jj, so nothing else would prove it;
    /// 3. ask A for its registered `default` root;
    /// 4. require that root's own `.jj/repo` to `same_object` the retained A;
    /// 5. broken, foreign or indeterminate ⇒ fatal.
    ///
    /// Every CLI and TUI entry path uses this; nothing re-anchors.
    ///
    /// Step 2 must run before step 3. Both
    /// bootstrap queries resolve their repository from the process working
    /// directory (jj has no way to say "the repository at this directory",
    /// only "the repository reachable from this workspace"), so if the two ran
    /// back to back, a `.jj/repo` retargeted from A to B between them would make
    /// the second query answer for B, and a context anchored on B's own
    /// default root is internally consistent, so nothing downstream could
    /// notice. Retaining A first turns that into a step-4 mismatch.
    ///
    /// Retaining alone is not enough for step 3: the second query asks
    /// whatever repository the working directory reaches at that moment, and
    /// a registry records a path without proving the workspace there belongs to
    /// it. A stable retarget to B could therefore return B's registered `default`,
    /// which step 4 would accept if it happens to be some other workspace of A.
    /// Since the retarget is the precondition, the query is bracketed by a
    /// second resolve of the same directory and both must reach the same object.
    ///
    /// Two residual windows remain: a retarget that lands before step 2, and
    /// one that retargets and restores around the query. Neither is closable
    /// without a jj flag that does not exist.
    pub fn discover() -> Result<Self> {
        // 1.
        let current = jujutsu::current_workspace_root()
            .context("locating the current workspace to anchor this operation")?;
        Self::discover_from(&current)
    }

    /// [`Self::discover`] from an explicit current workspace instead of the
    /// process working directory.
    ///
    /// Not the `anchor(root)` that [`Self::discover`] rules out: the supplied
    /// path is the current workspace, whose repository is resolved and retained
    /// here, the same trust model `discover` applies to the working directory.
    /// The `default` root is never supplied; it is derived and cross-checked.
    pub fn discover_from(current_workspace_root: &Path) -> Result<Self> {
        Self::discover_from_with_env(current_workspace_root, jujutsu::JjEnv::Inherited)
    }

    /// [`Self::discover_from`] with an explicit subprocess environment.
    ///
    /// The environment has to arrive here rather than be attached to a
    /// finished context: discovery spawns jj at step 3 below, so attaching it
    /// afterwards would leave construction, and the process-wide version probe
    /// behind it, running with the ambient environment.
    ///
    /// Public, not `#[cfg(test)]`: the integration binaries link `ji` as an
    /// ordinary dependency, so `cfg(test)` items are invisible to them.
    pub fn discover_from_with_env(
        current_workspace_root: &Path,
        env: jujutsu::JjEnv,
    ) -> Result<Self> {
        // 2. Retain the repository reached through it, before asking that
        // repository anything.
        let through_current = Self::resolve_anchor_repo(current_workspace_root, "current")?;
        // 3. Pinned to this workspace with `--repository`, so the question is
        // "what does this repository call its default workspace".
        let default_root = jujutsu::default_workspace_root_via(current_workspace_root, &env)
            .context("locating the default workspace to anchor this operation")?;
        // 3a. That query still resolved its repository through this workspace's
        // `.jj/repo`, one filesystem read after step 2 read it. Require the
        // directory to still lead to the same repository, so the answer
        // provably came from the repository that was retained.
        if !Self::resolve_anchor_repo(current_workspace_root, "current")?
            .same_object(&through_current)
        {
            anyhow::bail!(
                "the current workspace at {} was repointed at another repository while this \
                 operation was being anchored; retry",
                render_path(current_workspace_root)
            );
        }
        // 4-5.
        Self::anchor_with(through_current, current_workspace_root, &default_root)
            .map(|ctx| ctx.with_env(env))
    }

    /// The environment jj subprocesses built from this context run with.
    pub(crate) fn env(&self) -> &jujutsu::JjEnv {
        &self.env
    }

    pub(crate) fn mark_iwc_mutation_dispatched(&self) {
        self.iwc_mutation_dispatched
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn take_iwc_mutation_dispatched(&self) -> bool {
        self.iwc_mutation_dispatched
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn cached_log_template(&self) -> Result<&str> {
        self.log_template
            .get_or_init(|| {
                jujutsu::run_jj(self, &["config", "get", "templates.log"])
                    .map_err(|error| format!("{error:#}"))
            })
            .as_deref()
            .map_err(|error| anyhow::anyhow!("reading templates.log: {error}"))
    }

    /// Attach a subprocess environment. Private: the environment must be
    /// supplied to [`Self::discover_from_with_env`] so it also covers discovery,
    /// and a public setter would make it look optional.
    fn with_env(mut self, env: jujutsu::JjEnv) -> Self {
        self.env = env;
        self
    }

    /// The filesystem half of [`Self::discover`] (steps 2, 4 and 5), with both
    /// roots supplied instead of queried, so it is reachable without a
    /// process-wide `chdir`.
    ///
    /// Unlike a bare `anchor(root)`, it takes both roots and performs step 4's
    /// cross-check between them. It is `#[cfg(test)]` so production code cannot
    /// reach a form that skips the bootstrap queries and supplies a
    /// `default_root` of its own choosing.
    ///
    /// `pub(crate)` under that gate so the TUI's in-crate tests can build a
    /// real context over a filesystem-only repo tree; [`Self::for_test`] fails
    /// every guarded call and cannot exercise the assess-before-probe paths.
    #[cfg(test)]
    pub(crate) fn anchor_between(current_ws_root: &Path, default_root: &Path) -> Result<Self> {
        Self::anchor_between_with_env(current_ws_root, default_root, jujutsu::JjEnv::Inherited)
    }

    /// [`Self::anchor_between`] with an explicit subprocess environment.
    ///
    /// Most callers of `anchor_between` build over a filesystem-only `.jj`
    /// tree and never spawn jj at all, so `Inherited` is both correct and
    /// unobservable for them. This variant is for the fixtures backed by a real
    /// repository, where the resulting context does spawn jj and must stay
    /// inside the fixture's boundary.
    #[cfg(test)]
    pub(crate) fn anchor_between_with_env(
        current_ws_root: &Path,
        default_root: &Path,
        env: jujutsu::JjEnv,
    ) -> Result<Self> {
        let through_current = Self::resolve_anchor_repo(current_ws_root, "current")?;
        Self::anchor_with(through_current, current_ws_root, default_root).map(|c| c.with_env(env))
    }

    /// Steps 4-5: the registered `default` root must reach the repository
    /// already retained through the current workspace.
    fn anchor_with(
        through_current: DirIdentity,
        current_ws_root: &Path,
        default_root: &Path,
    ) -> Result<Self> {
        let through_default = Self::resolve_anchor_repo(default_root, "default")?;
        if !through_current.same_object(&through_default) {
            anyhow::bail!(
                "the default workspace at {} belongs to a different repository than the current \
                 workspace at {}; refusing to anchor",
                render_path(default_root),
                render_path(current_ws_root)
            );
        }
        Ok(Self {
            root: default_root.to_path_buf(),
            repo_dir: through_default,
            root_identity: DirIdentity::of(default_root)?,
            current_root: current_ws_root.to_path_buf(),
            current_identity: DirIdentity::of(current_ws_root)?,
            // Overridden by `with_env` when the caller supplied one; the
            // default is what production wants.
            env: jujutsu::JjEnv::Inherited,
            log_template: std::sync::Arc::default(),
            iwc_mutation_dispatched: std::sync::Arc::default(),
            #[cfg(test)]
            phase_hook: None,
            #[cfg(test)]
            repo_wait: std::sync::Arc::default(),
        })
    }

    /// Resolve one anchoring root, turning every non-`Resolved` outcome into a
    /// fatal error: at anchoring time a broken or indeterminate root has no
    /// skip semantics, because there is nothing yet to skip from.
    fn resolve_anchor_repo(ws_root: &Path, which: &str) -> Result<DirIdentity> {
        match resolve_repo_reference(ws_root)? {
            RepoResolution::Resolved { repo_dir, .. } => Ok(repo_dir),
            RepoResolution::Issue(issue) => anyhow::bail!(
                "the {which} workspace at {} is not usable as a workspace of this repository: \
                 {issue}",
                render_path(ws_root)
            ),
        }
    }

    /// The default workspace root, which `--repository` points at.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The retained resolved repository directory, re-verified first.
    ///
    /// Callers must never reconstruct `root().join(".jj/repo")`: for a linked
    /// workspace that path is a regular pointer file, so the naive join is
    /// wrong wherever the anchor is not the repo-holding workspace.
    pub fn repo_dir(&self) -> Result<&Path> {
        self.ensure_current()?;
        Ok(self.repo_dir.path())
    }

    /// Whether `dir` is this repository's directory (`<default>/.jj/repo`), as
    /// retained when it was anchored.
    pub(crate) fn is_repo_dir(&self, dir: &DirIdentity) -> bool {
        dir.same_object(&self.repo_dir)
    }

    /// Classify a workspace root against this repository.
    pub fn assess(&self, root: WorkspaceRoot<'_>) -> Result<WorkspaceAssessment> {
        let ws_root = match root {
            // Step 0: no filesystem call, because there is no path to examine.
            WorkspaceRoot::Unavailable(diagnostic) => {
                return Ok(WorkspaceAssessment::Issue(
                    WorkspaceIssue::RootUnavailable {
                        root: None,
                        diagnostic: diagnostic.to_string(),
                    },
                ));
            }
            WorkspaceRoot::Resolved(ws_root) => ws_root,
        };
        // Fired here rather than at the top, and in `assess` rather than in
        // `still_attached`:
        //
        // - `assess`/`assess_workspace` are reachable directly (the TUI's
        //   `reassess_workspaces` is one such caller), not only through the
        //   `ensure_*` family.
        // - Step 0 above touches no filesystem, so counting it would make
        //   `proofs_taken` count calls rather than proofs and shift every later
        //   index.
        #[cfg(test)]
        self.fire_phase_hook();
        match resolve_repo_reference(ws_root)? {
            RepoResolution::Issue(issue) => Ok(WorkspaceAssessment::Issue(issue)),
            RepoResolution::Resolved {
                repo_dir,
                reference,
            } => {
                // Step 6.
                if repo_dir.same_object(&self.repo_dir) {
                    Ok(WorkspaceAssessment::Attached(DirIdentity::of(ws_root)?))
                } else {
                    Ok(WorkspaceAssessment::Issue(WorkspaceIssue::Unlinked(
                        LinkBreak::DifferentRepoDir { reference },
                    )))
                }
            }
        }
    }

    /// Classify a workspace-list entry. Goes through `root_state()`, so an
    /// entry whose path/diagnostic pair is impossible fails closed here rather
    /// than being assessed as if it had a root.
    pub fn assess_entry(&self, entry: &jujutsu::WorkspaceEntry) -> Result<WorkspaceAssessment> {
        self.assess(entry.root_state()?)
    }

    /// [`Self::assess_entry`] and [`Self::assess_workspace`] in one step, for
    /// the callers that want a usable handle or the reason there is none.
    pub fn assess_entry_as_workspace(
        &self,
        entry: &jujutsu::WorkspaceEntry,
    ) -> Result<std::result::Result<AssessedWorkspace, WorkspaceIssue>> {
        self.assess_workspace(&entry.name, entry.root_state()?)
    }

    /// Promote an assessment to a retained handle, or return the issue.
    ///
    /// The nested `Result` is deliberate: the outer one is "the assessment could
    /// not be made" (indeterminate ⇒ abort), the inner one is "the assessment
    /// was made and the workspace is not attached".
    pub fn assess_workspace(
        &self,
        name: &str,
        root: WorkspaceRoot<'_>,
    ) -> Result<std::result::Result<AssessedWorkspace, WorkspaceIssue>> {
        match self.assess(root)? {
            WorkspaceAssessment::Attached(identity) => {
                let WorkspaceRoot::Resolved(ws_root) = root else {
                    unreachable!("an unavailable root cannot classify as attached");
                };
                Ok(Ok(AssessedWorkspace {
                    name: name.to_string(),
                    root: ws_root.to_path_buf(),
                    identity,
                }))
            }
            WorkspaceAssessment::Issue(issue) => Ok(Err(issue)),
        }
    }

    /// Fail-closed re-check, run before a phase's first repo-root jj call and
    /// inside every repo-root command builder.
    ///
    /// Re-resolves the root-side relationship rather than re-stat'ing the
    /// retained target, so it catches same-path directory replacement (dev/ino),
    /// `.jj`/`.jj/repo` symlink retargeting, disappearance, and indeterminate
    /// I/O. [`RetainedDir::recheck`] is not sufficient here and is reserved
    /// for the deferred-deletion guards: if `<default>/.jj/repo` is a symlink to
    /// repo directory A and is retargeted to B while A stays untouched,
    /// re-stat'ing A still matches, yet the next repo-root jj call loads B.
    pub fn ensure_current(&self) -> Result<()> {
        match self
            .still_attached(&self.root, &self.root_identity)
            .map_err(IdentityRefusal::transparent)?
        {
            Attachment::Same => Ok(()),
            Attachment::Replaced => Err(IdentityRefusal::message(format!(
                "the repository root directory at {} was replaced since this operation was \
                 anchored",
                render_path(&self.root)
            ))
            .into()),
            Attachment::Issue(issue) => Err(IdentityRefusal::message(format!(
                "repository identity changed: {issue}"
            ))
            .into()),
        }
    }

    /// Install a hook that runs immediately before every identity proof,
    /// receiving the 0-based index of that proof.
    ///
    /// The index makes a phase's internal structure assertable: break on proof
    /// 1 and the phase's second check is the one that refuses. `proofs_taken`
    /// afterwards says how many ran, so "this phase proves twice" is testable.
    #[cfg(test)]
    pub(crate) fn set_phase_hook(&mut self, run: impl Fn(usize) + Send + Sync + 'static) {
        self.phase_hook = Some(PhaseHook {
            proofs: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            run: std::sync::Arc::new(run),
        });
    }

    /// How many identity proofs have run since [`Self::set_phase_hook`].
    #[cfg(test)]
    pub(crate) fn proofs_taken(&self) -> usize {
        self.phase_hook
            .as_ref()
            .map_or(0, |h| h.proofs.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[cfg(test)]
    fn fire_phase_hook(&self) {
        if let Some(hook) = &self.phase_hook {
            let n = hook
                .proofs
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (hook.run)(n);
        }
    }

    /// Re-resolve `root`'s relationship to this repository and compare it with
    /// the identity retained when it was first proved.
    ///
    /// The shared body of [`Self::ensure_current`],
    /// [`Self::ensure_current_workspace`] and [`Self::ensure_workspace`]. Each
    /// keeps its own wording, which is why this returns a verdict rather than a
    /// `Result<()>`.
    ///
    /// Re-assesses rather than re-stat'ing the retained target, for the reason
    /// given on [`Self::ensure_current`].
    fn still_attached(&self, root: &Path, retained: &DirIdentity) -> Result<Attachment> {
        Ok(match self.assess(WorkspaceRoot::Resolved(root))? {
            WorkspaceAssessment::Attached(identity) if identity.same_object(retained) => {
                Attachment::Same
            }
            WorkspaceAssessment::Attached(_) => Attachment::Replaced,
            WorkspaceAssessment::Issue(issue) => Attachment::Issue(issue),
        })
    }

    /// The workspace this operation was anchored from, unproven.
    ///
    /// Operational spelling and diagnostics only. Registered roots can have
    /// different spellings; compare them through [`Self::match_current_root`].
    /// Filesystem access goes through [`Self::ensure_current_workspace`].
    pub fn current_workspace_root(&self) -> &Path {
        &self.current_root
    }

    /// Re-prove the current workspace and hand back its root.
    ///
    /// Returns the path rather than `()` so a caller cannot prove one directory
    /// and then act on a differently-derived one.
    pub fn ensure_current_workspace(&self) -> Result<&Path> {
        match self
            .still_attached(&self.current_root, &self.current_identity)
            .map_err(IdentityRefusal::transparent)?
        {
            Attachment::Same => Ok(&self.current_root),
            Attachment::Replaced => Err(IdentityRefusal::message(format!(
                "the current workspace directory at {} was replaced since this operation was \
                 anchored",
                render_path(&self.current_root)
            ))
            .into()),
            Attachment::Issue(issue) => Err(IdentityRefusal::message(format!(
                "the current workspace at {} is no longer usable as a workspace of this \
                 repository: {issue}",
                render_path(&self.current_root)
            ))
            .into()),
        }
    }

    /// The anchored root as a [`RetainedDir`], for the deferred actions that take
    /// a directory rather than a repository.
    ///
    /// Infallible: it performs no I/O, because both halves were captured
    /// together in `anchor_with`. `RetainedDir::capture(root())` would re-read
    /// the pathname and could retain a replacement.
    pub fn retained_root(&self) -> RetainedDir {
        RetainedDir::from_parts(self.root.clone(), self.root_identity.clone())
    }

    /// A context over a path that need not exist, for in-crate tests that need
    /// only the shape, such as the TUI's rendering fixtures over a fake `/repo`.
    ///
    /// It touches no filesystem, so every guarded call on it fails closed and a
    /// rendering fixture cannot drift into exercising a mutation path. The
    /// current workspace is the same fake root, so
    /// [`Self::ensure_current_workspace`] fails closed for the same reason.
    #[cfg(test)]
    pub(crate) fn for_test(root: PathBuf) -> Self {
        let identity = DirIdentity {
            path: root.clone(),
            dev: 0,
            ino: 0,
        };
        Self {
            current_root: root.clone(),
            current_identity: identity.clone(),
            root,
            repo_dir: identity.clone(),
            root_identity: identity,
            env: jujutsu::JjEnv::Inherited,
            log_template: std::sync::Arc::default(),
            iwc_mutation_dispatched: std::sync::Arc::default(),
            #[cfg(test)]
            phase_hook: None,
            repo_wait: std::sync::Arc::default(),
        }
    }

    /// Build a `cd` destination for a workspace from the state observed now:
    /// attached and broken-but-present roots are destinations, pathless and
    /// missing ones are not.
    ///
    /// Unavailable and missing roots are decided before retaining a directory:
    /// neither supplies a usable path for [`RetainedDir::capture`].
    pub fn select_switch_target(
        &self,
        name: &str,
        root: WorkspaceRoot<'_>,
    ) -> Result<std::result::Result<SwitchTarget, String>> {
        let WorkspaceRoot::Resolved(ws_root) = root else {
            return Ok(Err(unavailable_destination(name, root, None)));
        };
        let issue = match self.assess(root)? {
            WorkspaceAssessment::Attached(_) => None,
            WorkspaceAssessment::Issue(issue) if issue.has_usable_root() => Some(issue),
            WorkspaceAssessment::Issue(issue) => {
                return Ok(Err(unavailable_destination(name, root, Some(&issue))));
            }
        };
        Ok(Ok(SwitchTarget {
            name: name.to_string(),
            dir: RetainedDir::capture(ws_root)?,
            issue,
        }))
    }

    /// [`Self::select_switch_target`] against a freshly read registry.
    ///
    /// The TUI's list cache follows the operation head, but that is not a root
    /// availability clock. A transient root-rendering failure can recover, or a
    /// recorded path become resolvable again, without moving the op head. A
    /// cached unavailable row must not make that workspace unswitchable until
    /// an unrelated operation happens. Read the registry again before choosing
    /// which path to assess; the name may also have been re-registered elsewhere.
    pub fn select_switch_target_by_name(
        &self,
        name: &str,
    ) -> Result<std::result::Result<SwitchTarget, String>> {
        let entries = jujutsu::list_workspace_entries(self)
            .context("re-reading the workspace list to resolve the switch destination")?;
        let Some(entry) = entries.into_iter().find(|e| e.name == name) else {
            return Ok(Err(format!(
                "workspace {} no longer exists",
                render_line(name)
            )));
        };
        self.select_switch_target(name, entry.root_state()?)
    }

    /// Revalidate a switch target immediately before the `cd` directive is
    /// written.
    ///
    /// Read the registry again: a local assessment cannot see that the name
    /// was forgotten and re-added elsewhere while its old directory stayed put.
    /// An unchanged op head cannot validate a cached root or issue either:
    /// rendering and filesystem availability can change without an operation.
    /// Re-read the root and reassess it before trusting the selected directory.
    ///
    /// Order matters: the pathless states are decided before any path-dependent
    /// check, or the algorithm is not callable for them.
    ///
    /// `Err` is reserved for indeterminate observations; a decided "no" is
    /// [`SwitchDisposition::Refuse`], so a caller cannot mistake one for the
    /// other.
    pub fn revalidate_switch_target(&self, target: &SwitchTarget) -> Result<SwitchDisposition> {
        // 1.
        self.ensure_current()?;
        // 2.
        let entries = jujutsu::list_workspace_entries(self)
            .context("re-reading the workspace list to revalidate the switch destination")?;
        // 3.
        let Some(entry) = entries.into_iter().find(|e| e.name == target.name) else {
            return Ok(SwitchDisposition::Refuse(format!(
                "workspace {} no longer exists",
                render_line(&target.name)
            )));
        };
        // 4. A pathless registration stops here, with no filesystem call.
        let root = entry.root_state()?;
        let WorkspaceRoot::Resolved(fresh_root) = root else {
            return Ok(SwitchDisposition::Refuse(unavailable_destination(
                &target.name,
                root,
                None,
            )));
        };
        // 5.
        let assessment = self.assess(root)?;
        if let WorkspaceAssessment::Issue(issue) = &assessment
            && !issue.has_usable_root()
        {
            return Ok(SwitchDisposition::Refuse(unavailable_destination(
                &target.name,
                root,
                Some(issue),
            )));
        }
        // 6. Both comparisons, because neither alone is enough: `recheck`
        // re-resolves the old operational path and so cannot see a
        // forget-and-re-add at a different one, while `same_object_at` alone
        // would miss a symlink inside the path we are about to hand the shell.
        // dev/ino rather than string equality also keeps an alternate firmlink
        // spelling from reading as a move.
        if target.dir.recheck()? != DirRecheck::Same {
            return Ok(SwitchDisposition::Refuse(format!(
                "the directory at {} is no longer the one that was selected",
                render_path(target.dir.operational_path())
            )));
        }
        if !target.dir.same_object_at(fresh_root)? {
            return Ok(SwitchDisposition::Refuse(format!(
                "workspace {} is now registered at {}, not at {}",
                render_line(&target.name),
                render_path(fresh_root),
                render_path(target.dir.operational_path())
            )));
        }
        // 7. Decide from the current issue: a target that was attached at
        // selection can have become `DifferentRepoDir` with its root inode
        // unchanged.
        Ok(match assessment {
            WorkspaceAssessment::Attached(_) => SwitchDisposition::Proceed,
            WorkspaceAssessment::Issue(issue) => SwitchDisposition::ProceedWithWarning(format!(
                "workspace {} is not usable as a workspace of this repository, because \
                     {issue}. Switching there anyway — nothing was run in it. {}",
                render_line(&target.name),
                repair_advice(&target.name, &issue)
            )),
        })
    }

    /// Open the retained repository directory, for the lock taken on it.
    pub fn open_repo_dir(&self) -> Result<std::os::fd::OwnedFd> {
        let path = self.repo_dir()?;
        open_retained(path, &self.repo_dir, "the repository directory")
    }

    /// Open the assessed root and verify the descriptor's identity before use.
    /// Relative reads remain bound to this directory even if its path is replaced.
    pub fn open_workspace_root(
        &self,
        workspace: &AssessedWorkspace,
    ) -> Result<std::os::fd::OwnedFd> {
        self.ensure_workspace(workspace)?;
        open_retained(
            &workspace.root,
            &workspace.identity,
            &format!(
                "the workspace {} that was assessed",
                render_line(&workspace.name)
            ),
        )
    }

    /// [`Self::open_workspace_root`] for the anchored root.
    pub fn open_root(&self) -> Result<std::os::fd::OwnedFd> {
        self.ensure_current()?;
        open_retained(&self.root, &self.root_identity, "the repository root")
    }

    /// [`Self::open_workspace_root`] for the workspace this operation was
    /// anchored from.
    pub fn open_current_workspace(&self) -> Result<std::os::fd::OwnedFd> {
        self.ensure_current_workspace()?;
        open_retained(
            &self.current_root,
            &self.current_identity,
            "the current workspace",
        )
    }

    /// Revalidate a retained workspace handle immediately before use.
    pub fn ensure_workspace(&self, workspace: &AssessedWorkspace) -> Result<()> {
        let attachment = self
            .still_attached(&workspace.root, &workspace.identity)
            // Indeterminate is a refusal too: an I/O error that leaves
            // attachment undetermined aborts. Transparent, as in
            // `ensure_current`, so the I/O cause renders as its own chain
            // element.
            .map_err(IdentityRefusal::transparent)?;
        match attachment {
            Attachment::Same => Ok(()),
            Attachment::Replaced => Err(IdentityRefusal::message(format!(
                "the directory at {} is no longer the workspace {} that was assessed; it was \
                 replaced",
                render_path(&workspace.root),
                render_line(&workspace.name)
            ))
            .into()),
            Attachment::Issue(issue) => Err(IdentityRefusal::message(format!(
                "workspace {} at {} is no longer usable as a workspace of this repository: {issue}",
                render_line(&workspace.name),
                render_path(&workspace.root)
            ))
            .into()),
        }
    }
}

/// Open `path` and verify that the descriptor is the directory `retained`
/// describes. The caller proves the pathname first; this catches a replacement
/// between that proof and the open. `what` names the directory in a refusal.
///
/// A path that leads nowhere, or to another directory, is an identity refusal.
/// Any other failure, such as a missing permission or too many open files, says
/// nothing about identity and stays an ordinary error.
fn open_retained(path: &Path, retained: &DirIdentity, what: &str) -> Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, fstat, open};
    use rustix::io::Errno;

    let failed = || format!("failed to open the directory at {}", render_path(path));
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| match error {
        Errno::NOENT | Errno::NOTDIR | Errno::LOOP => IdentityRefusal::message(format!(
            "refusing to open the directory at {} as {what}: {error}",
            render_path(path),
        ))
        .into(),
        error => anyhow::Error::new(error).context(failed()),
    })?;
    let stat = fstat(&fd).with_context(failed)?;
    let opened = DirIdentity {
        path: path.to_path_buf(),
        dev: stat.st_dev as u64,
        ino: stat.st_ino,
    };
    if !opened.same_object(retained) {
        return Err(IdentityRefusal::message(format!(
            "the opened directory at {} is no longer {what}; it was replaced",
            render_path(path),
        ))
        .into());
    }
    Ok(fd)
}

/// A failed identity proof, including I/O that leaves attachment indeterminate.
/// Finder capture and logging distinguish these refusals from ordinary failures
/// after a successful proof, which their best-effort policies can downgrade.
/// Classification uses the error's own type, never a repeated proof: a pointer
/// repaired between checks could make a later proof pass and downgrade an
/// involved workspace's real refusal to an ordinary failure.
///
/// The message form carries the proof's wording rather than adding `.context()`.
/// The transparent form replaces the top element of an existing chain rather
/// than adding one. Neither form changes the proof's rendered output.
#[derive(Debug)]
pub struct IdentityRefusal(RefusalDetail);

#[derive(Debug)]
enum RefusalDetail {
    Message(String),
    Transparent(anyhow::Error),
}

impl IdentityRefusal {
    fn message(message: String) -> Self {
        Self(RefusalDetail::Message(message))
    }

    fn transparent(error: anyhow::Error) -> Self {
        Self(RefusalDetail::Transparent(error))
    }
}

impl fmt::Display for IdentityRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            RefusalDetail::Message(message) => f.write_str(message),
            // Anyhow renders the causes itself; alternate formatting must not
            // include them in the top-level message a second time.
            RefusalDetail::Transparent(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for IdentityRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.0 {
            RefusalDetail::Message(_) => None,
            // The wrapper replaces the top element rather than adding one.
            RefusalDetail::Transparent(error) => error.source(),
        }
    }
}

/// What jj's forget would unlink at a recorded root.
#[derive(Debug, PartialEq, Eq)]
pub enum GitlinkOwnership {
    /// No regular `.git` file, so jj unlinks nothing.
    NothingToUnlink,
    /// The gitlink resolves to a direct entry in our common Git directory's worktrees.
    Ours,
    /// The ownership proof failed; carries the reason for refusing.
    NotOurs(String),
}

/// Read a bounded, single path line without trimming path whitespace.
fn git_path_file(path: &Path, prefix: &[u8]) -> Result<PathBuf> {
    anyhow::ensure!(
        fs::metadata(path)?.is_file(),
        "{} is not a regular file",
        render_path(path)
    );
    let file = fs::File::open(path).with_context(|| format!("reading {}", render_path(path)))?;
    let size = file.metadata()?.len();
    anyhow::ensure!(size <= 4096, "{} exceeds 4 KiB", render_path(path));
    let mut bytes = Vec::new();
    (&file).take(4096).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 == size && file.metadata()?.len() == size,
        "{} changed while being read",
        render_path(path)
    );
    let line = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let value = line
        .strip_prefix(prefix)
        .filter(|value| !value.is_empty() && !value.iter().any(|b| matches!(b, b'\n' | b'\r' | 0)));
    let value = value.with_context(|| format!("malformed Git path file {}", render_path(path)))?;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(value)))
}

/// Resolve Git's common directory, including a backend in a linked worktree.
pub fn common_git_dir(git_dir: &Path) -> Result<PathBuf> {
    let path = git_dir.join("commondir");
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(git_dir.to_path_buf()),
        Err(e) => return Err(e).context("reading Git commondir metadata"),
        Ok(_) => {}
    }
    let common = git_dir.join(git_path_file(&path, b"")?);
    Ok(DirIdentity::of(&common)?.path().to_path_buf())
}

/// jj opens Git through this entry, even if the entry is a file or symlink
/// and the actual Git directory is elsewhere. Resolve only its parent.
/// The stored path is raw bytes relative to the store, with no line ending
/// (jj 0.48.0, `git-backend/src/git_backend.rs:315-320,333-342`).
pub(crate) fn git_target_parent(repo: &Path) -> Result<DirIdentity> {
    let store = repo.join("store");
    let path = store.join("git_target");
    let bytes = fs::read(&path).with_context(|| format!("reading {}", render_path(&path)))?;
    anyhow::ensure!(
        !bytes.is_empty() && !bytes.contains(&0),
        "invalid Git target in {}",
        render_path(&path)
    );
    let target = store.join(std::ffi::OsStr::from_bytes(&bytes));
    DirIdentity::of(
        target
            .parent()
            .context("Git target has no parent directory")?,
    )
}

fn regular_gitlink(root: &Path) -> Result<bool> {
    match fs::metadata(root.join(".git")) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(e) if is_absence(&e) => Ok(false),
        Err(e) => Err(e).context("reading gitlink metadata"),
    }
}

fn gitlink_target(root: &Path) -> Result<DirIdentity> {
    DirIdentity::of(&root.join(git_path_file(&root.join(".git"), b"gitdir: ")?))
}

/// Match jj's canonicalization and symlink-following `.git` file check
/// (jj 0.48.0, `cli/src/commands/workspace/forget.rs:79-90`)
/// (jj 0.48.0, `lib/src/git.rs:2060-2080`).
/// Membership means identity equality with a direct `worktrees/<id>` entry,
/// never a textual prefix match.
pub fn gitlink_ownership(root: &Path, common_dir: &Path) -> Result<GitlinkOwnership> {
    let Ok(root) = fs::canonicalize(root) else {
        return Ok(GitlinkOwnership::NothingToUnlink);
    };
    if !regular_gitlink(&root)? {
        return Ok(GitlinkOwnership::NothingToUnlink);
    }
    let target = match gitlink_target(&root) {
        Ok(target) => target,
        Err(e) => return Ok(GitlinkOwnership::NotOurs(format!("{e:#}"))),
    };
    let entries = match fs::read_dir(common_dir.join("worktrees")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(GitlinkOwnership::NotOurs(
                "this repository has no Git worktrees directory".into(),
            ));
        }
        Err(e) => return Err(e).context("listing this repository's Git worktrees"),
    };
    for entry in entries {
        if let Some(identity) = DirIdentity::of_existing(&entry?.path())?
            && target.same_object(&identity)
        {
            return Ok(GitlinkOwnership::Ours);
        }
    }
    Ok(GitlinkOwnership::NotOurs(
        "the gitlink does not name a worktree of this repository".into(),
    ))
}

/// Wrap every incomplete ownership proof as a pre-dispatch identity refusal.
pub(crate) fn forget_refusal(name: &str, reason: impl fmt::Display) -> anyhow::Error {
    let action = match forget_command(name, false) {
        Some(command) => format!("run `{command}`"),
        None => "forget this workspace".to_string(),
    };
    IdentityRefusal::message(format!(
        "refused to forget {}: {reason}. If the directory is this repository's, {action} \
         yourself; if it is another repository's, move it away first",
        render_line(name)
    ))
    .into()
}

/// Prove the root jj will act on safe to forget, even when its jj attachment is broken.
pub fn ensure_forget_safe(ctx: &RepoContext, name: &str, root: ForgetRoot<'_>) -> Result<()> {
    // Forget unlinks a worktree's .git file. When it names the backend
    // itself, even a manual forget can make the whole repository unusable.
    let protected_root = || -> Result<Option<&'static str>> {
        let root = match root {
            ForgetRoot::Resolved(root) => root,
            ForgetRoot::NotRecorded => return Ok(None),
            // Rendering can fail for a stored path that forget still uses directly
            // (jj 0.48.0, `docs/templates.md:465-467`)
            // (jj 0.48.0, `cli/src/commands/workspace/forget.rs:79-90`).
            ForgetRoot::Unrenderable(diagnostic) => anyhow::bail!(
                "jj could not render the recorded root, so gitlink ownership cannot be proved: {}",
                render_line(diagnostic)
            ),
        };
        // jj omits every root it cannot canonicalize, including inaccessible ones.
        let Ok(root) = fs::canonicalize(root) else {
            return Ok(None);
        };
        let Some(identity) = DirIdentity::of_existing(&root)? else {
            return Ok(None);
        };
        if identity.same_object(&ctx.root_identity) {
            return Ok(Some("the recorded root is the anchored primary workspace"));
        }
        if !regular_gitlink(&root)? {
            return Ok(None);
        }
        let backend = jujutsu::git_dir(ctx)?;
        let common = common_git_dir(&backend)?;
        let ownership = gitlink_ownership(&root, &common)?;
        if matches!(ownership, GitlinkOwnership::NothingToUnlink) {
            return Ok(None);
        }
        // A .git file can name the backend directly, even outside worktrees/.
        if gitlink_target(&root)?.same_object(&DirIdentity::of(&backend)?) {
            return Ok(Some("the gitlink names the backend's own Git directory"));
        }
        if let GitlinkOwnership::NotOurs(reason) = ownership {
            anyhow::bail!("{reason}");
        }
        Ok(None)
    };
    if let Some(reason) = protected_root().map_err(|e| forget_refusal(name, format!("{e:#}")))? {
        return Err(IdentityRefusal::message(format!(
            "refused to forget {}: {reason}. \
             This repository is opened through this directory, so ji cannot close it",
            render_line(name)
        ))
        .into());
    }
    Ok(())
}

/// Keep the leaf ji created as the identity throughout creation.
pub(crate) fn ensure_creation_destination(destination: &RetainedDir) -> Result<()> {
    match destination.recheck() {
        Ok(DirRecheck::Same) => Ok(()),
        other => Err(IdentityRefusal::message(format!(
            "destination identity continuity failed at {}: {other:?}",
            render_path(destination.operational_path())
        ))
        .into()),
    }
}

/// A retry of workspace add must find the original empty directory. Also
/// require the original location: a symlink to a moved leaf would preserve
/// its identity but could put a nested workspace outside its parent.
pub(crate) fn creation_destination_still_empty(destination: &RetainedDir) -> bool {
    let path = destination.operational_path();
    let retained = &destination.identity;
    if !fs::canonicalize(path).is_ok_and(|current| current == retained.path()) {
        return false;
    }
    let Ok(fd) = open_retained(path, retained, "the workspace destination") else {
        return false;
    };
    rustix::fs::Dir::read_from(&fd).is_ok_and(|mut entries| {
        entries.all(|entry| {
            entry.is_ok_and(|item| matches!(item.file_name().to_bytes(), b"." | b".."))
        })
    })
}

/// Whether `err` was caused by an [`IdentityRefusal`] anywhere in its chain.
pub fn is_identity_refusal(err: &anyhow::Error) -> bool {
    err.chain()
        .any(<dyn std::error::Error>::is::<IdentityRefusal>)
}

/// Report several rendered identity refusals as one, joined with `; `, for a
/// caller that collected every refusal before aborting rather than stopping at
/// the first.
pub(crate) fn joined_identity_refusals(refusals: &[String]) -> anyhow::Error {
    IdentityRefusal::message(refusals.join("; ")).into()
}

/// The refusal for a destination there is no way to reach. One wording for both
/// unavailable states: no usable path is established. Missing roots prove
/// absence; unresolvable roots do not. The issue and repair explain the cause.
fn unavailable_destination(
    name: &str,
    root: WorkspaceRoot<'_>,
    issue: Option<&WorkspaceIssue>,
) -> String {
    let because = match (issue, root) {
        (Some(issue), _) => format!("{issue}"),
        (None, WorkspaceRoot::Unavailable(diagnostic)) => {
            format!("jj supplied no root for it: {}", render_line(diagnostic))
        }
        (None, WorkspaceRoot::Resolved(path)) => {
            format!("its root {} is unusable", render_path(path))
        }
    };
    let advice = match issue {
        Some(issue) => repair_advice(name, issue),
        None => repair_advice(
            name,
            &WorkspaceIssue::RootUnavailable {
                root: None,
                diagnostic: String::new(),
            },
        ),
    };
    format!(
        "destination unavailable: workspace {} cannot be switched to, because {because}. {advice}",
        render_line(name)
    )
}

/// Steps 1-5 of the resolver: everything up to, but not including, the
/// comparison against an expected repository directory.
enum RepoResolution {
    Resolved {
        repo_dir: DirIdentity,
        reference: RepoReference,
    },
    Issue(WorkspaceIssue),
}

/// Resolve which repository directory a workspace root refers to.
///
/// At the root itself, non-absence errors produce `RootUnavailable`. Inside
/// a resolvable root, every indeterminate error still aborts. In particular,
/// `ErrorKind::FilesystemLoop` is not named because that variant
/// is still unstable: ELOOP falls through to the catch-all. At step 1 this is
/// `RootUnavailable { root: Some(..) }`, allowing only an uninvolved root to be
/// skipped; inside `.jj` or `.jj/repo` it remains a fatal error.
///
/// A regular `.jj/repo` file is the normal linked-workspace representation,
/// containing a repository pointer, not evidence of a broken directory. The
/// repo-holding workspace uses a directory there instead; both forms must be
/// resolved before comparing repository identity.
fn resolve_repo_reference(ws_root: &Path) -> Result<RepoResolution> {
    // Step 1: the workspace root itself.
    match fs::metadata(ws_root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(missing_root(ws_root)),
        Err(err) if is_absence(&err) => return Ok(missing_root(ws_root)),
        Err(err) => {
            return Ok(RepoResolution::Issue(WorkspaceIssue::RootUnavailable {
                root: Some(ws_root.to_path_buf()),
                diagnostic: err.to_string(),
            }));
        }
    }

    // Step 2: `.jj`.
    let jj_dir = ws_root.join(".jj");
    match fs::metadata(&jj_dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(unlinked(LinkBreak::NoJjDir)),
        Err(err) if is_absence(&err) => return Ok(unlinked(LinkBreak::NoJjDir)),
        Err(err) => {
            return Err(
                anyhow::Error::new(err).context(format!("reading {}", render_path(&jj_dir)))
            );
        }
    }

    // Step 3: `.jj/repo`, which is a pointer file, a directory, or neither.
    let repo_entry = jj_dir.join("repo");
    let entry_metadata = match fs::metadata(&repo_entry) {
        Ok(metadata) => metadata,
        Err(err) if is_absence(&err) => {
            return Ok(unlinked(LinkBreak::MissingRepoEntry { path: repo_entry }));
        }
        Err(err) => {
            return Err(
                anyhow::Error::new(err).context(format!("reading {}", render_path(&repo_entry)))
            );
        }
    };

    let (resolved, reference) = if entry_metadata.is_file() {
        // Step 4: read the pointer. No trimming: jj does not trim either
        // (`file_util::path_from_bytes`), so trimming here would make ji and jj
        // disagree about a trailing newline.
        let stored = match fs::read(&repo_entry) {
            Ok(stored) => stored,
            // Raced away between step 3 and here.
            Err(err) if is_absence(&err) => {
                return Ok(unlinked(LinkBreak::MissingRepoEntry { path: repo_entry }));
            }
            Err(err) => {
                return Err(anyhow::Error::new(err).context(format!(
                    "reading the repository pointer {}",
                    render_path(&repo_entry)
                )));
            }
        };
        let target = jj_dir.join(Path::new(std::ffi::OsStr::from_bytes(&stored)));

        // Step 5.
        let resolved = match fs::canonicalize(&target) {
            Ok(resolved) => resolved,
            Err(err) if is_absence(&err) => {
                return Ok(unlinked(LinkBreak::DanglingPointer { stored }));
            }
            Err(err) => {
                return Err(anyhow::Error::new(err).context(format!(
                    "resolving the repository pointer {}",
                    render_path(&target)
                )));
            }
        };
        let reference = RepoReference::Pointer {
            stored,
            resolved: resolved.clone(),
        };
        (resolved, reference)
    } else if entry_metadata.is_dir() {
        // Step 5d: the repo-holding workspace.
        let resolved = match fs::canonicalize(&repo_entry) {
            Ok(resolved) => resolved,
            Err(err) if is_absence(&err) => {
                return Ok(unlinked(LinkBreak::MissingRepoEntry { path: repo_entry }));
            }
            Err(err) => {
                return Err(anyhow::Error::new(err)
                    .context(format!("resolving {}", render_path(&repo_entry))));
            }
        };
        let reference = RepoReference::Directory {
            resolved: resolved.clone(),
        };
        (resolved, reference)
    } else {
        return Ok(unlinked(LinkBreak::InvalidRepoEntry { path: repo_entry }));
    };

    // The resolved target's own metadata. Every error here aborts: the target
    // resolved a moment ago, so failing to read it now is an indeterminate
    // observation, not an answer. Absence in the directory branch gets the
    // named mid-read wording, because there it means `.jj/repo` changed type
    // under us rather than that something is wrong with the target.
    let metadata = match fs::metadata(&resolved) {
        Ok(metadata) => metadata,
        Err(err) if is_absence(&err) && matches!(reference, RepoReference::Directory { .. }) => {
            return Err(anyhow::Error::new(err).context(format!(
                "repository metadata at {} changed while it was being read; retry",
                render_path(&resolved)
            )));
        }
        Err(err) => {
            return Err(anyhow::Error::new(err).context(format!(
                "reading the repository directory {}",
                render_path(&resolved)
            )));
        }
    };
    if !metadata.is_dir() {
        return match reference {
            RepoReference::Pointer { .. } => Ok(unlinked(LinkBreak::NotARepoDir { reference })),
            // `.jj/repo` was a directory at step 3 and is not one now, so it
            // changed type mid-classification. A regular pointer file there
            // would be valid, which is why this is neither
            // `NotARepoDir` nor proof of anything.
            //
            // Untested: reaching it needs a mutation inside one classification
            // pass, which no dispatch-boundary seam can drive. It is one bail
            // on the fail-closed side of an already fail-closed function.
            RepoReference::Directory { .. } => Err(anyhow::anyhow!(
                "repository metadata at {} changed while it was being read; retry",
                render_path(&resolved)
            )),
        };
    }

    Ok(RepoResolution::Resolved {
        repo_dir: DirIdentity {
            path: resolved,
            dev: metadata.dev(),
            ino: metadata.ino(),
        },
        reference,
    })
}

/// The two error kinds that are answers rather than failures: the thing is
/// positively not there, or a path component positively is not a directory.
fn is_absence(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn missing_root(ws_root: &Path) -> RepoResolution {
    RepoResolution::Issue(WorkspaceIssue::MissingRoot {
        root: ws_root.to_path_buf(),
    })
}

fn unlinked(break_: LinkBreak) -> RepoResolution {
    RepoResolution::Issue(WorkspaceIssue::Unlinked(break_))
}

/// Filesystem-only repository fixtures, shared with other modules' in-crate
/// tests so they are not copied into each one.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum RefusalMode {
        Replacement,
        AttachmentIssue,
        Indeterminate,
    }

    impl RefusalMode {
        pub(crate) const ALL: [Self; 3] = [
            Self::Replacement,
            Self::AttachmentIssue,
            Self::Indeterminate,
        ];

        pub(crate) fn apply(self, root: &Path) {
            match self {
                Self::Replacement => {
                    let retained = root.with_extension("retained");
                    fs::rename(root, &retained).unwrap();
                    fs::create_dir(root).unwrap();
                    fs::rename(retained.join(".jj"), root.join(".jj")).unwrap();
                }
                Self::AttachmentIssue | Self::Indeterminate => {
                    fs::rename(root.join(".jj"), root.join(".jj-retained")).unwrap();
                    if matches!(self, Self::Indeterminate) {
                        std::os::unix::fs::symlink(".jj-loop", root.join(".jj")).unwrap();
                        std::os::unix::fs::symlink(".jj", root.join(".jj-loop")).unwrap();
                    }
                }
            }
        }
    }

    /// Build a repo-shaped tree: a repo-holding workspace with a real
    /// `.jj/repo` directory, and `count` linked workspaces pointing at it with
    /// the relative spelling jj itself writes.
    ///
    /// No jj binary is involved: the attachment classifier uses filesystem I/O
    /// alone, so the fixture does too.
    pub(crate) fn repo_tree(dir: &Path, count: usize) -> (PathBuf, Vec<PathBuf>) {
        let repo_root = dir.join("repo");
        fs::create_dir_all(repo_root.join(".jj").join("repo")).unwrap();
        let linked = (0..count)
            .map(|i| {
                let ws = dir.join(format!("ws{i}"));
                fs::create_dir_all(ws.join(".jj")).unwrap();
                fs::write(ws.join(".jj").join("repo"), b"../../repo/.jj/repo").unwrap();
                ws
            })
            .collect();
        (repo_root, linked)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::RefusalMode;

    #[derive(Clone, Copy)]
    enum ProofSite {
        Anchor,
        CurrentWorkspace,
        Workspace,
        JiRepo,
        JiCurrentWorkspace,
    }

    fn proof_refusals(
        site: ProofSite,
        mut check: impl FnMut(RefusalMode, anyhow::Error, Vec<String>),
    ) {
        use crate::jj_utils::{JiDir, ensure_ji_dir};

        for mode in RefusalMode::ALL {
            let tmp = TempDir::new().unwrap();
            let (repo, linked) = repo_tree(tmp.path(), 1);
            let mut ctx = RepoContext::anchor_between(&linked[0], &repo).unwrap();
            let workspace = ctx
                .assess_workspace("ws0", WorkspaceRoot::Resolved(&linked[0]))
                .unwrap()
                .unwrap();
            let root = match site {
                ProofSite::Anchor | ProofSite::JiRepo => &repo,
                _ => &linked[0],
            };
            let expected = proof_refusal_chain(site, mode, root);
            let refused = root.clone();
            ctx.set_phase_hook(move |n| {
                assert_eq!(n, 0, "the first proof must refuse");
                mode.apply(&refused);
            });
            let error = match site {
                ProofSite::Anchor => ctx.ensure_current().unwrap_err(),
                ProofSite::CurrentWorkspace => ctx.ensure_current_workspace().unwrap_err(),
                ProofSite::Workspace => ctx.ensure_workspace(&workspace).unwrap_err(),
                ProofSite::JiRepo => ensure_ji_dir(JiDir::Repo(&ctx)).unwrap_err(),
                ProofSite::JiCurrentWorkspace => {
                    ensure_ji_dir(JiDir::CurrentWorkspace(&ctx)).unwrap_err()
                }
            };
            assert_eq!(ctx.proofs_taken(), 1, "{mode:?}: {error:#}");
            assert!(!root.join(".ji").exists());
            check(mode, error, expected);
        }
    }

    fn proof_refusal_chain(site: ProofSite, mode: RefusalMode, root: &Path) -> Vec<String> {
        let mut chain = match mode {
            RefusalMode::Replacement => vec![match site {
                ProofSite::Anchor | ProofSite::JiRepo => format!(
                    "the repository root directory at {} was replaced since this operation was anchored",
                    render_path(root)
                ),
                ProofSite::CurrentWorkspace | ProofSite::JiCurrentWorkspace => format!(
                    "the current workspace directory at {} was replaced since this operation was anchored",
                    render_path(root)
                ),
                ProofSite::Workspace => format!(
                    "the directory at {} is no longer the workspace {} that was assessed; it was replaced",
                    render_path(root),
                    render_line("ws0")
                ),
            }],
            RefusalMode::AttachmentIssue => vec![match site {
                ProofSite::Anchor | ProofSite::JiRepo => {
                    "repository identity changed: it has no .jj directory".into()
                }
                ProofSite::CurrentWorkspace | ProofSite::JiCurrentWorkspace => format!(
                    "the current workspace at {} is no longer usable as a workspace of this repository: it has no .jj directory",
                    render_path(root)
                ),
                ProofSite::Workspace => format!(
                    "workspace {} at {} is no longer usable as a workspace of this repository: it has no .jj directory",
                    render_line("ws0"),
                    render_path(root)
                ),
            }],
            RefusalMode::Indeterminate => {
                let reading = format!("reading {}", render_path(&root.join(".jj")));
                let cause = "Too many levels of symbolic links (os error 62)";
                vec![reading, cause.into()]
            }
        };
        if matches!(site, ProofSite::JiRepo | ProofSite::JiCurrentWorkspace) {
            chain.insert(0, "the directory is no longer this repository's".into());
        }
        chain
    }

    fn assert_proof_rendering(site: ProofSite) {
        proof_refusals(site, |mode, error, expected| {
            assert_eq!(format!("{error}"), expected[0], "{mode:?}");
            assert_eq!(format!("{error:#}"), expected.join(": "), "{mode:?}");
            assert_eq!(
                error.chain().map(ToString::to_string).collect::<Vec<_>>(),
                expected,
                "{mode:?}"
            );
        });
    }

    #[test]
    fn identity_rendering_ensure_current() {
        assert_proof_rendering(ProofSite::Anchor);
    }

    #[test]
    fn identity_rendering_ensure_current_workspace() {
        assert_proof_rendering(ProofSite::CurrentWorkspace);
    }

    #[test]
    fn identity_rendering_ensure_workspace() {
        assert_proof_rendering(ProofSite::Workspace);
    }

    #[test]
    fn identity_rendering_ensure_ji_dir_repo() {
        assert_proof_rendering(ProofSite::JiRepo);
    }

    #[test]
    fn identity_rendering_ensure_ji_dir_current_workspace() {
        assert_proof_rendering(ProofSite::JiCurrentWorkspace);
    }

    fn assert_proof_classification(site: ProofSite) {
        let mut classified = Vec::new();
        proof_refusals(site, |mode, error, _| {
            classified.push((format!("{mode:?}"), is_identity_refusal(&error)));
        });
        assert!(classified.iter().all(|(_, typed)| *typed), "{classified:?}");
    }

    #[test]
    fn identity_classification_ensure_current() {
        assert_proof_classification(ProofSite::Anchor);
    }

    #[test]
    fn identity_classification_ensure_current_workspace() {
        assert_proof_classification(ProofSite::CurrentWorkspace);
    }

    #[test]
    fn identity_classification_ensure_workspace() {
        assert_proof_classification(ProofSite::Workspace);
    }

    #[test]
    fn identity_classification_ensure_ji_dir_repo() {
        assert_proof_classification(ProofSite::JiRepo);
    }

    #[test]
    fn identity_classification_ensure_ji_dir_current_workspace() {
        assert_proof_classification(ProofSite::JiCurrentWorkspace);
    }

    #[test]
    fn identity_refusal_transparently_preserves_a_nested_error_chain() {
        let refusal =
            IdentityRefusal::transparent(anyhow::anyhow!("cause").context("middle").context("top"));
        assert_eq!(format!("{refusal}"), "top");
        assert_eq!(format!("{refusal:#}"), "top");
        let error = anyhow::Error::new(refusal);
        assert!(is_identity_refusal(&error));
        assert_eq!(format!("{error}"), "top");
        assert_eq!(format!("{error:#}"), "top: middle: cause");
        assert_eq!(
            error.chain().map(ToString::to_string).collect::<Vec<_>>(),
            ["top", "middle", "cause"]
        );
        let debug = format!("{error:?}");
        let diagnostic = debug
            .split_once("\n\nStack backtrace:")
            .map_or(debug.as_str(), |(diagnostic, _)| diagnostic);
        assert_eq!(diagnostic, "top\n\nCaused by:\n    0: middle\n    1: cause");
    }

    #[test]
    fn gitlink_ownership_checks_bounded_paths_and_directory_identity() {
        use super::{GitlinkOwnership as G, gitlink_ownership};
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("child");
        let common = env.path().join("common");
        let ours = common.join("worktrees/child");
        let foreign = env.path().join("foreign/worktrees/child");
        for path in [&root, &ours, &foreign] {
            std::fs::create_dir_all(path).unwrap();
        }
        let link = root.join(".git");
        assert_eq!(
            gitlink_ownership(&root, &common).unwrap(),
            G::NothingToUnlink
        );
        std::fs::create_dir(&link).unwrap();
        assert_eq!(
            gitlink_ownership(&root, &common).unwrap(),
            G::NothingToUnlink
        );
        std::fs::remove_dir(&link).unwrap();
        for value in [
            format!("gitdir: {}\n", ours.display()),
            "gitdir: ../common/worktrees/child".into(),
        ] {
            std::fs::write(&link, value).unwrap();
            assert_eq!(gitlink_ownership(&root, &common).unwrap(), G::Ours);
        }
        for value in [
            format!("gitdir: {}\n", foreign.display()),
            "malformed".into(),
            "gitdir: \n".into(),
            "gitdir: ../missing".into(),
            "x".repeat(4097),
            "gitdir: ../common/worktrees/child\n\n".into(),
            "gitdir: ../common/worktrees/child\r\n".into(),
        ] {
            std::fs::write(&link, value).unwrap();
            assert!(matches!(
                gitlink_ownership(&root, &common).unwrap(),
                G::NotOurs(_)
            ));
        }
        // Only direct entries qualify, not arbitrary descendants by string prefix.
        let nested = ours.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(&link, format!("gitdir: {}", nested.display())).unwrap();
        assert!(matches!(
            gitlink_ownership(&root, &common).unwrap(),
            G::NotOurs(_)
        ));
        let alias = env.path().join("alias");
        std::os::unix::fs::symlink(&ours, &alias).unwrap();
        std::fs::write(&link, format!("gitdir: {}", alias.display())).unwrap();
        assert_eq!(gitlink_ownership(&root, &common).unwrap(), G::Ours);
        let saved = root.join("saved-link");
        std::fs::rename(&link, &saved).unwrap();
        std::os::unix::fs::symlink(&saved, &link).unwrap();
        assert_eq!(gitlink_ownership(&root, &common).unwrap(), G::Ours);
    }

    #[test]
    fn common_git_dir_resolves_only_a_valid_bounded_path_line() {
        let env = ji_test_support::TestEnv::new();
        let common = env.path().join("common");
        let backend = common.join("worktrees/primary");
        std::fs::create_dir_all(&backend).unwrap();
        assert_eq!(super::common_git_dir(&backend).unwrap(), backend);
        let pointer = backend.join("commondir");
        for value in ["../..\n".to_string(), common.to_str().unwrap().to_string()] {
            std::fs::write(&pointer, value).unwrap();
            assert_eq!(
                super::common_git_dir(&backend).unwrap(),
                common.canonicalize().unwrap()
            );
        }
        for value in [
            String::new(),
            "../..\n\n".into(),
            "../..\r\n".into(),
            "x".repeat(4097),
            "missing".into(),
        ] {
            std::fs::write(&pointer, value).unwrap();
            assert!(super::common_git_dir(&backend).is_err());
        }
    }
    use super::test_support::repo_tree;
    use super::*;
    use ji_test_support::TestEnv;
    use tempfile::TempDir;

    fn matching_fixture() -> (TestEnv, RepoContext) {
        let env = TestEnv::new();
        let root = env.path().join("repo");
        fs::create_dir_all(root.join(".jj/repo")).unwrap();
        let ctx = RepoContext::anchor_between(&root, &root).unwrap();
        (env, ctx)
    }

    fn two_link_loop(root: &Path) {
        let partner = root.with_extension("partner");
        std::os::unix::fs::symlink(&partner, root).unwrap();
        std::os::unix::fs::symlink(root, &partner).unwrap();
    }

    #[test]
    fn match_current_root_no_matches_without_unresolvable_roots() {
        let (env, ctx) = matching_fixture();
        let other = env.path().join("other");
        fs::create_dir(&other).unwrap();
        let file = env.path().join("file");
        fs::write(&file, "not a directory").unwrap();
        let absent = env.path().join("absent");
        assert!(
            matches!(ctx.match_current_root([other.as_path(), &file, &absent, Path::new("")]), CurrentMatch::NoMatch { unresolvable } if unresolvable.is_empty())
        );
    }

    #[test]
    fn match_current_root_no_matches_with_unresolvable_roots() {
        let (env, ctx) = matching_fixture();
        let root = env.path().join("loop");
        two_link_loop(&root);
        let CurrentMatch::NoMatch { unresolvable } = ctx.match_current_root([root.as_path()])
        else {
            panic!("an unreadable root cannot match")
        };
        assert_eq!(unresolvable.len(), 1);
        assert_eq!(unresolvable[0].index, 0);
        assert_eq!(unresolvable[0].root, root);
        assert!(
            unresolvable[0]
                .error
                .contains("Too many levels of symbolic links")
        );
    }

    #[test]
    fn match_current_root_two_matches_are_ambiguous() {
        let (env, ctx) = matching_fixture();
        let alias = env.path().join("alias");
        std::os::unix::fs::symlink(ctx.root(), &alias).unwrap();
        assert!(
            matches!(ctx.match_current_root([ctx.root(), &alias]), CurrentMatch::Ambiguous(indices) if indices == [0, 1])
        );
    }

    #[test]
    fn match_current_root_an_unreadable_candidate_never_matches() {
        let (env, ctx) = matching_fixture();
        let root = env.path().join("loop");
        two_link_loop(&root);
        assert!(matches!(
            ctx.match_current_root([root.as_path(), ctx.root()]),
            CurrentMatch::One(1)
        ));
        fs::rename(ctx.root(), env.path().join("retained")).unwrap();
        two_link_loop(ctx.root());
        assert!(
            matches!(ctx.match_current_root([ctx.root()]), CurrentMatch::NoMatch { unresolvable } if unresolvable.len() == 1)
        );
    }

    #[test]
    fn unresolvable_anchors_and_retained_anchors_are_fatal() {
        for which in ["default", "current"] {
            let env = TestEnv::new();
            let shared = env.path().join("shared");
            fs::create_dir(&shared).unwrap();
            let default = env.path().join("default");
            let current = env.path().join("current");
            for root in [&default, &current] {
                fs::create_dir_all(root.join(".jj")).unwrap();
                std::os::unix::fs::symlink(&shared, root.join(".jj/repo")).unwrap();
            }
            let ctx = RepoContext::anchor_between(&current, &default).unwrap();
            let root = if which == "current" {
                &current
            } else {
                &default
            };
            fs::rename(root, env.path().join("retained")).unwrap();
            two_link_loop(root);
            let err = if which == "current" {
                ctx.ensure_current_workspace().unwrap_err()
            } else {
                ctx.ensure_current().unwrap_err()
            };
            let text = format!("{err:#}");
            assert!(text.contains("Too many levels of symbolic links"), "{text}");
            assert!(text.contains(&render_path(root)), "{text}");
            let err = RepoContext::anchor_between(&current, &default).unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains(&format!("the {which} workspace")), "{text}");
            assert!(text.contains("Too many levels of symbolic links"), "{text}");
        }
    }

    #[test]
    fn same_object_compares_the_object_not_the_spelling() {
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        let other = tmp.path().join("other");
        fs::create_dir(&real).unwrap();
        fs::create_dir(&other).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let by_path = DirIdentity::of(&real).unwrap();
        let by_symlink = DirIdentity::of(&link).unwrap();
        assert!(
            by_path.same_object(&by_symlink),
            "one directory reached two ways is one object"
        );
        assert!(!by_path.same_object(&DirIdentity::of(&other).unwrap()));

        // The property the symlink case cannot pin: `same_object` must ignore
        // `path` entirely. Both spellings above canonicalize to the same string,
        // so adding `&& self.path == other.path` would still pass them, and
        // would break the real case this exists for, an APFS firmlink where one
        // object has two canonical spellings (`/Users/x` and
        // `/System/Volumes/Data/Users/x`). Constructed directly, since no
        // portable fixture produces that pair.
        let one_spelling = DirIdentity {
            path: PathBuf::from("/Users/x"),
            dev: 17,
            ino: 42,
        };
        let other_spelling = DirIdentity {
            path: PathBuf::from("/System/Volumes/Data/Users/x"),
            dev: 17,
            ino: 42,
        };
        assert!(
            one_spelling.same_object(&other_spelling),
            "identity is dev/ino; the path must not participate"
        );

        // Same pathname, different object: this is the case a path comparison
        // cannot see, and the reason identity is dev/ino.
        fs::remove_dir(&real).unwrap();
        fs::create_dir(&real).unwrap();
        assert!(
            !by_path.same_object(&DirIdentity::of(&real).unwrap()),
            "a directory recreated at the same path is a different object"
        );

        // A non-directory is never an identity.
        let file = tmp.path().join("file");
        fs::write(&file, b"x").unwrap();
        assert!(DirIdentity::of(&file).is_err());
        assert!(DirIdentity::of(&tmp.path().join("absent")).is_err());
    }

    #[test]
    fn recheck_distinguishes_gone_from_replaced() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("target");
        fs::create_dir(&target).unwrap();
        let retained = RetainedDir::capture(&target).unwrap();
        assert_eq!(retained.operational_path(), target);
        assert_eq!(retained.recheck().unwrap(), DirRecheck::Same);

        // Gone.
        fs::remove_dir(&target).unwrap();
        assert_eq!(retained.recheck().unwrap(), DirRecheck::Missing);

        // Replaced by a different directory at the same pathname. Collapsing
        // this and "gone" into one `false` would make a rescue
        // indistinguishable from a swap.
        fs::create_dir(&target).unwrap();
        assert_eq!(retained.recheck().unwrap(), DirRecheck::Replaced);

        // Replaced by a file.
        fs::remove_dir(&target).unwrap();
        fs::write(&target, b"not a directory").unwrap();
        assert_eq!(retained.recheck().unwrap(), DirRecheck::Replaced);
    }

    #[test]
    fn recheck_reads_an_ancestor_turned_into_a_file_as_replacement() {
        // The other route to `Replaced`: resolution itself fails with
        // `NotADirectory` because a component of the path is no longer a
        // directory. Distinct from the arms above, which resolve successfully
        // and then find the target is not a directory.
        let tmp = TempDir::new().unwrap();
        let parent = tmp.path().join("parent");
        let target = parent.join("child");
        fs::create_dir_all(&target).unwrap();
        let retained = RetainedDir::capture(&target).unwrap();
        assert_eq!(retained.recheck().unwrap(), DirRecheck::Same);

        fs::remove_dir_all(&parent).unwrap();
        fs::write(&parent, b"not a directory").unwrap();
        assert_eq!(retained.recheck().unwrap(), DirRecheck::Replaced);
    }

    #[test]
    fn recheck_follows_the_operational_spelling_not_the_canonical_target() {
        // A symlink inside the operational path being retargeted would send a
        // deferred `remove_dir_all` at a different tree, and re-checking the
        // canonical target alone would never see it.
        let tmp = TempDir::new().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        fs::create_dir_all(first.join("inner")).unwrap();
        fs::create_dir_all(second.join("inner")).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&first, &link).unwrap();

        let retained = RetainedDir::capture(&link.join("inner")).unwrap();
        assert_eq!(retained.recheck().unwrap(), DirRecheck::Same);

        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();
        assert_eq!(
            retained.recheck().unwrap(),
            DirRecheck::Replaced,
            "retargeting a symlink in the operational path is a replacement"
        );
    }

    #[test]
    fn a_guarded_removal_rechecks_between_the_decision_and_the_delete() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("target");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("ours"), b"x").unwrap();
        let retained = RetainedDir::capture(&dir).unwrap();

        // Replaced in the interval the decision cannot cover: same pathname,
        // different object, so the delete is refused.
        fs::remove_dir_all(&dir).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("theirs"), b"x").unwrap();
        assert!(matches!(
            remove_retained_dir(&retained),
            GuardedRemoval::Refused(_)
        ));
        assert!(
            dir.join("theirs").exists(),
            "the replacement must survive untouched"
        );

        // Gone in the interval reports exactly that, rather than a failure:
        // there is nothing to delete, which is not the same as finding a
        // stranger's directory.
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            remove_retained_dir(&retained),
            GuardedRemoval::NothingToRemove
        );

        // And the ordinary case still deletes, recursively.
        let kept = tmp.path().join("kept");
        fs::create_dir_all(kept.join("nested")).unwrap();
        fs::write(kept.join("nested").join("f"), b"x").unwrap();
        let retained = RetainedDir::capture(&kept).unwrap();
        assert_eq!(remove_retained_dir(&retained), GuardedRemoval::Removed);
        assert!(!kept.exists());
    }

    #[test]
    fn same_object_at_proves_a_freshly_discovered_path() {
        // `recheck` re-resolves the path already held, so it cannot see a
        // workspace re-registered somewhere else; this is the predicate for that.
        let tmp = TempDir::new().unwrap();
        let held = tmp.path().join("held");
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&held).unwrap();
        fs::create_dir(&elsewhere).unwrap();
        let retained = RetainedDir::capture(&held).unwrap();

        assert!(retained.same_object_at(&held).unwrap());
        assert!(!retained.same_object_at(&elsewhere).unwrap());
        // Indeterminate is an error, never `false`.
        assert!(retained.same_object_at(&tmp.path().join("absent")).is_err());
    }

    #[test]
    fn anchoring_requires_both_roots_to_reach_one_repository() {
        let tmp = TempDir::new().unwrap();
        let (repo_root, linked) = repo_tree(tmp.path(), 1);

        // Anchoring from a linked workspace: the default root is the
        // repo-holding one, and both must resolve to the same repo directory.
        let ctx = RepoContext::anchor_between(&linked[0], &repo_root).unwrap();
        assert_eq!(ctx.root(), repo_root);
        assert_eq!(
            ctx.repo_dir().unwrap(),
            repo_root.join(".jj").join("repo").canonicalize().unwrap()
        );
        ctx.ensure_current().unwrap();

        // A default root belonging to a different repository is refused
        // outright: anchoring on it would authenticate the wrong repo and every
        // guarded call afterwards would be consistently wrong.
        let other = TempDir::new().unwrap();
        let (other_repo, _) = repo_tree(other.path(), 0);
        let err = RepoContext::anchor_between(&linked[0], &other_repo).unwrap_err();
        assert!(
            format!("{err:#}").contains("different repository"),
            "unexpected error: {err:#}"
        );

        // A broken root on either side is fatal at anchoring time.
        fs::remove_dir_all(linked[0].join(".jj")).unwrap();
        assert!(RepoContext::anchor_between(&linked[0], &repo_root).is_err());
    }

    #[test]
    fn ensure_current_sees_a_retarget_that_leaves_the_old_repo_untouched() {
        let tmp = TempDir::new().unwrap();
        let (repo_root, linked) = repo_tree(tmp.path(), 1);
        let ctx = RepoContext::anchor_between(&linked[0], &linked[0]).unwrap();
        ctx.ensure_current().unwrap();

        // Retarget the anchor's own pointer at a second repository. The
        // originally-resolved directory is untouched, so re-stat'ing it would
        // still match, yet the next repo-root jj call would load the other
        // repo. This is why `ensure_current` re-runs the resolver.
        let other = TempDir::new().unwrap();
        let (other_repo, _) = repo_tree(other.path(), 0);
        fs::write(
            linked[0].join(".jj").join("repo"),
            other_repo.join(".jj").join("repo").as_os_str().as_bytes(),
        )
        .unwrap();
        let err = ctx.ensure_current().unwrap_err();
        assert!(
            format!("{err:#}").contains("repository identity changed"),
            "unexpected error: {err:#}"
        );
        // A guarded accessor refuses for the same reason.
        assert!(ctx.repo_dir().is_err());
        assert!(repo_root.join(".jj").join("repo").is_dir());
    }

    #[test]
    fn ensure_current_sees_the_root_directory_replaced_at_the_same_path() {
        let tmp = TempDir::new().unwrap();
        let (_repo_root, linked) = repo_tree(tmp.path(), 1);
        let ctx = RepoContext::anchor_between(&linked[0], &linked[0]).unwrap();

        // Rebuild an identical, correctly-pointed workspace at the same path.
        // It is `Attached`, but it is not the directory that was anchored.
        fs::remove_dir_all(&linked[0]).unwrap();
        fs::create_dir_all(linked[0].join(".jj")).unwrap();
        fs::write(linked[0].join(".jj").join("repo"), b"../../repo/.jj/repo").unwrap();
        let err = ctx.ensure_current().unwrap_err();
        assert!(
            format!("{err:#}").contains("was replaced"),
            "unexpected error: {err:#}"
        );

        // Gone entirely is also refusal, by the other arm.
        fs::remove_dir_all(&linked[0]).unwrap();
        assert!(ctx.ensure_current().is_err());
    }

    #[test]
    fn the_context_retains_the_current_workspace_it_was_anchored_from() {
        let tmp = TempDir::new().unwrap();
        let (repo_root, linked) = repo_tree(tmp.path(), 1);
        // Anchored from the linked workspace onto the repo-holding one: the two
        // roots differ, which makes the retention observable.
        let ctx = RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        assert_eq!(ctx.root(), repo_root, "root() stays the default workspace");
        assert_eq!(
            ctx.current_workspace_root(),
            linked[0],
            "the current workspace is retained separately from the default one"
        );
        assert_eq!(
            ctx.ensure_current_workspace().unwrap(),
            linked[0],
            "the guard hands back the path it just proved"
        );

        // The retained root is the anchored object, reconstructed without I/O
        // rather than re-captured from the pathname.
        assert_eq!(ctx.retained_root().operational_path(), repo_root);
        assert_eq!(ctx.retained_root().recheck().unwrap(), DirRecheck::Same);
    }

    #[test]
    fn a_current_workspace_unlinked_after_anchoring_is_refused() {
        let tmp = TempDir::new().unwrap();
        let (repo_root, linked) = repo_tree(tmp.path(), 1);
        let ctx = RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        // Dangle the back-pointer after anchoring. The repo->workspace
        // direction still resolves, so `jj workspace list` would still report
        // this workspace healthy.
        fs::write(linked[0].join(".jj").join("repo"), b"/nonexistent/repo").unwrap();

        let err = ctx.ensure_current_workspace().unwrap_err();
        assert!(
            format!("{err:#}").contains("no longer usable as a workspace of this repository"),
            "unexpected error: {err:#}"
        );
        // The default root is untouched, so the repo-root guard still passes.
        // The two guards are independent, not one wrapping the other.
        ctx.ensure_current().unwrap();
    }

    #[test]
    fn a_current_workspace_replaced_by_another_workspace_of_this_repo_is_refused() {
        let tmp = TempDir::new().unwrap();
        let (repo_root, linked) = repo_tree(tmp.path(), 2);
        let ctx = RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        // Swap a genuinely attached sibling in at the same pathname. Both sit
        // at the same depth, so the relative pointer still resolves and
        // attachment alone classifies the result `Attached`. Only the retained
        // DirIdentity can tell it is a different directory.
        fs::remove_dir_all(&linked[0]).unwrap();
        fs::rename(&linked[1], &linked[0]).unwrap();

        let err = ctx.ensure_current_workspace().unwrap_err();
        assert!(
            format!("{err:#}").contains("was replaced"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn assess_workspace_promotes_only_an_attached_root() {
        let tmp = TempDir::new().unwrap();
        let (repo_root, linked) = repo_tree(tmp.path(), 2);
        let ctx = RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        let assessed = ctx
            .assess_workspace("ws1", WorkspaceRoot::Resolved(&linked[1]))
            .unwrap()
            .expect("an attached workspace promotes to a handle");
        assert_eq!(assessed.name(), "ws1");
        assert_eq!(assessed.root(), linked[1]);
        ctx.ensure_workspace(&assessed).unwrap();

        // An unresolvable root is an issue, not a handle, and it takes no
        // filesystem call to say so.
        let issue = ctx
            .assess_workspace("gone", WorkspaceRoot::Unavailable("no such file"))
            .unwrap()
            .expect_err("an unavailable root cannot be promoted");
        assert_eq!(
            issue,
            WorkspaceIssue::RootUnavailable {
                root: None,
                diagnostic: "no such file".to_string()
            }
        );

        // A retained handle is revalidated against the identity, so the same
        // pathname rebuilt as an equally-attached workspace is still refused.
        fs::remove_dir_all(&linked[1]).unwrap();
        fs::create_dir_all(linked[1].join(".jj")).unwrap();
        fs::write(linked[1].join(".jj").join("repo"), b"../../repo/.jj/repo").unwrap();
        assert!(ctx.ensure_workspace(&assessed).is_err());
    }

    /// A real jj repository with one linked workspace `obs`.
    ///
    /// The filesystem-only fixture above cannot serve the switch tests:
    /// `revalidate_switch_target` re-reads the registry, because a purely local
    /// check cannot see a forget-and-re-add at a different path, nor discover a
    /// registration with no recorded root.
    ///
    /// Owns its [`TestEnv`], and callers keep the whole struct alive: the
    /// environment has to outlive the workload, not just construction. A
    /// fixture that returned bare paths would drop its isolation (and fire its
    /// allocation sentinel) before the test had run a single command.
    struct JjRepo {
        env: TestEnv,
        root: PathBuf,
        obs: PathBuf,
    }

    impl JjRepo {
        fn new() -> Self {
            let env = TestEnv::new();
            let root = env.path().join("repo").join("main");
            fs::create_dir_all(&root).unwrap();
            // Identity via JJ_USER/JJ_EMAIL in the recipe, not `config set
            // --repo`: the env form binds when this commit is created, and
            // allocates nothing outside the repository.
            env.jj(&root, &["git", "init", "--no-colocate"]);
            env.jj(&root, &["describe", "--message", "base"]);
            let obs = env.path().join("obs");
            env.jj(
                &root,
                &[
                    "workspace",
                    "add",
                    "--revision",
                    "@-",
                    &obs.to_string_lossy(),
                    "--name",
                    "obs",
                    "--message",
                    "start",
                ],
            );
            // Canonical, because that is the spelling the registry reports back.
            Self {
                root: fs::canonicalize(&root).unwrap(),
                obs: fs::canonicalize(&obs).unwrap(),
                env,
            }
        }

        fn ctx(&self) -> RepoContext {
            RepoContext::anchor_between_with_env(
                &self.root,
                &self.root,
                jujutsu::JjEnv::exact(self.env.env_map().clone(), self.env.tmp_dir().to_path_buf()),
            )
            .unwrap()
        }

        fn jj(&self, args: &[&str]) -> String {
            self.env.jj(&self.root, args)
        }
    }

    #[test]
    fn a_healthy_workspace_root_opens_as_a_checked_descriptor() {
        let repo = JjRepo::new();
        let ctx = repo.ctx();
        let ws = ctx
            .assess_workspace("obs", WorkspaceRoot::Resolved(&repo.obs))
            .unwrap()
            .unwrap();
        let fd = ctx.open_workspace_root(&ws).unwrap();
        let stat = rustix::fs::fstat(fd).unwrap();
        assert_eq!(stat.st_dev as u64, ws.identity.dev);
        assert_eq!(stat.st_ino, ws.identity.ino);
    }

    /// Only a failure that says the path no longer names that directory is about
    /// identity. A process out of descriptors has learned nothing about it.
    #[test]
    fn only_a_changed_path_makes_a_failed_root_open_an_identity_refusal() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("dir");
        let other = tmp.path().join("other");
        let file = tmp.path().join("file");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(&file, "").unwrap();
        let retained = DirIdentity::of(&dir).unwrap();
        open_retained(&dir, &retained, "the root").unwrap();

        for changed in [&other, &file, &tmp.path().join("absent")] {
            let error = open_retained(changed, &retained, "the root").unwrap_err();
            assert!(is_identity_refusal(&error), "{error:#}");
        }

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o311)).unwrap();
        let unreadable = open_retained(&dir, &retained, "the root");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let error = unreadable.unwrap_err();
        assert!(!is_identity_refusal(&error), "{error:#}");
        assert!(
            format!("{error:#}").contains(dir.to_str().unwrap()),
            "{error:#}"
        );
    }

    #[test]
    fn a_workspace_root_replaced_after_assessment_is_refused() {
        let repo = JjRepo::new();
        let ctx = repo.ctx();
        let ws = ctx
            .assess_workspace("obs", WorkspaceRoot::Resolved(&repo.obs))
            .unwrap()
            .unwrap();
        let old = repo.env.path().join("old-obs");
        fs::rename(&repo.obs, &old).unwrap();
        fs::create_dir(&repo.obs).unwrap();
        fs::rename(old.join(".jj"), repo.obs.join(".jj")).unwrap();
        let error = ctx.open_workspace_root(&ws).unwrap_err();
        assert!(is_identity_refusal(&error), "{error:#}");
        assert!(error.to_string().contains("replaced"), "{error:#}");
    }

    #[test]
    fn a_workspace_root_moved_away_is_refused() {
        let repo = JjRepo::new();
        let ctx = repo.ctx();
        let ws = ctx
            .assess_workspace("obs", WorkspaceRoot::Resolved(&repo.obs))
            .unwrap()
            .unwrap();
        fs::rename(&repo.obs, repo.env.path().join("old-obs")).unwrap();
        let error = ctx.open_workspace_root(&ws).unwrap_err();
        assert!(is_identity_refusal(&error), "{error:#}");
        assert!(error.to_string().contains("no longer usable"), "{error:#}");
    }

    fn select(ctx: &RepoContext, name: &str, root: &Path) -> SwitchTarget {
        ctx.select_switch_target(name, WorkspaceRoot::Resolved(root))
            .expect("selection must not be indeterminate")
            .expect("a present root is selectable")
    }

    #[test]
    fn a_switch_destination_with_no_directory_is_not_selectable() {
        let tmp = TempDir::new().unwrap();
        let (repo_root, linked) = repo_tree(tmp.path(), 1);
        let ctx = RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        // jj's own sentinel: no path at all, so nothing to `cd` to.
        let refusal = ctx
            .select_switch_target("gone", WorkspaceRoot::Unavailable("no such file"))
            .unwrap()
            .expect_err("an unresolvable root is not a destination");
        assert!(
            refusal.contains("destination unavailable"),
            "unexpected refusal: {refusal}"
        );

        // A known path that is not there is the same problem with a different
        // origin, and gets the same answer.
        fs::remove_dir_all(&linked[0]).unwrap();
        let refusal = ctx
            .select_switch_target("obs", WorkspaceRoot::Resolved(&linked[0]))
            .unwrap()
            .expect_err("a missing root is not a destination");
        assert!(
            refusal.contains("destination unavailable"),
            "unexpected refusal: {refusal}"
        );
    }

    #[test]
    fn a_broken_but_present_destination_is_selectable_and_carries_its_issue() {
        let tmp = TempDir::new().unwrap();
        let (repo_root, linked) = repo_tree(tmp.path(), 1);
        let ctx = RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        let healthy = select(&ctx, "obs", &linked[0]);
        assert!(healthy.issue.is_none());

        fs::write(linked[0].join(".jj").join("repo"), b"../../gone/.jj/repo").unwrap();
        let broken = select(&ctx, "obs", &linked[0]);
        assert!(
            matches!(
                broken.issue,
                Some(WorkspaceIssue::Unlinked(LinkBreak::DanglingPointer { .. }))
            ),
            "unexpected issue: {:?}",
            broken.issue
        );
    }

    #[test]
    fn revalidation_applies_the_table_to_the_state_it_finds_now() {
        let fx = JjRepo::new();
        let obs = fx.obs.clone();
        let ctx = fx.ctx();
        let target = select(&ctx, "obs", &obs);

        assert_eq!(
            ctx.revalidate_switch_target(&target).unwrap(),
            SwitchDisposition::Proceed
        );

        // Attached at selection, broken at application: the decision follows the
        // current issue, not the cached one, and the root inode never moved.
        fs::write(obs.join(".jj").join("repo"), b"../../gone/.jj/repo").unwrap();
        let SwitchDisposition::ProceedWithWarning(warning) =
            ctx.revalidate_switch_target(&target).unwrap()
        else {
            panic!("a usable root must still be reachable");
        };
        assert!(
            warning.contains("names a path that does not exist"),
            "the warning must name the cause: {warning}"
        );
        assert!(
            warning.contains("jj workspace update-stale"),
            "and the repair: {warning}"
        );
    }

    #[test]
    fn revalidation_refuses_a_destination_that_moved_out_from_under_it() {
        let fx = JjRepo::new();
        let obs = fx.obs.clone();
        let ctx = fx.ctx();
        let target = select(&ctx, "obs", &obs);

        // Forgotten and re-added at a different path, with the original
        // directory left intact. `recheck()` alone passes here, since it
        // re-resolves the path already held, so revalidation goes back to the
        // registry and compares against the fresh root.
        let jj = |args: &[&str]| fx.jj(args);
        let moved = fx.env.path().join("obs-moved");
        jj(&["workspace", "forget", "obs"]);
        jj(&[
            "workspace",
            "add",
            "--revision",
            "@-",
            &moved.to_string_lossy(),
            "--name",
            "obs",
            "--message",
            "moved",
        ]);
        assert_eq!(target.dir.recheck().unwrap(), DirRecheck::Same);
        let SwitchDisposition::Refuse(refusal) = ctx.revalidate_switch_target(&target).unwrap()
        else {
            panic!("a re-registered destination must be refused");
        };
        assert!(
            refusal.contains("is now registered at"),
            "unexpected refusal: {refusal}"
        );

        // Forgotten outright.
        jj(&["workspace", "forget", "obs"]);
        let SwitchDisposition::Refuse(refusal) = ctx.revalidate_switch_target(&target).unwrap()
        else {
            panic!("a forgotten destination must be refused");
        };
        assert!(
            refusal.contains("no longer exists"),
            "unexpected refusal: {refusal}"
        );
    }

    #[test]
    fn revalidation_refuses_a_destination_replaced_at_the_same_path() {
        let fx = JjRepo::new();
        let obs = fx.obs.clone();
        let ctx = fx.ctx();
        let target = select(&ctx, "obs", &obs);

        // Same pathname, new inode. The registry still points here, so only the
        // retained identity can tell the difference.
        fs::remove_dir_all(&obs).unwrap();
        fs::create_dir(&obs).unwrap();
        let SwitchDisposition::Refuse(refusal) = ctx.revalidate_switch_target(&target).unwrap()
        else {
            panic!("a replaced destination must be refused");
        };
        assert!(
            refusal.contains("no longer the one that was selected"),
            "unexpected refusal: {refusal}"
        );

        // Gone entirely: there is nothing to cd to, and that is a different
        // message from "it was replaced".
        fs::remove_dir_all(&obs).unwrap();
        let SwitchDisposition::Refuse(refusal) = ctx.revalidate_switch_target(&target).unwrap()
        else {
            panic!("a vanished destination must be refused");
        };
        assert!(
            refusal.contains("destination unavailable"),
            "unexpected refusal: {refusal}"
        );
    }

    #[test]
    fn revalidation_aborts_when_attachment_cannot_be_determined() {
        let fx = JjRepo::new();
        let obs = fx.obs.clone();
        let ctx = fx.ctx();
        let target = select(&ctx, "obs", &obs);

        // ELOOP: neither absence nor a non-directory, so it is not an answer.
        // Indeterminate is an `Err`, never a `Refuse`; they are different
        // claims and a caller must not be able to confuse them.
        let jj_dir = obs.join(".jj");
        fs::remove_file(jj_dir.join("repo")).unwrap();
        std::os::unix::fs::symlink("loop", jj_dir.join("repo")).unwrap();
        std::os::unix::fs::symlink("repo", jj_dir.join("loop")).unwrap();
        assert!(ctx.revalidate_switch_target(&target).is_err());
    }

    #[test]
    fn repair_commands_take_exactly_one_workspace_name() {
        let issue = WorkspaceIssue::Unlinked(LinkBreak::NoJjDir);
        for (name, word) in [
            ("feat", "feat"),
            ("alpha beta", "'alpha beta'"),
            ("-all", "-- -all"),
            ("a'b", "'a'\"'\"'b'"),
            ("$(echo x)", "'$(echo x)'"),
            ("line\nbreak", ""),
        ] {
            for advice in [
                repair_advice(name, &issue),
                forget_refusal(name, "unknown").to_string(),
            ] {
                if word.is_empty() {
                    assert!(
                        !advice.contains("jj workspace forget") && !advice.contains('\n'),
                        "{advice}"
                    );
                    assert!(
                        advice.contains("registration") || advice.contains("forget"),
                        "{advice}"
                    );
                } else {
                    assert!(
                        advice.contains(&format!("`jj workspace forget {word}`")),
                        "{advice}"
                    );
                }
            }
        }
    }

    #[test]
    fn hostile_text_in_a_diagnostic_is_escaped() {
        // Control characters would let a warning repaint the terminal. Names,
        // pointers and paths all reach these strings from outside.
        let issue = WorkspaceIssue::RootUnavailable {
            root: None,
            diagnostic: "gone\r\u{1b}[2Kquiet".to_string(),
        };
        let rendered = issue.to_string();
        assert!(!rendered.contains('\r') && !rendered.contains('\u{1b}'));

        // A non-UTF-8 pointer renders as `\xNN` rather than U+FFFD, so two
        // different broken pointers cannot render identically. The user is
        // being told to correct that exact byte string.
        let one = LinkBreak::DanglingPointer {
            stored: b"../\xff/repo".to_vec(),
        }
        .to_string();
        let two = LinkBreak::DanglingPointer {
            stored: b"../\xfe/repo".to_vec(),
        }
        .to_string();
        assert!(one.contains(r"\xff"), "unexpected rendering: {one}");
        assert_ne!(one, two);

        // A pointer truncated mid-sequence: `Utf8Error::error_len()` is `None`
        // there, and treating that as "one bad byte" would loop or panic rather
        // than escape the remainder.
        let truncated = LinkBreak::DanglingPointer {
            stored: b"../repo/\xf0\x9f".to_vec(),
        }
        .to_string();
        assert!(
            truncated.ends_with(r"\xf0\x9f names a path that does not exist"),
            "unexpected rendering: {truncated}"
        );
    }
}
