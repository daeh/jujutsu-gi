use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use crate::approvals::{ApprovedHookPlan, Phase, render_line, render_path};
use crate::jj_utils::JiDir;
use crate::jujutsu::{GitRefKind, WorkspaceRoot};
use crate::state_dir::{IGNORE_ALL, IGNORE_FILE, StateDir};
use crate::workspace_link::{self, AssessedWorkspace, DirIdentity, RepoContext, WorkspaceIssue};
use crate::{config, finder_xattrs, hooks, jujutsu, mutation_rev, operations};

use super::create_unwind::{self, CreateFailureReport, CreationTransaction};
use super::creation_target::PlannedTarget;
use super::repo_lock::RepoLock;
use super::types::CreateResult;

/// The value a refused creation is about, when the refusal is the value's
/// fault: changing it (in the TUI, in the Create form) can make the creation
/// succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateInput {
    /// The destination path, or the workspace name jj derives from it.
    Destination,
    /// The bookmark name.
    Bookmark,
    /// The revision the workspace branches from.
    Revision,
}

/// A creation refused because of a value the user supplied.
///
/// Transparent: its `Display` is the wrapped error's top-level message and its
/// `source()` the wrapped error's source, so the rendered chain is exactly the
/// unwrapped one (the pattern of `workspace_link::IdentityRefusal`).
#[derive(Debug)]
pub struct CreateInputRefusal {
    input: CreateInput,
    error: anyhow::Error,
}

impl CreateInputRefusal {
    pub(crate) fn new(input: CreateInput, error: anyhow::Error) -> Self {
        Self { input, error }
    }

    pub fn input(&self) -> CreateInput {
        self.input
    }
}

impl std::fmt::Display for CreateInputRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Anyhow renders the causes itself; alternate formatting must not
        // include them in the top-level message a second time.
        write!(f, "{}", self.error)
    }
}

impl std::error::Error for CreateInputRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

/// `error`, marked as `input`'s fault.
pub(crate) fn input_refusal(input: CreateInput, error: anyhow::Error) -> anyhow::Error {
    CreateInputRefusal::new(input, error).into()
}

/// The value `error` refuses the creation over, if any. Looks through the
/// unwind's [`CreateFailureReport`] to the failure that triggered it.
pub fn refused_input(error: &anyhow::Error) -> Option<CreateInput> {
    error.chain().find_map(|cause| {
        if let Some(refusal) = cause.downcast_ref::<CreateInputRefusal>() {
            return Some(refusal.input());
        }
        cause
            .downcast_ref::<CreateFailureReport>()
            .and_then(|report| refused_input(report.trigger()))
    })
}

/// Where `ji new` puts the workspace.
#[derive(Clone, Copy, Debug)]
pub enum Destination<'a> {
    /// The configured `workspace-path` template.
    Template,
    /// An explicit path, which replaces the template.
    Path(&'a str),
    /// Inside the workspace `ji` was run from.
    Nested,
}

impl<'a> Destination<'a> {
    /// `path` if there is one, otherwise the template.
    pub fn from_override(path: Option<&'a str>) -> Self {
        path.map_or(Self::Template, Self::Path)
    }
}

/// Nested workspaces live under `.ji/workspaces/` in the current workspace.
const NESTED_DIR: [&str; 2] = [".ji", "workspaces"];

/// Owned-data carrier for a deferred `create` invocation (see
/// `PendingHandoff::Create`). `Config` is cloned out of `App.config` at
/// deferral time so the drain block doesn't need to borrow `App`.
///
/// It carries the session's `RepoContext` rather than a repository path: a
/// deferred create that re-derived its own root could be handed a directory that
/// stopped being this repository's between the dialog and the drain.
pub struct CreateParamsOwned {
    pub ctx: RepoContext,
    pub config: config::Config,
    pub repo_name: String,
    pub bookmark: String,
    pub revision: String,
    pub entry_ws_root: PathBuf,
    pub source_ws_root: PathBuf,
    pub ws_path: PathBuf,
    pub msg: String,
    /// The approval gate's result: the frozen plan, what the modal confirmed,
    /// and the identity and store to revalidate against once raw mode is gone.
    pub gate: crate::approvals::GateOutcome,
    /// The source as the TUI captured it when the dialog opened. See
    /// [`CreateParams::source_expect`].
    pub source_expect: Option<SourceExpectation>,
}

/// A creation's source as it was when the user chose it: what creation
/// requires still to be true before it touches anything.
///
/// The TUI captures this when the Create dialog opens, so the source that
/// executes is the one the user saw, not whatever the list selection or the
/// registry says by then. Each field rules out a different substitute:
///
/// - `name` and `root`: the workspace is still registered under that name, at
///   that recorded path, and the path still leads to the same directory;
/// - `admin`: `<root>/.jj` is the same directory. A forget and re-add at the
///   same root recreates it even when the root inode survives, and even if
///   the original change is later restored with `jj edit`;
/// - `change_id`: the working-copy change is the one the dialog was built
///   from.
#[derive(Clone, Debug)]
pub struct SourceExpectation {
    pub name: String,
    pub root: workspace_link::RetainedDir,
    pub admin: DirIdentity,
    pub change_id: String,
}

impl SourceExpectation {
    /// Capture the workspace `name` at `root`, whose working-copy change is
    /// `change_id`.
    pub fn capture(name: &str, root: &Path, change_id: &str) -> Result<Self> {
        let retained = workspace_link::RetainedDir::capture(root)?;
        let admin = DirIdentity::of(&root.join(".jj"))?;
        Ok(Self {
            name: name.to_string(),
            root: retained,
            admin,
            change_id: change_id.to_string(),
        })
    }

    /// Whether the source still holds, against one recorded-state read of the
    /// registry. Any read that fails refuses: an expectation that cannot be
    /// checked does not hold.
    pub(crate) fn verify(&self, ctx: &RepoContext) -> Result<Vec<jujutsu::WorkspaceEntry>> {
        let name = render_line(&self.name);
        let refuse = |why: String| -> Result<Vec<jujutsu::WorkspaceEntry>> {
            anyhow::bail!(
                "the source workspace {name} {why} since the Create dialog opened; open it \
                 again to create from the workspace as it is now"
            )
        };
        let entries = jujutsu::list_workspace_entries(ctx).with_context(|| {
            format!(
                "could not re-read the workspace registry to confirm the source workspace {name}"
            )
        })?;
        let Some(entry) = entries.iter().find(|e| e.name == self.name) else {
            return refuse("is no longer registered".to_string());
        };
        let root = self.root.operational_path();
        if entry.path != root {
            return refuse(format!("was re-registered at {}", render_path(&entry.path)));
        }
        match self.root.recheck()? {
            workspace_link::DirRecheck::Same => {}
            workspace_link::DirRecheck::Missing => {
                return refuse(format!("lost its directory {}", render_path(root)));
            }
            workspace_link::DirRecheck::Replaced => {
                return refuse(format!("had its directory {} replaced", render_path(root)));
            }
        }
        let admin = DirIdentity::of(&root.join(".jj"))?;
        if !admin.same_object(&self.admin) {
            return refuse("was forgotten and re-added".to_string());
        }
        if entry.change_id != self.change_id {
            return refuse(format!(
                "moved its working-copy change from {} to {}",
                render_line(&self.change_id),
                render_line(&entry.change_id)
            ));
        }
        Ok(entries)
    }
}

/// Everything `create` consumes, with the three workspace contexts named apart.
///
/// Conflating these three is how a capture ends up scanning the wrong
/// directory:
///
/// - `entry_ws_root`: the CLI invocation workspace, or the anchored default
///   workspace when creation is requested through the TUI. `revision` is
///   evaluated here, so `@` is this workspace's commit.
/// - `source_ws_root`: the workspace the new one branches from. The same as
///   the entry workspace on the CLI; the *selected* workspace in the TUI.
/// - The repository root, which `jj workspace add` runs from: the anchored
///   default workspace, potentially distinct from the source. It stays where it
///   is: `jj workspace add` copies sparse patterns from the workspace it runs in
///   (`SparseInheritance::Copy`), so relocating it would silently change which
///   files every new workspace materializes.
///
/// Both roots are workspace *roots*, not arbitrary directories. `XattrGuard`
/// joins root-relative tracked paths onto the path it is given, so a
/// subdirectory produces wrong paths and a silently empty capture, and the
/// CLI hands creation `std::env::current_dir()`, which can be exactly that.
/// This is a normalization, not a change to which workspace is the source.
pub struct CreateParams<'a> {
    /// The anchored repository. `ctx.root()` is the only source of the
    /// repository root here; a separate `repo_root` field would let a caller
    /// assess against one root and run against another.
    pub ctx: &'a RepoContext,
    pub config: &'a config::Config,
    pub repo_name: &'a str,
    pub bookmark: &'a str,
    pub revision: &'a str,
    pub entry_ws_root: &'a Path,
    pub source_ws_root: &'a Path,
    pub ws_path: &'a Path,
    pub msg: &'a str,
    /// The approved hook batch. Creation runs *this*, not `config.pre_start` /
    /// `config.post_start`: a gate that only decided whether to proceed would
    /// leave later code free to re-read the configuration and run something the
    /// user never saw.
    pub hooks: &'a ApprovedHookPlan,
    /// How post-creation failures are *reported*, not whether they are: false
    /// (CLI) propagates them, true (TUI) keeps the workspace and returns them
    /// on `CreateResult::warnings`.
    pub quiet: bool,
    /// The source as the user chose it, which must still hold before anything
    /// is snapshotted. The TUI passes the dialog's capture; the CLI passes
    /// `None`, since its source is the directory it was invoked in, resolved
    /// at that moment.
    pub source_expect: Option<&'a SourceExpectation>,
    /// The workspace `ws_path` must stay inside, for `ji new --nested`. ji then
    /// makes the directory for nested workspaces and its ignore file, and
    /// refuses if anything on the way there leads out of this workspace.
    pub contained_in: Option<&'a AssessedWorkspace>,
}

/// The containing workspace's recorded root and any skipped-root advisories.
#[derive(Clone, Debug)]
pub struct ResolvedSourceRoot {
    pub root: PathBuf,
    pub advisories: Vec<String>,
}

/// Resolve a directory to the root of the workspace containing it.
///
/// The nearest registered workspace root that is an ancestor of `dir` wins, so
/// a nested workspace beats the repository root. A failed workspace query is an
/// error, never a fallback to "use the directory as given": this selects the
/// workspace that creation snapshots and hands to hooks, so guessing is unsafe.
///
/// If `dir` cannot be resolved, refuse rather than falling back to its lexical
/// parents. Even a resolvable spelling such as `/repo/escape/child` can leave
/// the repository through the `escape` symlink, so only the canonical ancestry
/// is walked.
///
/// Containment is decided by directory identity along `dir`'s ancestors, not by
/// canonical string prefix. A directory reached through
/// `/System/Volumes/Data/Users/…` canonicalizes under that spelling while the
/// registry's root canonicalizes under `/Users/…` (an APFS firmlink): same
/// objects, different strings, so a prefix test never matches.
///
/// Every ancestor match requires a fresh proof of the nearest container.
/// Identification alone is insufficient: a registered path can be recreated as
/// an unrelated directory after its workspace moved, so even an identified
/// registration may be stale. A pathless entry, an absent recorded path, or an
/// unresolvable path can likewise conceal a nearer live workspace.
/// Only a candidate that is itself the matched root needs no additional walk.
/// Otherwise, walking its canonical ancestry must reach that root before any
/// other directory holding `.jj`. jj's own discovery takes the nearest `.jj`,
/// so this proof always passes in a healthy repository. A nearer `.jj` or an
/// unreadable ancestor refuses. Any registrations without identified roots are
/// named in the refusal, including when there is no registered ancestor match.
/// A witness retained at discovery cannot establish this: a nested workspace
/// may have appeared or moved since then, so the proof is read fresh at
/// resolution time.
///
/// Only unresolvable roots produce skip advisories after a successful proof;
/// absent and pathless registrations add none here.
pub fn resolve_workspace_root(ctx: &RepoContext, dir: &Path) -> Result<ResolvedSourceRoot> {
    let entries = jujutsu::list_workspace_entries(ctx)
        .context("listing workspaces to resolve the invoking workspace root")?;
    for entry in &entries {
        entry.root_state()?;
    }
    let registered = ctx.registered_roots(entries.iter().map(|entry| entry.path.as_path()));
    let unidentified = entries
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            !registered
                .identified
                .iter()
                .any(|(identified, _)| identified == index)
        })
        .map(|(index, entry)| {
            let name = render_line(&entry.name);
            match entry.root_state()? {
                WorkspaceRoot::Unavailable(diagnostic) => Ok(format!(
                    "workspace '{name}' has no recorded or renderable root: {}",
                    render_line(diagnostic)
                )),
                WorkspaceRoot::Resolved(root) => {
                    let path = render_path(root);
                    Ok(
                        match registered
                            .unresolvable
                            .iter()
                            .find(|root| root.index == index)
                        {
                            Some(root) => format!(
                                "workspace '{name}' at {path} cannot be resolved: {}",
                                render_line(&root.error)
                            ),
                            None => {
                                format!("workspace '{name}' has an absent recorded root: {path}")
                            }
                        },
                    )
                }
            }
        })
        .collect::<Result<Vec<_>>>()?
        .join("; ");
    let refusal = || {
        format!(
            "cannot establish the nearest workspace containing {} while registrations lack identified roots: {unidentified}",
            render_path(dir)
        )
    };

    // Walk canonical ancestry: a lexical parent may be outside the directory
    // reached through a symlink. Each match is still decided by dev/ino.
    let canonical =
        std::fs::canonicalize(dir).with_context(|| format!("resolving {}", render_path(dir)))?;
    let mut matched = None;
    for (depth, ancestor) in canonical.ancestors().enumerate() {
        let identity = DirIdentity::of(ancestor).with_context(|| {
            if unidentified.is_empty() {
                format!("resolving {}", render_path(ancestor))
            } else {
                refusal()
            }
        })?;
        if let Some((index, registered_identity)) = registered
            .identified
            .iter()
            .find(|(_, registered)| registered.same_object(&identity))
        {
            matched = Some((*index, registered_identity, depth == 0));
            break;
        }
    }
    let Some((index, identity, candidate_itself)) = matched else {
        if !unidentified.is_empty() {
            anyhow::bail!("{}", refusal());
        }
        anyhow::bail!(
            "{} is not inside any workspace of this repository",
            render_path(dir)
        );
    };

    if !candidate_itself {
        let matched_root = &entries[index].path;
        let nearest = workspace_link::nearest_jj_ancestor(&canonical).with_context(|| {
            if unidentified.is_empty() {
                format!(
                    "cannot establish the nearest workspace directory containing {} for the matched registered root {}",
                    render_path(dir),
                    render_path(matched_root)
                )
            } else {
                refusal()
            }
        })?;
        match nearest {
            Some(nearest) if nearest.same_object(identity) => {}
            _ if !unidentified.is_empty() => anyhow::bail!("{}", refusal()),
            Some(nearest) => anyhow::bail!(
                "the nearest workspace directory containing {} ({}) is not the matched registered root {}",
                render_path(dir),
                render_path(nearest.path()),
                render_path(matched_root)
            ),
            None => anyhow::bail!(
                "no ancestor of {} holds a .jj directory for the matched registered root {}",
                render_path(dir),
                render_path(matched_root)
            ),
        }
    }
    let advisories = registered
        .unresolvable
        .into_iter()
        .map(|root| {
            let name = &entries[root.index].name;
            let issue = WorkspaceIssue::RootUnavailable {
                root: Some(root.root),
                diagnostic: root.error,
            };
            format!(
                "skipping workspace '{}' while resolving the source: {issue}. {}",
                render_line(name),
                workspace_link::repair_advice(name, &issue)
            )
        })
        .collect();
    Ok(ResolvedSourceRoot {
        root: entries[index].path.clone(),
        advisories,
    })
}

/// What the preflight established before anything was touched.
///
/// Directory ownership rests on the observation recorded here, not on a later
/// re-check: naming it for what it is keeps the accepted preflight-to-add race
/// visible rather than implied away.
#[derive(Debug, Clone)]
pub struct CreationPreflight {
    /// The workspace name jj will derive from the destination's basename.
    pub attempted_name: String,
    /// Nothing existed at the destination when it was checked.
    ///
    /// A preflight observation of the requested spelling, not the
    /// directory-ownership signal: that is
    /// `CreationTransaction::destination_created`, established later on the
    /// frozen destination. Deleting on the strength of this one could remove an
    /// entry ji did not create.
    pub destination_absent_at_preflight: bool,
    /// A bookmark of the requested name that already exists, or a Git branch
    /// the next live jj command would import as one. Recorded rather than raised here, because the
    /// two surfaces treat a bookmark failure differently and this is the same
    /// failure, found earlier.
    pub bookmark_taken: Option<NameHolder>,
}

/// What already holds a bookmark name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameHolder {
    Bookmark,
    /// Only a Git branch jj has not imported yet, which `jj bookmark list` does
    /// not show.
    PendingGitBranch,
    PendingRemoteBranch(String),
    /// Deleted locally, still tracked at a remote.
    TrackedRemote,
}

/// Refuse predictable failures before the first snapshot.
///
/// "A collision costs nothing" is only true of ji's own checks: jj's command
/// setup may snapshot the invoking workspace *before* it rejects a duplicate
/// name, so ji does its own checking first.
///
/// Every check is fallible in the strict sense. A failed jj query aborts rather
/// than degrading to "the name is free"; that degradation would license the
/// whole create-and-unwind path on a false premise.
pub fn preflight(params: &CreateParams<'_>) -> Result<CreationPreflight> {
    // jj derives the workspace name from the destination's basename and
    // rejects a non-UTF-8 one (jj 0.48.0, `cli/src/commands/workspace/add.rs:121-132`), but only *after* its
    // command setup may already have snapshotted. Matching the rule here means
    // ji never progresses the source and then hits an entirely predictable
    // failure. It is also why ji does not pass `--name`: an explicit UTF-8
    // name would *permit* a non-UTF-8 destination path jj would otherwise
    // reject, widening the accepted input set for no benefit.
    let attempted_name = params
        .ws_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .with_context(|| {
            format!(
                "workspace destination {} has no usable name — \
                 jj derives the workspace name from the last path component, \
                 which must be non-empty and valid UTF-8",
                params.ws_path.display()
            )
        })?
        .to_string();

    // jj accepts a control character in a workspace name (it checks only
    // non-empty and non-duplicate) but renders it back as an escaped revset
    // symbol, so every round trip through `jj workspace list` has to decode it
    // exactly. ji decodes it and refuses the name anyway: the unwind's
    // destructive half compares a registered name with the attempted one, and a
    // directory removal should not hinge on that comparison when refusing is
    // free.
    if let Some(c) = attempted_name.chars().find(|c| c.is_control()) {
        anyhow::bail!(
            "workspace destination {} has a control character (U+{:04X}) in its name — \
             jj would accept it, but ji will not create a workspace whose name it \
             cannot compare unambiguously",
            params.ws_path.display(),
            c as u32
        );
    }

    let entries = jujutsu::list_workspace_entries(params.ctx)
        .context("listing workspaces to check the new workspace name")?;
    if entries.iter().any(|e| e.name == attempted_name) {
        return Err(input_refusal(
            CreateInput::Destination,
            anyhow::anyhow!("workspace '{attempted_name}' already exists"),
        ));
    }

    // `symlink_metadata`, not `exists()`: a dangling symlink *is* a
    // pre-existing entry, and must never let the unwind claim it created the
    // destination. (jj's own check uses `exists()`, which follows it.)
    let destination_absent_at_preflight = match std::fs::symlink_metadata(params.ws_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Ok(_) => {
            return Err(input_refusal(
                CreateInput::Destination,
                anyhow::anyhow!(
                    "workspace path already exists: {}",
                    params.ws_path.display()
                ),
            ));
        }
        Err(e) => {
            return Err(e)
                .with_context(|| format!("checking workspace path {}", params.ws_path.display()));
        }
    };

    // Refuse a bookmark name jj's argument parsing would reject before anything
    // is dispatched. Once `jj bookmark create` has been dispatched, a failure
    // means ji cannot tell what it did, so the registration evidence degrades
    // to `Unknown` and the unwind stops forgetting by name. Catching the
    // predictable cases here keeps a mistyped bookmark fully retryable.
    //
    // Conservative rather than a reimplementation of jj's grammar
    // (jj 0.48.0, `dsl/src/revset.pest:24-29`): `XID_CONTINUE | "_" | "*" |
    // "/"`, joined by `.`, runs of `-`, or `+`, which would need Unicode tables ji does
    // not depend on. Whitespace, control characters and emptiness are outside
    // it, so refusing them cannot reject a name jj would take; anything subtler
    // still reaches jj and fails closed.
    if params.bookmark.is_empty()
        || params
            .bookmark
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(input_refusal(
            CreateInput::Bookmark,
            anyhow::anyhow!(
                "bookmark name {:?} is not a name jj can parse — it must not be empty or contain \
                 whitespace or control characters",
                params.bookmark
            ),
        ));
    }

    mutation_rev::refuse_id_shaped_name(params.bookmark)
        .map_err(|e| input_refusal(CreateInput::Bookmark, e))?;

    // Creation runs live jj commands, and in a colocated workspace those import
    // pending Git refs, so the name checks below look at them as well as at
    // jj's bookmarks. One read serves all three checks.
    let sanitized = params.bookmark.replace('/', "-");
    let git_refs = jujutsu::pending_git_refs(params.ctx, |r| {
        mutation_rev::is_id_shaped(&r.name)
            || (r.kind == GitRefKind::Branch && r.name.replace('/', "-") == sanitized)
            || (r.kind == GitRefKind::RemoteBranch && r.name == params.bookmark)
    })
    .with_context(|| format!("checking bookmark '{}'", params.bookmark))?;
    mutation_rev::refuse_id_shaped_refs_among(params.ctx, &git_refs)?;
    // Only local Git branches participate in the sanitized name check.
    let git_branches: Vec<&str> = git_refs
        .iter()
        .filter(|r| r.kind == GitRefKind::Branch)
        .map(|r| r.name.as_str())
        .collect();

    // A conflicted bookmark of this name is an error from `bookmark_target`,
    // which is the right outcome: ji would be creating a bookmark it cannot
    // reason about.
    let bookmark_taken = if jujutsu::bookmark_target(params.ctx, params.bookmark)
        .with_context(|| format!("checking bookmark '{}'", params.bookmark))?
        .is_some()
    {
        Some(NameHolder::Bookmark)
    } else if git_branches.contains(&params.bookmark) {
        Some(NameHolder::PendingGitBranch)
    } else if let Some(branch) = git_refs
        .iter()
        .find(|r| r.kind == GitRefKind::RemoteBranch && r.name == params.bookmark)
    {
        Some(NameHolder::PendingRemoteBranch(branch.remote.clone()))
    } else if !crate::jj_utils::resolve_change_id(
        params.ctx,
        &format!(
            "latest(tracked_remote_bookmarks({}))",
            jujutsu::exact_bookmark_pattern(params.bookmark)
        ),
    )
    .context("checking for tracked remote bookmarks")?
    .is_empty()
    {
        Some(NameHolder::TrackedRemote)
    } else {
        None
    };
    refuse_shared_workspace_name(params.ctx, params.bookmark, &sanitized, &git_branches)?;

    Ok(CreationPreflight {
        attempted_name,
        destination_absent_at_preflight,
        bookmark_taken,
    })
}

/// Refuse `bookmark` while a different bookmark sanitizes to the same workspace
/// name: closing the workspace later could not tell which of the two is its
/// own. `git_branches` are the pending Git branches that sanitize to it.
fn refuse_shared_workspace_name(
    ctx: &RepoContext,
    bookmark: &str,
    sanitized: &str,
    git_branches: &[&str],
) -> Result<()> {
    let matches = match jujutsu::resolve_singular_bookmark(ctx, sanitized) {
        Ok(found) => found.into_iter().map(|b| b.name).collect(),
        Err(e) => {
            if let Some(ambiguous) = e.downcast_ref::<jujutsu::AmbiguousBookmark>() {
                ambiguous.names().to_vec()
            } else if let Some(conflicted) = e
                .downcast_ref::<jujutsu::ConflictedBookmark>()
                .filter(|conflicted| conflicted.name() != bookmark)
            {
                // Resolving the conflict would not free the name.
                vec![conflicted.name().to_string()]
            } else {
                return Err(e).with_context(|| format!("checking bookmark '{bookmark}'"));
            }
        }
    };
    // A real bookmark is named first: the user can find it with jj.
    let other = if let Some(name) = matches.iter().find(|name| *name != bookmark) {
        format!("existing bookmark '{name}'")
    } else if let Some(name) = git_branches.iter().find(|name| **name != bookmark) {
        format!("Git branch '{name}', which jj has not imported yet")
    } else {
        return Ok(());
    };
    Err(input_refusal(
        CreateInput::Bookmark,
        anyhow::anyhow!(
            "bookmark '{bookmark}' would share the workspace name '{sanitized}' with the {other}; \
             choose another name"
        ),
    ))
}

/// Undo what creation managed to do, and package the failure with it.
///
/// The Finder-metadata pass runs *after* the unwind, not before: restoring the
/// source re-materializes its files, and jj strips xattrs and severs hard links
/// every time it does that. On the ordinary success path restoration still
/// happens before hooks run, so hooks see intact aliases.
fn unwind_and_report(
    ctx: &RepoContext,
    txn: &CreationTransaction,
    trigger: anyhow::Error,
    mut warnings: Vec<String>,
    earlier_errors: &[super::types::PostOperationError],
    xattr_guard: &finder_xattrs::XattrGuard,
    source_capture: &[AssessedWorkspace],
) -> anyhow::Error {
    let unwind = create_unwind::run_unwind(ctx, txn);
    // `earlier_errors` are restore failures the caller collected before the
    // current failure. They are carried in explicitly because the fresh restore
    // below cannot reproduce them: it covers only the source, so a destination
    // refusal would be lost, and a source refusal vanishes if the pointer was
    // repaired in between.
    //
    // They go to `failures`, not `warnings`: these are involved identity
    // refusals, and the warning channel would render them as `warning:`.
    let mut failures: Vec<String> = earlier_errors
        .iter()
        .map(|e| match e {
            // The message alone, so the same refusal produced again below is a
            // byte-identical duplicate the sort/dedup can collapse.
            // `fold_restore` only builds `Message`s, but a `Command` is still
            // reported rather than dropped.
            super::types::PostOperationError::Message(m) => m.clone(),
            other @ super::types::PostOperationError::Command { .. } => other.display_block(),
        })
        .collect();
    let report = xattr_guard.restore(ctx, source_capture);
    failures.extend(report.involved_failures);
    // Dedup across the two reports, which `RestoreReport::finish` cannot do: a
    // persistent source refusal produces identical text in both.
    failures.sort();
    failures.dedup();
    warnings.extend(report.warnings);
    CreateFailureReport::new(trigger, unwind, warnings, failures).into()
}

/// Assess the two workspaces creation consumes, before it touches either.
///
/// Creation snapshots both `entry_ws_root` and `source_ws_root`, so assessing
/// only the source would snapshot a foreign entry workspace whenever the user
/// selected a healthy source from elsewhere. A failure is fatal, as for any
/// involved workspace in the protection phase: these two are inputs.
///
/// Deduplicated on [`DirIdentity::same_object`] rather than on path equality:
/// the two roots reach ji through different routes (the CLI's resolved
/// invocation directory and the TUI's selected row) and can be the same
/// directory under two spellings.
/// Returns the deduplicated set to snapshot, plus the entry handle, in which
/// the revision is evaluated, and the source handle, which the Finder-metadata
/// guard needs by itself.
fn assess_involved(
    params: &CreateParams<'_>,
) -> Result<(Vec<AssessedWorkspace>, AssessedWorkspace, AssessedWorkspace)> {
    // Under an expectation (the TUI), the handles carry their registered
    // names, from the registry read the expectation check makes, so a stale
    // refusal names the workspace rather than its role. The roles stay in
    // the messages.
    let entries = match params.source_expect {
        Some(expect) => expect.verify(params.ctx)?,
        None => Vec::new(),
    };
    let registered = |role: &str, root: &Path| -> String {
        match (role, params.source_expect) {
            ("source", Some(expect)) => expect.name.clone(),
            _ => entries
                .iter()
                .find(|e| e.path == root)
                .map_or_else(|| role.to_string(), |e| e.name.clone()),
        }
    };
    let assess = |role: &str, root: &Path| -> Result<AssessedWorkspace> {
        let name = if params.source_expect.is_some() {
            registered(role, root)
        } else {
            role.to_string()
        };
        match params
            .ctx
            .assess_workspace(&name, WorkspaceRoot::Resolved(root))?
        {
            Ok(handle) => Ok(handle),
            Err(issue) => {
                // The advice is a command that takes the registered name.
                let advice = registered_name(params.ctx, root)
                    .map(|name| workspace_link::repair_advice(&name, &issue) + " ")
                    .unwrap_or_default();
                anyhow::bail!(
                    "the {role} workspace at {} is part of this creation, but {issue}. {advice}ji \
                     will not create a workspace from, or alongside, a directory it cannot prove \
                     is this repository's.",
                    render_path(root)
                )
            }
        }
    };
    let entry = assess("entry", params.entry_ws_root)?;
    let source = assess("source", params.source_ws_root)?;
    if let Some(expect) = params.source_expect
        && !expect.root.same_identity(source.identity())
    {
        anyhow::bail!(
            "{} is not the source workspace {} the Create dialog opened on",
            render_path(params.source_ws_root),
            render_line(&expect.name)
        );
    }
    let mut to_snapshot = vec![entry.clone()];
    if !entry.identity().same_object(source.identity()) {
        to_snapshot.push(source.clone());
    }
    Ok((to_snapshot, entry, source))
}

/// The name `root` is registered under. `None` if there is none, or if the
/// registry cannot be read: this is for advice, and a refusal stands without it.
fn registered_name(ctx: &RepoContext, root: &Path) -> Option<String> {
    let wanted = DirIdentity::of_existing(root).ok().flatten();
    let is_root = |entry: &jujutsu::WorkspaceEntry| {
        entry.path == root
            || wanted.as_ref().is_some_and(|wanted| {
                matches!(DirIdentity::of_existing(&entry.path), Ok(Some(found)) if found.same_object(wanted))
            })
    };
    let entries = jujutsu::list_workspace_entries(ctx).ok()?;
    entries.into_iter().find(is_root).map(|entry| entry.name)
}

/// What [`prepare`] established, for [`run`].
pub struct Prepared {
    /// Held from before the first check until [`run`] is done with it.
    lock: RepoLock,
    entry: AssessedWorkspace,
    source: AssessedWorkspace,
    preflight: CreationPreflight,
    warnings: Vec<String>,
}

/// Execute workspace creation with hooks.
pub fn create(params: &CreateParams<'_>) -> Result<CreateResult> {
    let lock = RepoLock::acquire(params.ctx, params.quiet)?;
    create_locked(params, lock)
}

pub(crate) fn create_locked(params: &CreateParams<'_>, lock: RepoLock) -> Result<CreateResult> {
    run(params, prepare(params, lock)?, || {})
}

/// Run the involved-workspace gate and preflight under the repository lock.
/// Nested creation prepares its ignore files before the first snapshot.
///
/// Both surfaces refuse stale workspaces with a typed
/// [`super::StaleInvolvedWorkspace`] so stale repair cannot displace pending
/// edits. Classify the snapshot error itself, without another command.
pub(crate) fn prepare(params: &CreateParams<'_>, lock: RepoLock) -> Result<Prepared> {
    let quiet = params.quiet;

    // Before anything is read, snapshotted or written: creation does not go
    // through `prepare_execution_freshness`, so this is its own involved-
    // workspace gate.
    let (involved, entry, source) = assess_involved(params)?;
    // The revision is resolved inside the entry workspace, which loads its
    // config layer; anchoring checked only `default`'s.
    crate::config_layers::refuse_workspace_layer_shadowing(params.ctx.env(), &[entry.root()])?;

    // Everything jj would refuse anyway, refused before the first snapshot.
    let preflight = preflight(params)?;
    match preflight.bookmark_taken {
        Some(NameHolder::Bookmark) if !quiet => {
            anyhow::bail!("bookmark '{}' already exists", params.bookmark)
        }
        Some(NameHolder::PendingGitBranch) if !quiet => anyhow::bail!(
            "Git branch '{}' already exists, and jj has not imported it yet",
            params.bookmark
        ),
        Some(NameHolder::PendingRemoteBranch(ref remote)) if !quiet => anyhow::bail!(
            "Git branch '{remote}/{}' has not been imported yet. Run `jj git import` first.",
            params.bookmark
        ),
        Some(NameHolder::TrackedRemote) if !quiet => {
            // jj 0.48.0, cli/src/commands/bookmark/create.rs:73-84.
            let name = jujutsu::bookmark_symbol(params.bookmark);
            let pattern = if jujutsu::plain_bookmark(params.bookmark) {
                jujutsu::shell_quote_word(params.bookmark)
            } else {
                jujutsu::shell_quote_word(&jujutsu::exact_bookmark_pattern(params.bookmark))
            };
            anyhow::bail!(
                "Tracked remote bookmarks exist for deleted bookmark: {name}\n\
                 Use `jj bookmark set` to recreate the local bookmark. Run `jj bookmark untrack \
                 {pattern}` to disassociate them."
            )
        }
        _ => {}
    }

    // An unfinished ignore file would itself be tracked by the first snapshot.
    if let Some(workspace) = params.contained_in {
        prepare_nested_dir(params.ctx, workspace)?;
    }

    // Best-effort snapshots of both live workspaces before the Finder-metadata
    // capture, so `jj file list` (the capture's enumeration) sees files that
    // are on disk but not yet in `@` (a Finder alias just dropped on the
    // source, for instance). Deduplicated by identity above. Staleness and
    // identity errors refuse. Other snapshot failures shrink the tracked
    // list and are reported as warnings.
    let mut warnings: Vec<String> = Vec::new();
    for workspace in &involved {
        params.ctx.ensure_workspace(workspace)?;
        if let Err(e) = jujutsu::snapshot_ws(params.ctx, workspace) {
            if jujutsu::error_chain_is_stale(&e) {
                return Err(super::StaleInvolvedWorkspace::new(
                    workspace.name(),
                    workspace.root(),
                    e,
                )
                .into());
            }
            warnings.push(format!(
                "could not snapshot {} before creating the workspace: {e:#}",
                workspace.root().display()
            ));
        }
    }
    Ok(Prepared {
        lock,
        entry,
        source,
        preflight,
        warnings,
    })
}

/// Creation's second phase: everything after [`prepare`]. Under
/// `source_expect` the captured source is revalidated first (registration,
/// root, `.jj` identity and change id), since the approval store can be
/// written between the two phases.
///
/// The repository lock is released while hooks run: they can take minutes, and can
/// run ji themselves. It is taken again to undo a creation whose hook failed.
/// The TUI records its undo boundary at release. A hook can itself run ji,
/// so the operation head after hooks is no longer this creation's.
pub(crate) fn run(
    params: &CreateParams<'_>,
    prepared: Prepared,
    before_release: impl FnOnce(),
) -> Result<CreateResult> {
    let Prepared {
        lock,
        entry,
        source,
        preflight,
        warnings,
    } = prepared;
    // Keep the guard through any final export, including one after an unwind.
    let mut lock = Some(lock);
    let outcome = run_inner(
        params,
        &mut lock,
        &entry,
        source,
        preflight,
        warnings,
        before_release,
    );
    super::attach_git_export(params.ctx, outcome)
}

fn run_inner(
    params: &CreateParams<'_>,
    lock: &mut Option<RepoLock>,
    entry: &AssessedWorkspace,
    source: AssessedWorkspace,
    preflight: CreationPreflight,
    mut warnings: Vec<String>,
    before_release: impl FnOnce(),
) -> Result<CreateResult> {
    let config = params.config;
    let quiet = params.quiet;
    let repo_root = params.ctx.root();
    if let Some(expect) = params.source_expect {
        expect.verify(params.ctx)?;
    }

    // The source alone is what the Finder-metadata guard covers (the entry
    // workspace is snapshotted, not materialized), so it is captured under its
    // own assessed handle rather than a bare path.
    //
    // `capture_source` names the source as involved, which makes an identity
    // refusal stop creation rather than become a warning, for the enumeration
    // and per-file checks alike: the command is about to read from this
    // workspace. It also reads the source's files that carry no Finder
    // metadata, so the new workspace's pass can tell an alias whose flag was
    // already gone from one this creation lost.
    let source_capture = [source];
    let xattr_guard = finder_xattrs::XattrGuard::capture_source(
        params.ctx,
        &source_capture[0],
        config.preserve_finder_xattrs,
    )?;

    // Resolve and freeze the destination. This writes nothing: it only decides
    // where `jj workspace add` is allowed to create, and which parent
    // directories ji must make to get there.
    let planned = PlannedTarget::plan(repo_root, params.ws_path)?;
    let ws_path = planned.destination().to_path_buf();
    if let Some(workspace) = params.contained_in {
        ensure_contained(workspace, &ws_path)?;
    }
    let ws_path = ws_path.as_path();

    // From here on creation can leave the repository half-changed, so what it
    // does is recorded as it happens rather than reconstructed afterwards.
    //
    // Opened before the first `create_dir`, not after the add, so a failure on
    // a later parent component cannot strand an earlier one without a residue
    // report. Parent directories ji creates are recorded here, so `preflight`'s
    // "before anything was touched" holds only for the destination itself.
    let mut txn = CreationTransaction {
        ws_path: ws_path.to_path_buf(),
        source_ws: source_capture[0].clone(),
        attempted_name: preflight.attempted_name.clone(),
        // No ownership claim until ji has created and retained the leaf on the
        // frozen path; until then the unwind deletes nothing at the destination.
        destination_created: false,
        created_parents: Vec::new(),
        // Both are captured as creation reaches them: the source before it is
        // touched, the destination the moment ji makes it. Neither can be
        // reconstructed afterwards, and both authorize a deletion.
        destination: None,
        // From the assessed handle, not a fresh `RetainedDir::capture` of its
        // root, which would retain whatever is at that pathname now rather than
        // the directory the assessment accepted.
        source: Some(source_capture[0].retained()),
        workspace_added: false,
        registration: create_unwind::RegistrationEvidence::Uncaptured,
        bookmark_created: None,
        source_progress: operations::SourceProgress::NotProgressed,
        hook_output: create_unwind::HookOutput::NoneToKeep,
    };

    let destination_parent = match planned.create_parents(&mut txn.created_parents) {
        Ok(parent) => parent,
        Err(e) => {
            return Err(unwind_and_report(
                params.ctx,
                &txn,
                e,
                warnings,
                &[],
                &xattr_guard,
                &source_capture,
            ));
        }
    };
    // Create and retain the leaf only after proving absence and the parent.
    // create_dir refuses an entry that appeared after the absence check.
    match planned.create_leaf(&destination_parent) {
        Ok(destination) => {
            txn.destination_created = true;
            txn.destination = Some(destination);
        }
        Err(e) => {
            return Err(unwind_and_report(
                params.ctx,
                &txn,
                e,
                warnings,
                &[],
                &xattr_guard,
                &source_capture,
            ));
        }
    }

    // Revalidate immediately before the source is snapshotted, queried and
    // progressed: the interval since the capture above is short but not empty,
    // and what happens next writes to the source.
    if let Err(e) = params.ctx.ensure_workspace(&source_capture[0]) {
        return Err(unwind_and_report(
            params.ctx,
            &txn,
            e,
            warnings,
            &[],
            &xattr_guard,
            &source_capture,
        ));
    }
    let (source_progress, added) = operations::create_workspace(
        params.ctx,
        entry,
        &source_capture[0],
        params.revision,
        txn.destination.as_ref().expect("ji created the leaf"),
        params.msg,
        config.ji_author.as_deref(),
        params.contained_in,
    );
    txn.source_progress = source_progress;
    let undo_start = match added {
        Ok(start) => start,
        Err(e) => {
            // Neither an initial snapshot refusal nor a destination collision
            // can have registered anything, even at our own path.
            if refused_input(&e) == Some(CreateInput::Destination)
                || e.downcast_ref::<jujutsu::JjCommandError>()
                    .is_some_and(jujutsu::JjCommandError::sibling_operation)
            {
                txn.registration = create_unwind::RegistrationEvidence::Unknown(
                    "jj refused the creation before adding the workspace".into(),
                );
            }
            // Both surfaces unwind through `jj workspace add` and stop: this is
            // the one phase where the TUI is as transactional as the CLI,
            // because nothing downstream of it has happened yet.
            return Err(unwind_and_report(
                params.ctx,
                &txn,
                e,
                warnings,
                &[],
                &xattr_guard,
                &source_capture,
            ));
        }
    };
    txn.workspace_added = true;

    // jj filled the retained leaf. Attachment alone is insufficient: another
    // workspace of this repository could now occupy the same pathname.
    let destination = params
        .ctx
        .assess_workspace(&preflight.attempted_name, WorkspaceRoot::Resolved(ws_path))
        .and_then(|assessed| {
            assessed.map_err(|issue| {
                anyhow::anyhow!(
                    "the workspace just created at {} is not usable as a workspace of this \
                     repository: {issue}",
                    crate::approvals::render_path(ws_path)
                )
            })
        })
        .and_then(|destination| {
            let retained = txn.destination.as_ref().expect("ji created the leaf");
            anyhow::ensure!(
                retained.same_identity(destination.identity()),
                "destination identity continuity failed after workspace add"
            );
            // The checkout can take long enough for a directory to be moved.
            if let Some(workspace) = params.contained_in {
                ensure_contained(workspace, ws_path)?;
            }
            Ok(destination)
        });
    // Registration evidence is captured only after identity continuity passes.
    // The transaction keeps the original leaf, never a fresh capture.
    let destination = match destination {
        Ok(destination) => destination,
        Err(e) => {
            return Err(unwind_and_report(
                params.ctx,
                &txn,
                e,
                warnings,
                &[],
                &xattr_guard,
                &source_capture,
            ));
        }
    };
    // Immediately after the add, while nothing arbitrary has run: this is the
    // only moment the registration is provably this attempt's.
    txn.registration = create_unwind::RegistrationEvidence::capture(
        params.ctx,
        &preflight.attempted_name,
        &destination.retained(),
    );

    let bookmark_target = txn.registration.bookmark(params.bookmark);

    // Resolve the stale state the step-forward via --ignore-working-copy left
    // in the source. A failure is reported on both surfaces and fatal on
    // neither: the new workspace is usable, and the residue is a source that
    // needs `jj workspace update-stale`.
    //
    // Revalidate first, since update-stale materializes files in the source.
    if let Err(e) = params.ctx.ensure_workspace(&source_capture[0]) {
        // Past the add, the CLI unwinds; the TUI keeps the workspace and stops on this refusal.
        if quiet {
            return Err(e);
        }
        return Err(unwind_and_report(
            params.ctx,
            &txn,
            e,
            warnings,
            &[],
            &xattr_guard,
            &source_capture,
        ));
    }
    let stale_repair = jujutsu::update_workspace_stale(params.ctx, &source_capture[0]);
    txn.registration = match &stale_repair {
        Ok(_) => txn.registration.clone().refreshed(params.ctx),
        Err(e) => txn
            .registration
            .clone()
            .degraded(&format!("the source stale repair failed part-way: {e:#}")),
    };
    if let Err(e) = stale_repair {
        warnings.push(format!(
            "{} is still stale after the new workspace was created \
             (run `jj workspace update-stale` there): {e:#}",
            params.source_ws_root.display()
        ));
    }

    let ws_name = preflight.attempted_name;
    let bookmark = params.bookmark;

    // Restore Finder metadata before templates/hooks run: pre-start hooks
    // must see intact aliases. The source pass heals any source file the
    // update-stale above rewrote; the new-workspace pass scans everything
    // that was just materialized.
    //
    // Both passes cover involved workspaces: the source is named involved at
    // capture, and the destination is involved by definition. Their refusals do
    // not unwind, since the workspace exists and only a metadata pass failed;
    // they go to `errors` and make the CLI exit non-zero.
    let mut errors: Vec<super::types::PostOperationError> = Vec::new();
    super::fold_restore(
        xattr_guard.restore(params.ctx, &source_capture),
        &mut warnings,
        &mut errors,
    );
    super::fold_restore(
        xattr_guard.restore_new_workspace(params.ctx, &destination),
        &mut warnings,
        &mut errors,
    );

    // Past the add, the two surfaces diverge: the CLI unwinds and stops at the
    // first failure, the TUI keeps the workspace, carries on, and reports every
    // failure. `quiet` controls reporting, not whether failures surface.
    let bookmark_result = jujutsu::create_bookmark(params.ctx, &ws_name, bookmark);
    // Export before hooks see the bookmark, and before refreshing the head
    // fingerprint. Export can move the operation head even when it fails;
    // degraded evidence makes a later unwind conservatively keep the workspace.
    let export_result = super::export_git_refs_if_colocated(params.ctx);
    txn.registration = match &bookmark_result {
        Ok(()) => txn.registration.clone().refreshed(params.ctx),
        // A dispatched mutation that errored may have moved the head before
        // failing, so what it did is unknown. The predictable rejections are
        // made in the read-only preflight instead.
        Err(e) => txn
            .registration
            .clone()
            .degraded(&format!("the bookmark creation failed part-way: {e:#}")),
    };
    match export_result {
        Ok(notes) => warnings.extend(notes),
        Err(e) => {
            txn.registration = txn
                .registration
                .degraded(&format!("the Git export failed part-way: {e:#}"));
            warnings.push(format!("could not export Git refs: {e:#}"));
        }
    }
    match bookmark_result {
        Ok(()) => txn.bookmark_created = Some(bookmark_target),
        Err(e) if !quiet => {
            return Err(unwind_and_report(
                params.ctx,
                &txn,
                e.context("create bookmark"),
                warnings,
                &errors,
                &xattr_guard,
                &source_capture,
            ));
        }
        Err(e) => warnings.push(format!("could not create bookmark '{bookmark}': {e:#}")),
    }

    // Templates and hooks cannot run without the variables, so a failure here
    // skips both phases and is reported on both surfaces.
    match jujutsu::hook_vars(params.ctx, ws_path, &ws_name, bookmark, params.repo_name) {
        Ok(vars) => {
            let write_result =
                hooks::write_templates(params.ctx, &destination, &config.templates, &vars, quiet);
            match write_result {
                // Skips are surfaced on both surfaces: under `quiet` the TUI has
                // no stderr to read, so they ride out on CreateResult instead.
                Ok(notes) => warnings.extend(notes),
                Err(e) if !quiet => {
                    return Err(unwind_and_report(
                        params.ctx,
                        &txn,
                        e.context("write templates"),
                        warnings,
                        &errors,
                        &xattr_guard,
                        &source_capture,
                    ));
                }
                Err(e) => warnings.push(format!("{e:#}")),
            }

            // The baseline is exactly the state ji itself created, so it has to
            // be taken before the first hook runs; there is no recovering it
            // afterwards. Only the CLI can act on the comparison (the TUI keeps
            // the workspace either way), and only a hook can change anything
            // here, so the walk is skipped where it would have no consumer.
            let pre_start = params.hooks.phase_map(Phase::PreStart);
            let baseline = (!quiet && !pre_start.is_empty())
                .then(|| create_unwind::fingerprint_destination(params.ctx, &destination));

            // The hook boundary: past here ji no longer controls what moves, so
            // the evidence is frozen rather than refreshed.
            txn.registration = txn.registration.clone().sealed();
            before_release();
            drop(lock.take());
            let pre_result = hooks::run_blocking(
                params.ctx,
                &destination,
                "pre-start",
                &pre_start,
                &vars,
                quiet,
            );
            match pre_result {
                Ok(()) => {}
                Err(e) if !quiet => {
                    // A hook can leave the repository changed, and the wait
                    // itself can change what is safe to remove. Reopen and
                    // prove the repository before taking any more evidence.
                    match RepoLock::acquire(params.ctx, quiet) {
                        Ok(guard) => *lock = Some(guard),
                        Err(why) => {
                            return Err(create_unwind::retained_after_lock_failure(
                                &txn,
                                e.context("pre-start hook"),
                                why,
                                warnings,
                                &errors,
                            ));
                        }
                    }
                    // Retryability and hook output pull in opposite directions,
                    // and the comparison is what lets both hold: a hook that
                    // failed without changing anything leaves a removable
                    // destination, one that wrote first keeps it.
                    if let Some(baseline) = &baseline {
                        txn.hook_output = create_unwind::compare_destination(
                            baseline,
                            &create_unwind::fingerprint_destination(params.ctx, &destination),
                        );
                    }
                    return Err(unwind_and_report(
                        params.ctx,
                        &txn,
                        e.context("pre-start hook"),
                        warnings,
                        &errors,
                        &xattr_guard,
                        &source_capture,
                    ));
                }
                Err(e) => warnings.push(format!("{e:#}")),
            }
            // A `[post-start]` launch failure never unwinds and never fails the
            // command on either surface, but it is reported. An identity
            // refusal stops the remaining launches and carries the launch
            // failures accumulated so far, so both reach the user as warnings.
            match hooks::run_background(
                params.ctx,
                &destination,
                "post-start",
                &params.hooks.phase_map(Phase::PostStart),
                &vars,
                quiet,
            ) {
                Ok(launch_failures) => {
                    warnings.extend(launch_failures.iter().map(ToString::to_string));
                }
                Err(e) => warnings.push(format!("{e:#}")),
            }
        }
        Err(e) if !quiet => {
            return Err(unwind_and_report(
                params.ctx,
                &txn,
                e.context("hook variables"),
                warnings,
                &errors,
                &xattr_guard,
                &source_capture,
            ));
        }
        Err(e) => {
            warnings.push(format!(
                "could not build hook variables ({e:#}); templates and hooks were skipped"
            ));
            before_release();
        }
    }

    Ok(CreateResult {
        undo_start,
        workspace_name: ws_name,
        workspace_path: ws_path.to_path_buf(),
        errors,
        destination,
        warnings,
    })
}

/// Resolve the workspace path from CLI arguments or config template.
pub fn resolve_workspace_path(
    ctx: &RepoContext,
    config: &config::Config,
    repo_name: &str,
    bookmark: &str,
    path_override: Option<&str>,
) -> Result<PathBuf> {
    let repo_root = ctx.root();
    let ws_path_str = match path_override {
        // Relative overrides resolve against the repository root, matching the
        // TUI's field and the `workspace-path` template. `repo_root.join` below
        // leaves an absolute path as given.
        Some(p) => p.to_string(),
        None => {
            let vars = jujutsu::path_vars(ctx, bookmark, repo_name);
            hooks::expand(&config.workspace_path, &vars)
        }
    };
    let resolved = repo_root.join(&ws_path_str);
    validate_resolved_path(
        &resolved,
        repo_root,
        match path_override {
            Some(_) => None,
            None => Some(&config.workspace_path),
        },
    )?;
    Ok(resolved)
}

/// Where `ji new --nested` puts the workspace for `bookmark`:
/// `<workspace>/.ji/workspaces/<leaf>`. Writes nothing.
///
/// The leaf is the last component of the expanded `workspace-path` template when
/// that component names the bookmark, so the bookmark can be derived from the
/// workspace name as usual ([`hooks::derive_bookmark_from_ws_name`] makes the
/// same test). Otherwise it is the bookmark itself, with each `/` replaced.
///
/// Refuses a symlink at `.ji` or `.ji/workspaces`, even one that stays inside
/// the workspace: the ignore file would not hide a tracked link.
pub fn resolve_nested_path(
    ctx: &RepoContext,
    config: &config::Config,
    repo_name: &str,
    bookmark: &str,
    workspace: &AssessedWorkspace,
) -> Result<PathBuf> {
    let sanitized = bookmark.replace('/', "-");
    let name = hooks::workspace_name_pattern(ctx, &config.workspace_path, repo_name)
        .map(|pattern| pattern.replace("{{ bookmark }}", &sanitized))
        .unwrap_or(sanitized);
    let leaf = Path::new(&name)
        .file_name()
        .with_context(|| format!("no workspace name can be made from bookmark '{bookmark}'"))?;
    let path = ensure_real_dirs(workspace, &NESTED_DIR.map(OsStr::new))?.join(leaf);
    validate_resolved_path(&path, ctx.root(), None)?;
    Ok(path)
}

/// Make the directory that holds `workspace`'s nested workspaces, with an ignore
/// file that hides them from version control.
///
/// That file is separate from the one in `.ji`, which the user may have changed.
/// It is ji's if it holds nothing but ji's rule, more than once if two processes
/// both completed it. Any other content is the user's, and refused.
fn prepare_nested_dir(ctx: &RepoContext, workspace: &AssessedWorkspace) -> Result<()> {
    let ignore = OsStr::new(IGNORE_FILE);
    let target = JiDir::Workspace(ctx, workspace);
    let dir = StateDir::open(&target)?.subdir(OsStr::new(NESTED_DIR[1]))?;
    if dir.create_new(ignore, IGNORE_ALL)? {
        return Ok(());
    }
    let mut found = dir.read(ignore)?;
    if found.as_ref().is_some_and(Vec::is_empty) {
        // Another process has not written it yet, or never will.
        dir.fill_if_empty(ignore, IGNORE_ALL)?;
        found = dir.read(ignore)?;
    }
    let ours = found.is_some_and(|bytes| {
        let lines = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        lines.split(|byte| *byte == b'\n').all(|line| line == b"/*")
    });
    anyhow::ensure!(
        ours,
        "{} must hold only the line `/*`, which hides nested workspaces from version control; \
         move it away, and ji will create its own",
        render_path(&dir.path().join(ignore))
    );
    Ok(())
}

/// Refuse unless `destination` is a nested workspace's path in `workspace` and
/// nothing on the way leads out of it.
///
/// jj creates the workspace by pathname, so a directory that was moved away and
/// replaced with a link would send the files elsewhere.
pub(crate) fn ensure_contained(workspace: &AssessedWorkspace, destination: &Path) -> Result<()> {
    let leaf = destination.file_name().unwrap_or_default();
    let [state, nested] = NESTED_DIR.map(OsStr::new);
    let expected = ensure_real_dirs(workspace, &[state, nested, leaf])?;
    anyhow::ensure!(
        destination == expected,
        "{} is not directly inside {}",
        render_path(destination),
        render_path(expected.parent().unwrap_or(&expected))
    );
    Ok(())
}

/// The path of `components` below `workspace`. Refuses unless each directory on
/// the way, the last included, is absent or a real one, not a symlink to one.
fn ensure_real_dirs(workspace: &AssessedWorkspace, components: &[&OsStr]) -> Result<PathBuf> {
    let mut path = workspace.identity().path().to_path_buf();
    for component in components {
        path.push(component);
        match std::fs::symlink_metadata(&path) {
            Ok(entry) if entry.is_dir() => {}
            Ok(entry) if entry.is_symlink() => anyhow::bail!(
                "{} is a symbolic link; replace it with a directory",
                render_path(&path)
            ),
            Ok(_) => anyhow::bail!("{} is not a directory", render_path(&path)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("failed to read {}", render_path(&path)));
            }
        }
    }
    Ok(path)
}

// ---------------------------------------------------------------------------
// Path safety
// ---------------------------------------------------------------------------

/// Normalize a path by resolving `.` and `..` components lexically.
///
/// - `Normal` components after `..` are popped (standard resolution).
/// - `..` past `RootDir` or `Prefix` is a no-op (matches OS behavior: `/..` = `/`).
/// - `..` with nothing to pop is preserved (relative paths).
fn normalize_path(path: &Path) -> PathBuf {
    let mut components: Vec<Component> = Vec::new();
    for component in path.components() {
        match component {
            Component::ParentDir => match components.last() {
                Some(Component::Normal(_)) => {
                    components.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {} // no-op
                _ => components.push(component),
            },
            Component::CurDir => {}
            c => components.push(c),
        }
    }
    components.iter().collect()
}

/// Compare two paths, handling symlinks when both exist.
fn paths_equivalent(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (a.canonicalize(), b.canonicalize()) {
        return ca == cb;
    }
    normalize_path(a) == normalize_path(b)
}

/// Validate a resolved workspace path before creation.
///
/// Pass `template` as `Some(raw_template)` when the path came from template
/// expansion (enforces `{{ bookmark }}`). Pass `None` when the user provided
/// an explicit path override (e.g. `--path`).
///
/// The existence check is for better error messages only; it is not what makes
/// creation safe:
///
/// - It looks at the requested spelling, while creation uses the frozen
///   destination `PlannedTarget::plan` resolves. The authoritative absence check
///   is `PlannedTarget::ensure_absent` (`src/commands/creation_target.rs`), on
///   the frozen path, immediately before `jj workspace add`.
/// - A proved absence is only advisory, since the authoritative guard runs
///   later. An indeterminate metadata error is still an error: a destination ji
///   cannot see is not one it has established is free.
pub(crate) fn validate_resolved_path(
    resolved: &Path,
    repo_root: &Path,
    template: Option<&str>,
) -> Result<()> {
    // 1. Missing {{ bookmark }} enforcement (template paths only).
    if let Some(t) = template
        && !t.contains("{{ bookmark }}")
    {
        anyhow::bail!(
            "workspace-path must contain {{{{ bookmark }}}} — \
             each workspace needs a unique path; use --path to override per invocation"
        );
    }

    // 2. Self-overwrite of default workspace.
    if paths_equivalent(resolved, repo_root) {
        anyhow::bail!(
            "workspace-path resolves to the default workspace root ({}) — \
             the template must produce a different path",
            repo_root.display()
        );
    }

    // 3. Path already exists, or cannot be established not to.
    match std::fs::symlink_metadata(resolved) {
        Ok(_) => {
            return Err(input_refusal(
                CreateInput::Destination,
                anyhow::anyhow!("workspace path already exists: {}", resolved.display()),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "could not determine whether the workspace path {} is free",
                    resolved.display()
                )
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    struct RefusalFixture {
        env: ji_test_support::TestEnv,
        ctx: RepoContext,
        source: PathBuf,
        other: PathBuf,
        revision: String,
    }

    fn refusal_fixture() -> RefusalFixture {
        use std::fs;
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        let other = env.path().join("other");
        for path in [&root, &other] {
            fs::create_dir_all(path).unwrap();
            env.jj(path, &["git", "init", "--no-colocate"]);
            env.jj(path, &["describe", "--message", "base"]);
        }
        let source = env.path().join("source");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "source",
                source.to_str().unwrap(),
            ],
        );
        fs::write(source.join("work"), b"source work\n").unwrap();
        env.jj(&source, &["describe", "--message", "source work"]);
        let revision = env.jj(
            &source,
            &[
                "log",
                "--no-graph",
                "--revisions",
                "@",
                "--template",
                "change_id",
            ],
        );
        let ctx = RepoContext::anchor_between_with_env(
            &source,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        RefusalFixture {
            env,
            ctx,
            source,
            other,
            revision,
        }
    }

    #[test]
    fn failure_to_retake_the_repo_lock_keeps_everything() {
        use crate::approvals::{Approvals, Gate, gate};

        let fixture = refusal_fixture();
        let mut config = config::Config::default();
        config.pre_start.insert("fail".into(), "false".into());
        let mut approved = Approvals::default();
        approved.approve("repo", ["false".to_string()]);
        let Gate::Approved(hooks) = gate(&config, "repo", &approved) else {
            panic!("hook approved")
        };
        let destination = fixture.env.path().join("kid");
        let params = CreateParams {
            ctx: &fixture.ctx,
            config: &config,
            repo_name: "repo",
            bookmark: "feat",
            revision: "@",
            entry_ws_root: &fixture.source,
            source_ws_root: &fixture.source,
            ws_path: &destination,
            msg: "",
            hooks: &hooks,
            quiet: false,
            source_expect: None,
            contained_in: None,
        };
        let lock = RepoLock::acquire(params.ctx, false).unwrap();
        let prepared = prepare(&params, lock).unwrap();
        super::super::repo_lock::TRY_ERROR.set(Some(rustix::io::Errno::IO));
        let error = run(&params, prepared, || {}).unwrap_err();
        let text = format!("{error:#}");
        assert!(destination.join("work").is_file(), "{text}");
        let read = |rev: &str, template: &str| {
            fixture.env.jj(
                fixture.ctx.root(),
                &[
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "--revision",
                    rev,
                    "--template",
                    template,
                ],
            )
        };
        assert_eq!(read("kid@", "change_id"), read("feat", "change_id"));
        assert_eq!(
            read("source@", "description.first_line()"),
            "(ji::step-forward)"
        );
        for detail in [
            "pre-start/fail failed",
            "locking the repository",
            "registration",
            "kid",
            "bookmark 'feat'",
            destination.to_str().unwrap(),
            &read("source@", "change_id"),
        ] {
            assert!(text.contains(detail), "missing {detail}: {text}");
        }
    }

    fn creation_op_log(fixture: &RefusalFixture) -> String {
        fixture.env.jj(
            &fixture.other,
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "--template",
                "id",
            ],
        )
    }

    fn refuse_creation_at(
        fixture: &mut RefusalFixture,
        proof: usize,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<usize>>> {
        let fired = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = fired.clone();
        let pointer = fixture.source.join(".jj/repo");
        let replacement = fixture.other.join(".jj/repo");
        fixture.ctx.set_phase_hook(move |n| {
            if n == proof {
                std::fs::remove_file(&pointer).unwrap();
                std::os::unix::fs::symlink(&replacement, &pointer).unwrap();
                record.lock().unwrap().push(n);
            }
        });
        fired
    }

    fn run_refused_creation(
        fixture: &RefusalFixture,
        destination: &Path,
        quiet: bool,
    ) -> anyhow::Error {
        let config = config::Config {
            ji_author: None,
            ..config::Config::default()
        };
        let hooks = ApprovedHookPlan::default();
        create(&CreateParams {
            ctx: &fixture.ctx,
            config: &config,
            repo_name: "repo",
            bookmark: "feat",
            // Classification consumes this revision, not the source handle's head.
            revision: &fixture.revision,
            entry_ws_root: &fixture.source,
            source_ws_root: &fixture.source,
            ws_path: destination,
            msg: "new workspace",
            hooks: &hooks,
            quiet,
            source_expect: None,
            contained_in: None,
        })
        .expect_err("creation must refuse the repointed source")
    }

    fn assert_creation_guard(error: &anyhow::Error, fixture: &RefusalFixture) {
        assert!(
            crate::workspace_link::is_identity_refusal(error),
            "{error:#}"
        );
        let text = format!("{error:#}");
        assert!(
            text.starts_with(&format!(
                "workspace source at {} is no longer usable as a workspace of this repository: ",
                crate::approvals::render_path(&fixture.source)
            )),
            "{text}"
        );
        assert!(text.contains("belongs to a different repository"), "{text}");
    }

    /// `assess_involved` for the fixture's source, with `expect` as the
    /// creation's source expectation.
    fn assess_with(
        fixture: &RefusalFixture,
        expect: Option<&SourceExpectation>,
    ) -> Result<(Vec<AssessedWorkspace>, AssessedWorkspace, AssessedWorkspace)> {
        let config = config::Config::default();
        let hooks = ApprovedHookPlan::default();
        assess_involved(&CreateParams {
            ctx: &fixture.ctx,
            config: &config,
            repo_name: "repo",
            bookmark: "feat",
            revision: &fixture.revision,
            entry_ws_root: fixture.ctx.root(),
            source_ws_root: &fixture.source,
            ws_path: &fixture.env.path().join("new"),
            msg: "",
            hooks: &hooks,
            quiet: true,
            source_expect: expect,
            contained_in: None,
        })
    }

    fn source_expectation(fixture: &RefusalFixture) -> SourceExpectation {
        SourceExpectation::capture("source", &fixture.source, &fixture.revision)
            .expect("the fixture's source can be captured")
    }

    fn prepare_with(
        fixture: &RefusalFixture,
        expect: Option<&SourceExpectation>,
    ) -> Result<Prepared> {
        let config = config::Config::default();
        let hooks = ApprovedHookPlan::default();
        let lock = RepoLock::acquire(&fixture.ctx, true)?;
        prepare(
            &CreateParams {
                ctx: &fixture.ctx,
                config: &config,
                repo_name: "repo",
                bookmark: "feat",
                revision: &fixture.revision,
                entry_ws_root: fixture.ctx.root(),
                source_ws_root: &fixture.source,
                ws_path: &fixture.env.path().join("new"),
                msg: "",
                hooks: &hooks,
                quiet: true,
                source_expect: expect,
                contained_in: None,
            },
            lock,
        )
    }

    /// Both surfaces refuse stale workspaces before creating anything.
    #[test]
    fn a_stale_involved_workspace_refuses_with_or_without_an_expectation() {
        let fixture = refusal_fixture();
        let expect = source_expectation(&fixture);
        // Rewrite `default@` from the source workspace: the entry is stale.
        fixture.env.jj(
            &fixture.source,
            &["restore", "--from", "source@", "--into", "default@"],
        );
        let Err(error) = prepare_with(&fixture, Some(&expect)) else {
            panic!("a stale entry must refuse under an expectation");
        };
        let stale = error
            .downcast_ref::<super::super::StaleInvolvedWorkspace>()
            .unwrap_or_else(|| panic!("typed, not: {error:#}"));
        assert!(
            stale.to_string().contains("workspace default at"),
            "{stale}"
        );

        let Err(error) = prepare_with(&fixture, None) else {
            panic!("a stale entry must refuse on the CLI");
        };
        let stale = error
            .downcast_ref::<super::super::StaleInvolvedWorkspace>()
            .unwrap();
        assert!(stale.to_string().contains("jj workspace update-stale"));
        assert!(
            stale
                .to_string()
                .contains(&fixture.ctx.root().display().to_string())
        );
    }

    /// The backstop's classification reads the failed snapshot's own error:
    /// the call log ends with that snapshot, with no probe after it.
    #[test]
    fn a_stale_involved_refusal_runs_nothing_after_its_failed_snapshot() {
        let mut fixture = refusal_fixture();
        let expect = source_expectation(&fixture);
        let recorder = fixture.env.jj_recorder();
        let root = fixture.ctx.root().to_path_buf();
        fixture.ctx = RepoContext::anchor_between_with_env(
            &fixture.source,
            &root,
            jujutsu::JjEnv::exact(
                recorder.env_map().clone(),
                fixture.env.tmp_dir().to_path_buf(),
            ),
        )
        .unwrap();
        fixture.env.jj(
            &fixture.source,
            &["restore", "--from", "source@", "--into", "default@"],
        );
        let Err(error) = prepare_with(&fixture, Some(&expect)) else {
            panic!("a stale entry must refuse under an expectation");
        };
        assert!(
            error
                .downcast_ref::<super::super::StaleInvolvedWorkspace>()
                .is_some(),
            "{error:#}"
        );
        let calls = recorder.calls();
        let last = calls.last().expect("calls were made");
        assert!(
            last.windows(2).any(|w| w == ["util", "snapshot"]),
            "the failed snapshot is the last command: {calls:#?}"
        );
        assert!(
            !calls.iter().any(|c| c.iter().any(|a| a == "status")),
            "no live probe: {calls:#?}"
        );
    }

    #[test]
    fn a_source_that_still_matches_its_expectation_is_involved() {
        let fixture = refusal_fixture();
        let expect = source_expectation(&fixture);
        let (_, _, source) = assess_with(&fixture, Some(&expect)).expect("nothing changed");
        assert_eq!(source.root(), fixture.source);
    }

    #[test]
    fn a_source_no_longer_registered_is_refused() {
        let fixture = refusal_fixture();
        let expect = source_expectation(&fixture);
        fixture
            .env
            .jj(fixture.ctx.root(), &["workspace", "forget", "source"]);

        let error = assess_with(&fixture, Some(&expect)).expect_err("forgotten");
        let text = format!("{error:#}");
        assert!(
            text.contains("source") && text.contains("no longer registered"),
            "{text}"
        );
        assert!(
            assess_with(&fixture, None).is_ok(),
            "without an expectation the directory alone is judged, as on the CLI"
        );
    }

    /// Forgotten and re-added at the same root: same name, same root inode,
    /// but a new `.jj`, so the expectation's admin identity no longer holds.
    #[test]
    fn a_source_forgotten_and_re_added_at_the_same_root_is_refused() {
        let fixture = refusal_fixture();
        let expect = source_expectation(&fixture);
        let root = fixture.ctx.root().to_path_buf();
        fixture.env.jj(&root, &["workspace", "forget", "source"]);
        for entry in std::fs::read_dir(&fixture.source).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                std::fs::remove_dir_all(&path).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
        }
        fixture.env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--name",
                "source",
                "--revision",
                &fixture.revision,
                fixture.source.to_str().unwrap(),
            ],
        );

        let error = assess_with(&fixture, Some(&expect)).expect_err("re-added");
        let text = format!("{error:#}");
        assert!(text.contains("re-added"), "{text}");
    }

    /// The expectation names the source; a root that is some other
    /// workspace's must not execute under it.
    #[test]
    fn a_source_root_other_than_the_expected_one_is_refused() {
        let fixture = refusal_fixture();
        let expect = source_expectation(&fixture);
        let config = config::Config::default();
        let hooks = ApprovedHookPlan::default();
        let error = assess_involved(&CreateParams {
            ctx: &fixture.ctx,
            config: &config,
            repo_name: "repo",
            bookmark: "feat",
            revision: &fixture.revision,
            entry_ws_root: fixture.ctx.root(),
            source_ws_root: fixture.ctx.root(),
            ws_path: &fixture.env.path().join("new"),
            msg: "",
            hooks: &hooks,
            quiet: true,
            source_expect: Some(&expect),
            contained_in: None,
        })
        .expect_err("the root is the entry, not the expected source");
        let text = format!("{error:#}");
        assert!(text.contains("not the source workspace"), "{text}");
    }

    #[test]
    fn a_source_whose_working_copy_change_moved_is_refused() {
        let fixture = refusal_fixture();
        let expect = source_expectation(&fixture);
        fixture.env.jj(&fixture.source, &["new"]);

        let error = assess_with(&fixture, Some(&expect)).expect_err("moved");
        let text = format!("{error:#}");
        assert!(text.contains("working-copy change"), "{text}");
    }

    /// Renamed in place: the root and `.jj` are the same, the registration
    /// the expectation names is gone.
    #[test]
    fn a_source_whose_name_changed_is_refused() {
        let fixture = refusal_fixture();
        let expect = source_expectation(&fixture);
        fixture
            .env
            .jj(&fixture.source, &["workspace", "rename", "renamed"]);

        let error = assess_with(&fixture, Some(&expect)).expect_err("renamed");
        let text = format!("{error:#}");
        assert!(text.contains("no longer registered"), "{text}");
    }

    /// A registry that cannot be read is a refusal, never "unchanged".
    #[test]
    fn a_registry_that_cannot_be_read_is_refused() {
        let fixture = refusal_fixture();
        let expect = source_expectation(&fixture);
        let heads = fixture.ctx.root().join(".jj/repo/op_heads/heads");
        std::fs::write(heads.join("0".repeat(128)), b"").unwrap();
        std::fs::write(heads.join("1".repeat(128)), b"").unwrap();

        let error = assess_with(&fixture, Some(&expect)).expect_err("unreadable");
        let text = format!("{error:#}");
        assert!(
            text.contains("could not re-read the workspace registry"),
            "{text}"
        );
    }

    /// The TUI passes `default` as the entry and the selected workspace as the
    /// source: a typed `@` is `default`'s commit, whichever source is stepped.
    #[test]
    fn the_tui_route_evaluates_a_typed_at_sign_in_default() {
        let fixture = refusal_fixture();
        let root = fixture.ctx.root().to_path_buf();
        std::fs::write(root.join("default"), b"default work\n").unwrap();
        fixture
            .env
            .jj(&root, &["describe", "--message", "default work"]);
        let change = |revset: &str| {
            fixture.env.jj(
                &root,
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    revset,
                    "--template",
                    "change_id",
                ],
            )
        };
        let default = change("default@");
        assert_ne!(default, fixture.revision);
        let config = config::Config {
            ji_author: None,
            ..config::Config::default()
        };
        let hooks = ApprovedHookPlan::default();
        create(&CreateParams {
            ctx: &fixture.ctx,
            config: &config,
            repo_name: "repo",
            bookmark: "feat",
            revision: "@",
            entry_ws_root: fixture.ctx.root(),
            source_ws_root: &fixture.source,
            ws_path: &fixture.env.path().join("feat"),
            msg: "new workspace",
            hooks: &hooks,
            quiet: true,
            source_expect: None,
            contained_in: None,
        })
        .expect("the workspace is created");
        assert_eq!(change("feat@-"), default);
    }

    #[test]
    fn a_leaf_filled_before_the_add_is_retained() {
        let mut fixture = refusal_fixture();
        let destination = fixture.env.path().join("feat");
        let path = destination.clone();
        fixture.ctx.set_phase_hook(move |n| {
            if n == 22 {
                assert!(path.is_dir(), "ji must already own an empty leaf");
                std::fs::write(path.join("keep"), b"concurrent work").unwrap();
            }
        });
        let error = run_refused_creation(&fixture, &destination, false);
        let text = format!("{error:#}");
        assert!(
            text.contains("Destination path exists and is not an empty directory"),
            "{text}"
        );
        assert!(
            text.contains("destination:") && text.contains("remains"),
            "{text}"
        );
        assert_eq!(
            std::fs::read(destination.join("keep")).unwrap(),
            b"concurrent work"
        );
    }

    #[test]
    fn a_leaf_replaced_before_the_add_is_refused() {
        let mut fixture = refusal_fixture();
        let destination = fixture.env.path().join("feat");
        let path = destination.clone();
        let saved = fixture.env.path().join("saved-leaf");
        fixture.ctx.set_phase_hook(move |n| {
            if n == 22 {
                std::fs::rename(&path, &saved).expect("ji must have created the leaf");
                std::fs::create_dir(&path).unwrap();
            }
        });
        let error = run_refused_creation(&fixture, &destination, false);
        let text = format!("{error:#}");
        assert!(text.contains("destination identity continuity"), "{text}");
        assert!(
            text.contains("no longer the one this creation made"),
            "{text}"
        );
        assert!(destination.is_dir());
        assert!(!destination.join(".jj").exists());
    }

    #[test]
    fn a_destination_replaced_after_the_add_is_refused() {
        let mut fixture = refusal_fixture();
        fixture
            .env
            .jj(fixture.ctx.root(), &["git", "colocation", "enable"]);
        let replacement = fixture.env.path().join("replacement");
        fixture.env.jj(
            fixture.ctx.root(),
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                replacement.to_str().unwrap(),
            ],
        );
        let link = std::fs::read_to_string(replacement.join(".git")).unwrap();
        let metadata = replacement
            .join(link.trim_end().strip_prefix("gitdir: ").unwrap())
            .canonicalize()
            .unwrap();
        let destination = fixture.env.path().join("feat");
        let path = destination.clone();
        let saved = fixture.env.path().join("saved-feat");
        fixture.ctx.set_phase_hook(move |n| {
            // 28 assesses the destination after the add (see the CLI test).
            if n == 28 {
                std::fs::rename(&path, &saved).unwrap();
                std::fs::rename(&replacement, &path).unwrap();
            }
        });
        let error = run_refused_creation(&fixture, &destination, false);
        let report = error.downcast_ref::<CreateFailureReport>().unwrap();
        let text = format!("{error:#}");
        assert!(
            format!("{:#}", report.trigger()).contains("destination identity continuity"),
            "{text}"
        );
        assert!(
            text.contains("no longer the one this creation made"),
            "{text}"
        );
        assert!(
            report
                .unwind()
                .steps
                .iter()
                .any(|step| step.name == "registration"
                    && matches!(step.outcome, create_unwind::StepOutcome::Failed(_))),
            "{text}"
        );
        // A continuity refusal precedes registration capture and bookmark creation.
        assert!(
            text.contains("registration evidence was never captured"),
            "{text}"
        );
        assert!(
            text.contains("bookmark: skipped: ji created none"),
            "{text}"
        );
        assert!(
            destination.join(".git").is_file(),
            "no forget may unlink the replacement"
        );
        assert!(
            metadata.is_dir(),
            "no forget may prune the replacement's metadata"
        );
        let names = fixture.env.jj(
            fixture.ctx.root(),
            &[
                "--ignore-working-copy",
                "workspace",
                "list",
                "--template",
                "name ++ \"\\n\"",
            ],
        );
        assert!(
            names.lines().any(|name| name == "feat"),
            "no forget was dispatched: {names}"
        );
    }

    #[test]
    fn creation_refusal_before_add_unwinds_parents_on_both_surfaces() {
        for quiet in [false, true] {
            let mut fixture = refusal_fixture();
            let destination = fixture.env.path().join("parents/nested/feat");
            // 0 repository lock; 1–2 assess entry/source; 3–8 preflight registry, Git directory,
            // id-named refs, bookmark, tracked remotes, shared name;
            // 9–10 source check/snapshot; 11–12 capture check/file listing;
            // 13–14 captured file stat/open; 15 pre-add check refuses;
            // 16 unwind registry read; 17 metadata restore recheck refuses.
            let fired = refuse_creation_at(&mut fixture, 15);
            let error = run_refused_creation(&fixture, &destination, quiet);
            let report = error
                .downcast_ref::<CreateFailureReport>()
                .expect("must unwind");
            assert_creation_guard(report.trigger(), &fixture);
            assert!(
                report
                    .unwind()
                    .steps
                    .iter()
                    .any(|step| step.name == "parents"
                        && step.outcome == create_unwind::StepOutcome::Done("removed 2".into())),
                "{report}"
            );
            assert!(!destination.parent().unwrap().exists());
            assert!(!fixture.env.path().join("parents").exists());
            assert_eq!(*fired.lock().unwrap(), vec![15]);
            assert_eq!(fixture.ctx.proofs_taken(), 18);
        }
    }

    #[test]
    fn creation_refusal_after_add_cli_unwinds_without_touching_repointed_source() {
        let mut fixture = refusal_fixture();
        let destination = fixture.env.path().join("feat");
        let other_before = creation_op_log(&fixture);
        // 0–15 as above, with the pre-add check passing; 16 resolves the
        // user's revision; 17–19 classify and resolve the nontrivial branch;
        // 20–21 snapshot and capture source commit, 22–24 read the undo
        // head, 25–26 step and read back, 27 add, 28 assess destination,
        // 29 registry, 30–32 read the op-head marker, 33 refuses.
        // Unwind: 34–36 read op heads, 37 verify registry, 38–40 re-read op
        // heads, 41 read registry, 42 forget builder, 43 fresh root lookup,
        // 44–46 locate the repository and its Git directory, then read the
        // registry, before the destination's recursive delete, 47 verify
        // source ownership, 48 commit read refuses, and 49 metadata restore
        // refuses.
        let fired = refuse_creation_at(&mut fixture, 33);
        let error = run_refused_creation(&fixture, &destination, false);
        let report = error
            .downcast_ref::<CreateFailureReport>()
            .expect("CLI must unwind");
        assert_creation_guard(report.trigger(), &fixture);
        let steps = &report.unwind().steps;
        for name in ["registration", "destination"] {
            assert!(
                steps.iter().any(|step| step.name == name
                    && matches!(step.outcome, create_unwind::StepOutcome::Done(_))),
                "{report}"
            );
        }
        assert!(
            steps.iter().any(|step| step.name == "source"
                && matches!(
                    &step.outcome, create_unwind::StepOutcome::Failed(message)
                        if message.contains("workspace source at ")
                            && message.contains("belongs to a different repository")
                )),
            "{report}"
        );
        assert!(!destination.exists());
        let names = fixture.env.jj(
            fixture.ctx.root(),
            &[
                "--ignore-working-copy",
                "workspace",
                "list",
                "--template",
                "name ++ \"\\n\"",
            ],
        );
        assert!(!names.lines().any(|name| name == "feat"));
        assert_eq!(*fired.lock().unwrap(), vec![33]);
        // The unwind dispatched forget; its finalizer also proves the anchor
        // before asking jj whether it is colocated (this fixture is not).
        assert_eq!(fixture.ctx.proofs_taken(), 51);
        assert_eq!(creation_op_log(&fixture), other_before);
    }

    #[test]
    fn creation_refusal_after_add_tui_keeps_workspace_and_stops() {
        for colocated in [false, true] {
            let mut fixture = refusal_fixture();
            if colocated {
                fixture
                    .env
                    .jj(fixture.ctx.root(), &["git", "colocation", "enable"]);
            }
            let recorder = fixture.env.jj_recorder();
            fixture.ctx = RepoContext::anchor_between_with_env(
                &fixture.source,
                fixture.ctx.root(),
                jujutsu::JjEnv::exact(
                    recorder.env_map().clone(),
                    fixture.env.tmp_dir().to_path_buf(),
                ),
            )
            .unwrap();
            fixture.env.jj(
                &fixture.source,
                &["--ignore-working-copy", "bookmark", "create", "pending"],
            );
            let destination = fixture.env.path().join("feat");
            let other_before = creation_op_log(&fixture);
            // Same 0–33 sequence as the CLI test; no unwind or restore follows.
            let fired = refuse_creation_at(&mut fixture, 33);
            let error = run_refused_creation(&fixture, &destination, true);
            assert!(
                error.downcast_ref::<CreateFailureReport>().is_none(),
                "{error:#}"
            );
            assert_creation_guard(&error, &fixture);
            assert!(destination.is_dir());
            assert_eq!(
                recorder.calls_with(&["git", "export"]),
                Vec::<Vec<String>>::new()
            );
            if colocated {
                let git = fixture
                    .env
                    .audited_utility(
                        Path::new("/usr/bin/git"),
                        fixture.ctx.root(),
                        &["show-ref", "--verify", "refs/heads/pending"],
                    )
                    .output()
                    .unwrap();
                assert!(git.status.success(), "workspace add exports pending refs");
            }
            let names = fixture.env.jj(
                fixture.ctx.root(),
                &[
                    "--ignore-working-copy",
                    "workspace",
                    "list",
                    "--template",
                    "name ++ \"\\n\"",
                ],
            );
            assert!(names.lines().any(|name| name == "feat"));
            assert_eq!(*fired.lock().unwrap(), vec![33]);
            assert_eq!(fixture.ctx.proofs_taken(), 34);
            assert_eq!(creation_op_log(&fixture), other_before);
        }
    }

    #[test]
    fn an_indeterminate_destination_is_not_a_free_one() {
        // A metadata error must not read as "absent". `ELOOP` from a
        // self-referencing symlink makes the error deterministic, unlike
        // permission bits.
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_root).unwrap();

        // A positive control first, so the refusal below cannot be an artifact
        // of an unusable fixture.
        let free = tmp.path().join("ws");
        validate_resolved_path(&free, &repo_root, None).expect("an absent path is free");

        let looping = tmp.path().join("loop");
        std::os::unix::fs::symlink(&looping, &looping).unwrap();
        let err = format!(
            "{:#}",
            validate_resolved_path(&looping.join("ws"), &repo_root, None).unwrap_err()
        );
        assert!(
            err.contains("could not determine"),
            "an indeterminate answer must abort rather than read as a clear path: {err}"
        );
    }

    /// `resolve_workspace_path` only reads `ctx.root()`, expands a template and
    /// joins, so the unguarded test context suffices: it supplies the root and
    /// fails every guarded call, of which this path makes none.
    fn ctx_for(root: &Path) -> RepoContext {
        RepoContext::for_test(root.to_path_buf())
    }

    // -- normalize_path --

    #[test]
    fn normalize_resolves_parent() {
        assert_eq!(
            normalize_path(Path::new("/a/b/../c")),
            PathBuf::from("/a/c")
        );
    }

    #[test]
    fn normalize_resolves_curdir() {
        assert_eq!(
            normalize_path(Path::new("/a/b/./c")),
            PathBuf::from("/a/b/c")
        );
    }

    #[test]
    fn normalize_noop_clean_path() {
        assert_eq!(normalize_path(Path::new("/a/b/c")), PathBuf::from("/a/b/c"));
    }

    #[test]
    fn normalize_relative_underflow_preserves_dotdot() {
        assert_eq!(
            normalize_path(Path::new("a/../../b")),
            PathBuf::from("../b")
        );
    }

    #[test]
    fn normalize_absolute_underflow_noop_past_root() {
        // /a/../../b -> pop a, then .. at root is no-op -> /b
        assert_eq!(normalize_path(Path::new("/a/../../b")), PathBuf::from("/b"));
    }

    #[test]
    fn normalize_root_dotdot_noop() {
        assert_eq!(normalize_path(Path::new("/../b")), PathBuf::from("/b"));
    }

    // -- resolve_nested_path --

    #[test]
    fn nested_leaf_follows_the_template() {
        let fixture = refusal_fixture();
        let workspace = fixture
            .ctx
            .assess_workspace("source", WorkspaceRoot::Resolved(&fixture.source))
            .unwrap()
            .unwrap();
        let resolve = |template: &str, bookmark: &str| {
            let config = config::Config {
                workspace_path: template.to_string(),
                ..config::Config::default()
            };
            resolve_nested_path(&fixture.ctx, &config, "repo", bookmark, &workspace)
        };
        let nested = fixture
            .source
            .canonicalize()
            .unwrap()
            .join(".ji/workspaces");
        for (template, bookmark, leaf) in [
            ("../{{ repo }}.{{ bookmark }}", "feat", "repo.feat"),
            ("{{ home }}/w/{{ repo }}/{{ bookmark }}", "a/b", "a-b"),
            ("../{{ bookmark }}/ws", "a/b", "a-b"),
            ("../{{ bookmark }}/", "feat", "feat"),
            ("../prefix-{{ bookmark }}/", "feat", "prefix-feat"),
        ] {
            assert_eq!(
                resolve(template, bookmark).unwrap(),
                nested.join(leaf),
                "{template} for {bookmark}"
            );
        }
        let error = resolve("../{{ bookmark }}", "..").unwrap_err();
        assert!(error.to_string().contains("no workspace name"), "{error:#}");
        assert!(!fixture.source.join(".ji").exists(), "nothing is written");
    }

    /// jj's checkout can take long enough for the directory to be moved.
    #[test]
    fn a_nested_directory_moved_out_during_the_add_is_refused() {
        let mut fixture = refusal_fixture();
        let nested = fixture.source.join(".ji/workspaces");
        // As deep as the original, so the relative link to the repository still works.
        let (inside, outside) = (nested.clone(), fixture.env.path().join("a/b/outside"));
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        // The first proof that finds a filled workspace comes right after the add.
        fixture.ctx.set_phase_hook(move |_| {
            if inside.join("feat/.jj").exists() && !outside.exists() {
                std::fs::rename(&inside, &outside).unwrap();
                std::os::unix::fs::symlink(&outside, &inside).unwrap();
            }
        });
        let workspace = fixture
            .ctx
            .assess_workspace("source", WorkspaceRoot::Resolved(&fixture.source))
            .unwrap()
            .unwrap();
        let config = config::Config::default();
        let hooks = ApprovedHookPlan::default();
        let error = create(&CreateParams {
            ctx: &fixture.ctx,
            config: &config,
            repo_name: "repo",
            bookmark: "feat",
            revision: "@",
            entry_ws_root: &fixture.source,
            source_ws_root: &fixture.source,
            ws_path: &nested.join("feat"),
            msg: "",
            hooks: &hooks,
            quiet: false,
            source_expect: None,
            contained_in: Some(&workspace),
        })
        .expect_err("the workspace is outside its parent");

        let report = error
            .downcast_ref::<CreateFailureReport>()
            .expect("the creation is undone");
        assert!(
            report.trigger().to_string().contains("is a symbolic link"),
            "{report}"
        );
        assert!(
            report
                .unwind()
                .steps
                .iter()
                .any(|step| step.name == "source"
                    && matches!(step.outcome, create_unwind::StepOutcome::Done(_))),
            "{report}"
        );
    }

    // -- validate_resolved_path --

    #[test]
    fn rejects_self_overwrite_via_dotdot() {
        let repo = PathBuf::from("/a/b/repo");
        let resolved = repo.join("../repo");
        // Pass None for template to isolate the self-overwrite check.
        let err = validate_resolved_path(&resolved, &repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("default workspace root"), "got: {err}");
    }

    #[test]
    fn rejects_self_overwrite_via_dot() {
        let repo = PathBuf::from("/a/b/repo");
        let resolved = repo.join(".");
        let err = validate_resolved_path(&resolved, &repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("default workspace root"), "got: {err}");
    }

    #[test]
    fn rejects_existing_path() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let existing = dir.path().join("existing");
        std::fs::create_dir_all(&existing).unwrap();
        let err = validate_resolved_path(&existing, &repo, Some("../{{ bookmark }}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("already exists"), "got: {err}");
    }

    #[test]
    fn rejects_missing_bookmark_from_template() {
        let repo = PathBuf::from("/a/b/repo");
        let resolved = PathBuf::from("/somewhere/else");
        let err = validate_resolved_path(&resolved, &repo, Some("../{{ repo }}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("{{ bookmark }}"), "got: {err}");
    }

    #[test]
    fn accepts_missing_bookmark_when_override() {
        let repo = PathBuf::from("/a/b/repo");
        let resolved = PathBuf::from("/somewhere/unique");
        assert!(validate_resolved_path(&resolved, &repo, None).is_ok());
    }

    #[test]
    fn accepts_valid_path() {
        let repo = PathBuf::from("/a/b/repo");
        let resolved = PathBuf::from("/a/b/repo.feature");
        assert!(
            validate_resolved_path(&resolved, &repo, Some("../{{ repo }}.{{ bookmark }}")).is_ok()
        );
    }

    #[test]
    fn relative_path_override_resolves_against_the_repo_root() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let cfg = config::Config::default();

        let resolved =
            resolve_workspace_path(&ctx_for(&repo), &cfg, "repo", "feat", Some("../repo.feat"))
                .unwrap();

        // The TUI joins the same string to the repo root; the CLI used to join
        // it to the current directory instead, so the two disagreed.
        assert_eq!(resolved, repo.join("../repo.feat"));
        assert_ne!(
            resolved,
            std::env::current_dir().unwrap().join("../repo.feat"),
            "cwd must not be involved"
        );
    }

    #[test]
    fn absolute_path_override_is_used_as_given() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let target = dir.path().join("elsewhere");
        let cfg = config::Config::default();

        let resolved = resolve_workspace_path(
            &ctx_for(&repo),
            &cfg,
            "repo",
            "feat",
            Some(&target.to_string_lossy()),
        )
        .unwrap();
        assert_eq!(resolved, target);
    }

    #[test]
    fn rejects_path_override_to_existing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        // --path override pointing to an existing directory
        let err = validate_resolved_path(dir.path(), &repo, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("already exists"), "got: {err}");
    }

    /// `create` from the fixture's source with `revision` and `bookmark`,
    /// expected to fail.
    fn failed_creation(
        fixture: &RefusalFixture,
        destination: &Path,
        revision: &str,
        bookmark: &str,
    ) -> anyhow::Error {
        let config = config::Config {
            ji_author: None,
            ..config::Config::default()
        };
        let hooks = ApprovedHookPlan::default();
        create(&CreateParams {
            ctx: &fixture.ctx,
            config: &config,
            repo_name: "repo",
            bookmark,
            revision,
            entry_ws_root: &fixture.source,
            source_ws_root: &fixture.source,
            ws_path: destination,
            msg: "new workspace",
            hooks: &hooks,
            quiet: true,
            source_expect: None,
            contained_in: None,
        })
        .expect_err("the creation must be refused")
    }

    #[test]
    fn each_input_refusal_keeps_its_message_and_chain() {
        // The confirm-time path check.
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let existing = dir.path().join("existing");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&existing).unwrap();
        let error =
            validate_resolved_path(&existing, &repo, Some("../{{ bookmark }}")).unwrap_err();
        assert_eq!(refused_input(&error), Some(CreateInput::Destination));
        assert_eq!(
            format!("{error:#}"),
            format!("workspace path already exists: {}", existing.display())
        );
        assert_eq!(error.chain().count(), 1);

        // The preflight's three.
        let fixture = refusal_fixture();
        let elsewhere = fixture.env.path().join("elsewhere");
        fixture.env.jj(
            fixture.ctx.root(),
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "taken",
                elsewhere.to_str().unwrap(),
            ],
        );
        let taken = failed_creation(
            &fixture,
            &fixture.env.path().join("taken"),
            &fixture.revision,
            "feat",
        );
        assert_eq!(refused_input(&taken), Some(CreateInput::Destination));
        assert_eq!(format!("{taken:#}"), "workspace 'taken' already exists");
        assert_eq!(taken.chain().count(), 1);

        let squatted = fixture.env.path().join("squatted");
        std::fs::create_dir_all(&squatted).unwrap();
        let path = failed_creation(&fixture, &squatted, &fixture.revision, "feat");
        assert_eq!(refused_input(&path), Some(CreateInput::Destination));
        assert_eq!(
            format!("{path:#}"),
            format!("workspace path already exists: {}", squatted.display())
        );

        let bookmark = failed_creation(
            &fixture,
            &fixture.env.path().join("fresh"),
            &fixture.revision,
            "a b",
        );
        assert_eq!(refused_input(&bookmark), Some(CreateInput::Bookmark));
        assert!(
            format!("{bookmark:#}").starts_with("bookmark name \"a b\" is not a name jj can parse"),
            "{bookmark:#}"
        );
        assert_eq!(bookmark.chain().count(), 1);

        fixture.env.jj(
            fixture.ctx.root(),
            &["bookmark", "create", "--revision", "@", "feat-x"],
        );
        let shaped = failed_creation(
            &fixture,
            &fixture.env.path().join("fresh"),
            &fixture.revision,
            &"k".repeat(32),
        );
        assert_eq!(refused_input(&shaped), Some(CreateInput::Bookmark));

        let shared = failed_creation(
            &fixture,
            &fixture.env.path().join("fresh"),
            &fixture.revision,
            "feat/x",
        );
        assert_eq!(refused_input(&shared), Some(CreateInput::Bookmark));
        assert_eq!(
            format!("{shared:#}"),
            "bookmark 'feat/x' would share the workspace name 'feat-x' with the existing \
             bookmark 'feat-x'; choose another name"
        );
    }

    /// Resolving the conflict would not free the name, so the refusal is the
    /// shared-name one. A conflicted bookmark of the requested name itself
    /// still says to resolve it.
    #[test]
    fn a_conflicted_bookmark_sharing_the_workspace_name_is_another_bookmark() {
        let fixture = refusal_fixture();
        let root = fixture.ctx.root();
        fixture
            .env
            .jj(root, &["bookmark", "create", "--revision", "@", "feat-x"]);
        let before = fixture.env.jj(
            root,
            &[
                "op",
                "log",
                "--no-graph",
                "--limit",
                "1",
                "--template",
                "id",
            ],
        );
        fixture.env.jj(
            root,
            &[
                "bookmark",
                "set",
                "--revision",
                &fixture.revision,
                "--allow-backwards",
                "feat-x",
            ],
        );
        fixture.env.jj(
            root,
            &[
                &format!("--at-operation={before}"),
                "bookmark",
                "delete",
                "feat-x",
            ],
        );
        fixture.env.jj(root, &["status"]);

        let destination = fixture.env.path().join("fresh");
        let shared = failed_creation(&fixture, &destination, &fixture.revision, "feat/x");
        assert_eq!(refused_input(&shared), Some(CreateInput::Bookmark));
        assert_eq!(
            format!("{shared:#}"),
            "bookmark 'feat/x' would share the workspace name 'feat-x' with the existing \
             bookmark 'feat-x'; choose another name"
        );
        let same = failed_creation(&fixture, &destination, &fixture.revision, "feat-x");
        assert!(
            format!("{same:#}").contains("bookmark 'feat-x' is conflicted; resolve it"),
            "{same:#}"
        );
    }

    #[test]
    fn refused_input_sees_through_context_and_a_failure_report() {
        let wrapped = anyhow::Error::from(CreateInputRefusal::new(
            CreateInput::Revision,
            anyhow::anyhow!("inner").context("middle"),
        ))
        .context("outer");
        assert_eq!(refused_input(&wrapped), Some(CreateInput::Revision));
        assert_eq!(format!("{wrapped:#}"), "outer: middle: inner");
        assert_eq!(
            wrapped.chain().map(ToString::to_string).collect::<Vec<_>>(),
            ["outer", "middle", "inner"]
        );

        // A refusal found while creating comes back inside the unwind's
        // report, which renders the trigger itself.
        let mut fixture = refusal_fixture();
        let destination = fixture.env.path().join("feat");
        let path = destination.clone();
        fixture.ctx.set_phase_hook(move |n| {
            if n == 22 {
                std::fs::write(path.join("keep"), b"concurrent work").unwrap();
            }
        });
        let error = failed_creation(&fixture, &destination, &fixture.revision, "feat");
        assert!(
            error
                .downcast_ref::<super::super::create_unwind::CreateFailureReport>()
                .is_some(),
            "{error:#}"
        );
        assert_eq!(
            refused_input(&error),
            Some(CreateInput::Destination),
            "{error:#}"
        );
    }

    #[test]
    fn template_store_and_identity_failures_are_not_input() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let free = dir.path().join("free");
        let template = validate_resolved_path(&free, &repo, Some("../fixed")).unwrap_err();
        assert_eq!(refused_input(&template), None, "{template:#}");
        let self_overwrite =
            validate_resolved_path(&repo, &repo, Some("{{ bookmark }}")).unwrap_err();
        assert_eq!(refused_input(&self_overwrite), None, "{self_overwrite:#}");

        // A valid revision whose creation fails for another reason.
        let mut fixture = refusal_fixture();
        let destination = fixture.env.path().join("feat");
        let path = destination.clone();
        let saved = fixture.env.path().join("saved-leaf");
        fixture.ctx.set_phase_hook(move |n| {
            if n == 22 {
                std::fs::rename(&path, &saved).expect("ji must have created the leaf");
                std::fs::create_dir(&path).unwrap();
            }
        });
        let identity = failed_creation(&fixture, &destination, &fixture.revision, "feat");
        assert_eq!(refused_input(&identity), None, "{identity:#}");
    }

    #[test]
    fn nonexistent_and_malformed_revisions_are_revision_input() {
        let fixture = refusal_fixture();
        for (i, revision) in ["no-such-revision", "abc(", "nosuchworkspace@"]
            .iter()
            .enumerate()
        {
            let destination = fixture.env.path().join(format!("rev{i}"));
            let error = failed_creation(&fixture, &destination, revision, "feat");
            assert_eq!(
                refused_input(&error),
                Some(CreateInput::Revision),
                "{revision}: {error:#}"
            );
            assert!(!destination.exists(), "{revision}: the leaf is unwound");
        }
    }

    #[test]
    fn count_mismatches_are_revision_input() {
        let fixture = refusal_fixture();
        for (i, revision) in ["none()", "all()"].iter().enumerate() {
            let destination = fixture.env.path().join(format!("count{i}"));
            let error = failed_creation(&fixture, &destination, revision, "feat");
            assert_eq!(
                refused_input(&error),
                Some(CreateInput::Revision),
                "{revision}: {error:#}"
            );
            assert!(
                format!("{error:#}").contains(&format!(
                    "revision {revision} must name exactly one revision"
                )),
                "{error:#}"
            );
        }
    }

    #[test]
    fn a_leaf_squatted_in_the_window_is_destination_input() {
        let mut fixture = refusal_fixture();
        let destination = fixture.env.path().join("feat");
        let path = destination.clone();
        fixture.ctx.set_phase_hook(move |n| {
            if n == 22 {
                std::fs::write(path.join("keep"), b"concurrent work").unwrap();
            }
        });
        let error = run_refused_creation(&fixture, &destination, false);
        assert_eq!(
            refused_input(&error),
            Some(CreateInput::Destination),
            "{error:#}"
        );
        assert!(
            format!("{error:#}").contains("Destination path exists and is not an empty directory"),
            "{error:#}"
        );
    }
}
