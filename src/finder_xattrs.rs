//! Finder-metadata fidelity across jj working-copy materializations.
//!
//! jj (like git) stores only blob content and file mode; extended attributes
//! are never versioned, and every materialization is a fresh inode (jj's
//! checkout path removes the old file and recreates it with `create_new`).
//! A macOS Finder alias is a regular file whose data fork is bookmark data
//! (see [`BOOKMARK_MAGIC`]) and whose alias-ness lives in a
//! `com.apple.FinderInfo` xattr (`alisMACS` + the kIsAlias Finder flag), so
//! any jj rewrite silently downgrades it to a plain document. Hard links are
//! likewise unrepresentable: a rewrite or fresh materialization always
//! produces an independent inode.
//!
//! [`XattrGuard`] captures Finder-relevant xattrs and hard-link identity
//! from on-disk workspaces before an operation that may materialize files,
//! then restores the xattrs and emits warnings afterwards. Restore applies
//! the merged capture to every workspace, so it also heals a previously
//! stripped copy of an alias in a workspace the operation didn't touch.
//! The capture allowlist is exactly `com.apple.FinderInfo` +
//! `com.apple.ResourceFork`; `com.apple.provenance` and
//! `com.apple.quarantine` are system-managed and must not be copied.
//!
//! Known limitations (by design):
//! - xattrs exist only on disk, so an alias present only in a revision no
//!   current checkout materializes has no oracle, so it is detected and warned
//!   about, not restored. `jj op restore`/undo flows are uncovered for the same reason.
//! - Conflict-materialized content matches neither restore rule (no exact
//!   hash, no bookmark magic), so a conflicted alias stays unrestored until
//!   the user resolves the conflict.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};

use crate::approvals::render_line;
use crate::jujutsu;
use crate::workspace_link::{AssessedWorkspace, RepoContext};

pub const FINDER_INFO_XATTR: &str = "com.apple.FinderInfo";
pub const RESOURCE_FORK_XATTR: &str = "com.apple.ResourceFork";

// 256 MiB leaves ample headroom for Finder and legacy resource metadata while
// bounding each best-effort capture's buffer. One extra byte detects overflow.
const MAX_RESOURCE_FORK_SIZE: usize = 256 * 1024 * 1024;
// Bound retained fork data across all paths and workspaces, while allowing
// several large legacy forks. Identical forks consume this budget only once.
const MAX_CAPTURE_RESOURCE_FORK_BYTES: usize = 1024 * 1024 * 1024;

// The separate Box lets the large payload be allocated fallibly before making
// the constant-size Arc. Arc<[u8]>::from(Vec<u8>) allocates its payload infallibly.
type SharedResourceFork = Arc<Box<[u8]>>;

/// First 16 bytes of macOS bookmark data (a Finder alias's data fork).
pub const BOOKMARK_MAGIC: &[u8; 16] = b"book\x00\x00\x00\x00mark\x00\x00\x00\x00";

/// Whether a `com.apple.FinderInfo` blob carries the kIsAlias Finder flag
/// (bit 15 of the big-endian finderFlags u16 at offset 8).
pub fn finder_info_marks_alias(info: &[u8]) -> bool {
    info.len() == 32 && info[8] & 0x80 != 0
}

/// Unguarded xattr access on a bare path, for tests only.
///
/// Production code goes through a [`FileTarget`] method, which proves the
/// directory is still this repository's workspace before each syscall. These
/// are `pub` rather than `#[cfg(test)]` because `tests/link_fidelity.rs` links
/// `ji` as an ordinary dependency and cannot see `#[cfg(test)]` items. Do not
/// call them from `src/`.
pub fn get_xattr(path: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    xattr::get(path, name).with_context(|| format!("reading xattr {name} on {}", path.display()))
}

/// Unguarded xattr write on a bare path, for tests only. See
/// [`get_xattr`]; production writes go through the descriptor `FileTarget::open`
/// returns, never a path.
pub fn set_xattr(path: &Path, name: &str, value: &[u8]) -> Result<()> {
    xattr::set(path, name, value)
        .with_context(|| format!("writing xattr {name} on {}", path.display()))
}

/// One workspace's pre-operation record of a Finder-metadata-bearing file.
struct Candidate {
    ws_name: String,
    finder_info: Option<Vec<u8>>,
    resource_fork: Option<SharedResourceFork>,
    content_hash: blake3::Hash,
    is_alias: bool,
}

/// Pre-operation hard-link identity of a tracked file (`st_nlink > 1`).
struct HardLink {
    dev: u64,
    ino: u64,
}

/// What one file showed that a pass could not fix.
///
/// Reported grouped, one warning per issue and workspace, by
/// [`RestoreReport::finish`]. These scale with the number of tracked files, so
/// one warning per file would bury everything else an operation reports.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum FileIssue {
    /// Capture skipped the file's resource fork. The finding's detail is the
    /// reason.
    ForkNotCaptured,
    /// The file's hard link was severed by a materialization.
    HardLinkBroken,
    /// Bookmark data left without the alias flag, with no captured copy
    /// observed without it.
    AliasFlagLost,
    /// Bookmark data left without the alias flag, where the copies captured in
    /// these workspaces were bookmark data without the flag as well: the flag
    /// was gone before the operation.
    AliasFlagAlreadyStripped(BTreeSet<String>),
    /// `preserve-finder-xattrs = false` withheld a restore.
    RestoreDisabled,
    /// A restore write failed. The finding's detail is the error.
    RestoreFailed,
}

impl FileIssue {
    /// The text after a path for one entry's detail, already rendered.
    fn suffix(&self, detail: Option<&str>) -> String {
        match (self, detail) {
            (Self::RestoreFailed, Some(error)) => format!(": {error}"),
            (_, Some(detail)) => format!(" ({detail})"),
            (_, None) => String::new(),
        }
    }

    /// The warning for a group holding exactly one entry: one line naming the
    /// workspace and the path.
    fn one(&self, ws: &str, rel: &str, detail: Option<&str>) -> String {
        let suffix = self.suffix(detail);
        match self {
            Self::ForkNotCaptured => format!(
                "resource fork not captured: {ws}:{rel}{suffix}; lost if jj rewrote the file"
            ),
            Self::HardLinkBroken => format!(
                "hard link broken: {ws}:{rel} is now an independent file (jj cannot represent hard \
                 links)"
            ),
            Self::AliasFlagLost => format!(
                "finder alias: {ws}:{rel} has bookmark data but no restorable Finder metadata \
                 (alias flag lost)"
            ),
            Self::AliasFlagAlreadyStripped(seen) => {
                let (copy, was) = if seen.len() == 1 {
                    ("copy", "was")
                } else {
                    ("copies", "were")
                };
                format!(
                    "finder alias: {ws}:{rel} has bookmark data but no alias flag; the {copy} in {} \
                     {was} already stripped, so there was none to restore (see docs/xattrs.md)",
                    render_names(seen)
                )
            }
            Self::RestoreDisabled => {
                format!("finder metadata not restored (preserve-finder-xattrs = false): {ws}:{rel}")
            }
            Self::RestoreFailed => format!("finder metadata restore failed: {ws}:{rel}{suffix}"),
        }
    }

    /// The first line of a group holding several entries; one line per entry
    /// follows it.
    fn header(&self, ws: &str, paths: usize) -> String {
        let files = if paths == 1 {
            "1 file".to_string()
        } else {
            format!("{paths} files")
        };
        match self {
            Self::ForkNotCaptured => {
                format!("resource fork not captured: {files} in {ws}; lost if jj rewrote them:")
            }
            Self::HardLinkBroken => format!(
                "hard link broken: {files} in {ws} are now independent files (jj cannot represent \
                 hard links):"
            ),
            Self::AliasFlagLost => format!(
                "finder alias: {files} in {ws} have bookmark data but no restorable Finder \
                 metadata (alias flag lost):"
            ),
            Self::AliasFlagAlreadyStripped(seen) => format!(
                "finder alias: {files} in {ws} have bookmark data but no alias flag; their copies \
                 in {} were already stripped, so there was none to restore (see docs/xattrs.md):",
                render_names(seen)
            ),
            Self::RestoreDisabled => format!(
                "finder metadata not restored (preserve-finder-xattrs = false): {files} in {ws}:"
            ),
            Self::RestoreFailed => format!("finder metadata restore failed: {files} in {ws}:"),
        }
    }
}

/// One file's [`FileIssue`], in the workspace where it was found.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFinding {
    issue: FileIssue,
    ws: String,
    rel: String,
    /// A fork's skip reason or a restore's error; `None` for the other issues.
    detail: Option<String>,
}

/// Workspace names for a warning, escaped and comma-separated.
fn render_names(names: &BTreeSet<String>) -> String {
    names
        .iter()
        .map(|name| render_line(name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Per-file findings as warnings: one per issue and workspace.
///
/// Entries are deduplicated before anything is counted, so a finding reported
/// twice is one line and counts once. A group's header counts distinct paths,
/// while two different errors on one path stay two lines.
fn render_findings(findings: Vec<FileFinding>) -> Vec<String> {
    type Entries = BTreeSet<(String, Option<String>)>;
    let mut groups: BTreeMap<(FileIssue, String), Entries> = BTreeMap::new();
    for finding in findings {
        groups
            .entry((finding.issue, finding.ws))
            .or_default()
            .insert((finding.rel, finding.detail));
    }
    groups
        .into_iter()
        .map(|((issue, ws), entries)| {
            let ws = render_line(&ws);
            let rendered = |(rel, detail): &(String, Option<String>)| {
                (render_line(rel), detail.as_deref().map(render_line))
            };
            if entries.len() == 1 {
                let (rel, detail) = rendered(entries.first().expect("one entry"));
                return issue.one(&ws, &rel, detail.as_deref());
            }
            let paths = entries.iter().map(|(rel, _)| rel).collect::<BTreeSet<_>>();
            let mut text = issue.header(&ws, paths.len());
            for entry in &entries {
                let (rel, detail) = rendered(entry);
                text.push_str("\n  ");
                text.push_str(&rel);
                text.push_str(&issue.suffix(detail.as_deref()));
            }
            text
        })
        .collect()
}

/// Pre-operation capture of Finder metadata + hard-link identity, restored
/// (and turned into warnings) after the operation's materializations.
pub struct XattrGuard {
    /// Config gate (`preserve-finder-xattrs`): gates the xattr writes only;
    /// detection warnings are always produced.
    restore_enabled: bool,
    /// The workspaces this operation is about, by name. An identity refusal
    /// on one of these is a failure of the operation rather than an advisory
    /// about a bystander; see [`Self::capture`].
    involved: BTreeSet<String>,
    /// Every bystander revalidation failure seen at capture time, kept so the
    /// refusal is reported even if the same workspace revalidates fine later.
    ///
    /// All three granularities land here: the pre-check over the workspace
    /// list, the enumeration's own refusal, and the per-file proof inside
    /// [`Self::capture_file`].
    capture_refusals: Vec<String>,
    /// Resource forks capture skipped. Drained by `restore` only: create also
    /// restores the new workspace, and can restore the source again after an
    /// unwind, without repeating skips.
    capture_findings: RefCell<Vec<FileFinding>>,
    /// The same three granularities for an involved workspace, which
    /// [`Self::capture`] turns into an abort rather than a warning. Collected
    /// rather than returned early so every one is reported, not just the first.
    involved_refusals: Vec<String>,
    /// workspace-relative path -> candidates, in capture (workspace-list) order.
    candidates: BTreeMap<String, Vec<Candidate>>,
    /// Whether capture also reads files that carry no Finder metadata, to
    /// observe bookmark data among them. Only [`Self::capture_source`] does.
    probe_plain_files: bool,
    /// workspace-relative path -> the captured workspaces whose copy was
    /// bookmark data without the alias flag, by a FinderInfo read that
    /// succeeded (see [`observed_without_flag`]). Candidates are observed in
    /// every capture, files with no metadata only when `probe_plain_files`.
    unflagged_aliases: BTreeMap<String, BTreeSet<String>>,
    /// (workspace name, workspace-relative path) -> identity at capture time.
    hard_links: BTreeMap<(String, String), HardLink>,
    /// Hash buckets also compare bytes, so even a collision cannot alias forks.
    resource_forks: BTreeMap<[u8; 32], Vec<SharedResourceFork>>,
    resource_fork_bytes: usize,
    #[cfg(test)]
    resource_fork_limit: usize,
    #[cfg(test)]
    resource_fork_budget: usize,
}

/// One workspace a per-file loop reads from or writes into, carrying the means
/// to re-prove it between files.
///
/// A target rather than a `&Path`: a helper handed an already-proven path can
/// only be guarded once, at its caller, and these loops run once per tracked
/// file.
struct FileTarget<'a> {
    name: &'a str,
    root: &'a Path,
    /// Whether this workspace is one the surrounding operation is about
    /// (a source, a target, or a workspace it just created) rather than a
    /// bystander swept up by the broad capture. Decides only where an identity
    /// refusal goes, never whether one is taken.
    involved: bool,
    /// `None` only in this module's own tests, which build a bare directory
    /// with no repository at all. Every production path supplies a guard;
    /// [`FileTarget::guarded`] is the only constructor that reaches one.
    guard: Option<(&'a RepoContext, &'a AssessedWorkspace)>,
}

impl<'a> FileTarget<'a> {
    fn guarded(ctx: &'a RepoContext, workspace: &'a AssessedWorkspace, involved: bool) -> Self {
        Self {
            name: workspace.name(),
            root: workspace.root(),
            involved,
            guard: Some((ctx, workspace)),
        }
    }

    /// Unguarded, for this module's in-crate tests only.
    #[cfg(test)]
    fn unguarded(name: &'a str, root: &'a Path) -> Self {
        Self {
            name,
            root,
            involved: false,
            guard: None,
        }
    }

    /// Re-prove and hand back the root, or yield the refusal to be routed.
    ///
    /// Returns the proven root rather than `()` so a caller cannot prove one
    /// directory and then join `rel` onto a differently-derived one. Returns
    /// the refusal text rather than pushing it, so the caller, which knows
    /// `involved`, picks the channel.
    fn prove(&self, rel: &str) -> std::result::Result<&'a Path, String> {
        if let Some((ctx, workspace)) = self.guard
            && let Err(e) = ctx.ensure_workspace(workspace)
        {
            return Err(format!(
                "stopped handling Finder metadata in {} at {}: {e:#}",
                render_line(self.name),
                render_line(rel)
            ));
        }
        Ok(self.root)
    }

    // The guarded filesystem operations. Each proves, then makes one syscall
    // against a path it derives itself. Taking `rel` and joining here, rather
    // than handing a proven `&Path` to the caller, keeps a caller from
    // re-resolving the pathname behind a single proof.
    //
    // Reads through an already-open `File` need no repeated proof: the
    // descriptor is bound to the inode that was proved and cannot be swapped
    // the way a pathname can. So [`Self::open`] is guarded and reads through
    // the handle are not.
    //
    // The exemption covers reads only. A descriptor shows the object is the
    // same one; it does not show the object is still inside a workspace of
    // this repository, which is what a write needs. Writes prove immediately
    // before each one even through a handle; see [`XattrGuard::apply`].
    //
    // Xattrs are read through [`xattr_of`] on an open handle, not with a
    // path-based `xattr::get`: that crate tries a 4 KiB buffer and on `ERANGE`
    // re-queries the size and fetches again, two more pathname lookups behind
    // one proof, and resource forks routinely exceed 4 KiB. The write uses the
    // handle too (`fsetxattr` works on a read-only one), but still proves first.

    /// `lstat`, never following a final symlink.
    fn symlink_metadata(&self, rel: &str) -> std::result::Result<std::fs::Metadata, Denied> {
        let root = self.prove(rel).map_err(Denied::Refusal)?;
        std::fs::symlink_metadata(root.join(rel)).map_err(|_| Denied::Unavailable)
    }

    /// Open for reading. Everything read through the returned handle is
    /// descriptor-bound and needs no further proof.
    fn open(&self, rel: &str) -> std::result::Result<std::fs::File, Denied> {
        let root = self.prove(rel).map_err(Denied::Refusal)?;
        std::fs::File::open(root.join(rel)).map_err(|_| Denied::Unavailable)
    }

    /// File a refusal from [`Self::prove`] into the channel this workspace's
    /// role calls for.
    fn route(&self, refusal: String, report: &mut RestoreReport) {
        if self.involved {
            report.involved_failures.push(refusal);
        } else {
            report.warnings.push(refusal);
        }
    }
}

/// The origin of a fork failure, not its OS error kind. An OS read error can
/// map to `OutOfMemory` or `InvalidData` without being one of our policy skips.
#[derive(Debug, Clone, Copy)]
enum ForkCaptureError {
    SizeLimit,
    AllocationFailed,
    Budget,
    /// Any other read failure, and the one capture does not warn about: an
    /// attribute it cannot read is one it could not record either way, so the
    /// capture shrinks. The restore presence check may not collapse it
    /// the same way; see [`still_has_finder_metadata`].
    Read,
}

fn fork_capture_finding(ws_name: &str, rel: &str, error: ForkCaptureError) -> Option<FileFinding> {
    let reason = match error {
        ForkCaptureError::SizeLimit => "over the per-fork size limit",
        ForkCaptureError::AllocationFailed => "buffer allocation failed",
        ForkCaptureError::Budget => "over the capture's total budget",
        ForkCaptureError::Read => return None,
    };
    Some(FileFinding {
        issue: FileIssue::ForkNotCaptured,
        ws: ws_name.to_string(),
        rel: rel.to_string(),
        detail: Some(reason.to_string()),
    })
}

/// Read a resource fork through the already-proved descriptor. Positional
/// reads can return a prefix, and empty-buffer probes can report stale sizes
/// or false absence while a writer is open. Grow until a read leaves room to
/// spare; this is not an atomic snapshot across concurrent edits.
fn read_resource_fork(
    file: &std::fs::File,
    limit: usize,
) -> std::result::Result<Option<Vec<u8>>, ForkCaptureError> {
    // Only warn about allocation failure for a fork we have actually seen.
    if !resource_fork_present(file).ok_or(ForkCaptureError::Read)? {
        return Ok(None);
    }
    let mut buffer_size = resource_fork_buffer_size(4096.min(limit))?;
    let mut value = Vec::new();
    loop {
        value
            .try_reserve_exact(buffer_size - value.len())
            .map_err(|_| ForkCaptureError::AllocationFailed)?;
        value.resize(buffer_size, 0);
        let read = match rustix::fs::fgetxattr(file, RESOURCE_FORK_XATTR, &mut value) {
            Ok(read) => read,
            Err(rustix::io::Errno::NOATTR) => return Ok(None),
            Err(_) => return Err(ForkCaptureError::Read),
        };
        if read < buffer_size {
            value.truncate(read);
            return Ok(Some(value));
        }

        // A full buffer may be just a prefix. Even a fork exactly at the cap
        // needs one extra byte to prove EOF. Tests may lower the global limit.
        let minimum = resource_fork_buffer_size(read)?;
        if read > limit {
            return Err(ForkCaptureError::SizeLimit);
        }
        buffer_size = minimum.max((buffer_size * 2).min(limit + 1));
    }
}

fn resource_fork_buffer_size(known_size: usize) -> std::result::Result<usize, ForkCaptureError> {
    if known_size > MAX_RESOURCE_FORK_SIZE {
        Err(ForkCaptureError::SizeLimit)
    } else {
        Ok(known_size + 1)
    }
}

/// Copy a distinct fork once into a fallibly allocated, exactly sized payload.
/// Converting this full Vec to Box retains no spare read-buffer capacity.
fn share_resource_fork(value: &[u8]) -> std::result::Result<SharedResourceFork, ForkCaptureError> {
    let mut exact = Vec::new();
    exact
        .try_reserve_exact(value.len())
        .map_err(|_| ForkCaptureError::AllocationFailed)?;
    exact.extend_from_slice(value);
    Ok(Arc::new(exact.into_boxed_slice()))
}

/// Whether either allowlisted attribute is present. `None` when a read failed
/// and the question could not be answered.
///
/// jj's rewrite is always remove + create-new, so any surviving Finder
/// metadata means jj never touched this file and ji must leave it alone
/// (`docs/xattrs.md`: "ji never overwrites metadata that survived or that you
/// set yourself"). Unlike at capture, a failed read is therefore never read as
/// absence, which would let a surviving attribute be written over.
///
/// The fork half needs only one buffered byte, including for a fork held open
/// by a writer, and a successful zero-byte read also means present. Never an
/// empty-buffer probe: one can report false absence while a writer is open.
fn still_has_finder_metadata(file: &std::fs::File) -> Option<bool> {
    let info = xattr::FileExt::get_xattr(file, FINDER_INFO_XATTR).ok()?;
    let fork = resource_fork_present(file)?;
    Some(info.is_some() || fork)
}

fn resource_fork_present(file: &std::fs::File) -> Option<bool> {
    match rustix::fs::fgetxattr(file, RESOURCE_FORK_XATTR, &mut [0_u8; 1]) {
        Ok(_) => Some(true),
        Err(rustix::io::Errno::NOATTR) => Some(false),
        Err(_) => None,
    }
}

/// Why a guarded [`FileTarget`] operation produced nothing.
///
/// The two cases are handled oppositely: an ordinary filesystem failure is
/// best-effort and silently shrinks the capture or skips one file's restore,
/// while an identity refusal must be reported, and is fatal for an involved
/// workspace.
enum Denied {
    /// The workspace stopped being this repository's.
    Refusal(String),
    /// The file could not be read for an ordinary reason. Carries no message:
    /// every consumer silently skips the file. The restore write, the one place
    /// a message is wanted, reports its own error directly.
    Unavailable,
}

/// What one restore pass found.
///
/// Two channels, because an identity refusal means different things for
/// different workspaces: for a bystander it is an advisory (ji declined to
/// touch a directory that stopped being ours, and the operation is
/// unaffected); for a workspace the operation was about, it is a failure of
/// that operation.
///
/// Restore runs after the mutation, so an involved refusal cannot abort
/// anything. Callers raise it as a post-operation error, which makes the CLI
/// exit non-zero.
#[derive(Debug, Default)]
pub struct RestoreReport {
    /// Sorted, deduplicated, non-fatal.
    pub warnings: Vec<String>,
    /// Identity refusals on involved workspaces. Never warnings.
    pub involved_failures: Vec<String>,
    /// Per-file findings, which [`Self::finish`] renders into `warnings`
    /// grouped by issue and workspace.
    files: Vec<FileFinding>,
}

impl RestoreReport {
    fn extend(&mut self, other: Self) {
        self.warnings.extend(other.warnings);
        self.involved_failures.extend(other.involved_failures);
        self.files.extend(other.files);
    }

    /// Record one file's finding, to be reported with the others of its kind.
    fn file(&mut self, issue: FileIssue, ws: &str, rel: &str, detail: Option<String>) {
        self.files.push(FileFinding {
            issue,
            ws: ws.to_string(),
            rel: rel.to_string(),
            detail,
        });
    }

    /// Render the per-file findings, then sort and deduplicate both channels.
    ///
    /// Every public entry point ends here. A workspace is walked by both the
    /// candidate scan and the hard-link scan, and each re-proves, so one
    /// identity change produces the same refusal twice for a path in both sets.
    fn finish(mut self) -> Self {
        let files = std::mem::take(&mut self.files);
        self.warnings.extend(render_findings(files));
        self.warnings = finish_warnings(self.warnings);
        self.involved_failures = finish_warnings(self.involved_failures);
        self
    }
}

impl XattrGuard {
    fn resource_fork_limit(&self) -> usize {
        #[cfg(test)]
        return self.resource_fork_limit;
        #[cfg(not(test))]
        MAX_RESOURCE_FORK_SIZE
    }

    fn resource_fork_budget(&self) -> usize {
        #[cfg(test)]
        return self.resource_fork_budget;
        #[cfg(not(test))]
        MAX_CAPTURE_RESOURCE_FORK_BYTES
    }

    fn retain_resource_fork(
        &mut self,
        value: &[u8],
    ) -> std::result::Result<SharedResourceFork, ForkCaptureError> {
        let hash = *blake3::hash(value).as_bytes();
        if let Some(existing) = self
            .resource_forks
            .get(&hash)
            .and_then(|forks| forks.iter().find(|fork| fork.as_ref().as_ref() == value))
        {
            return Ok(Arc::clone(existing));
        }
        if value.len() > self.resource_fork_budget() - self.resource_fork_bytes {
            return Err(ForkCaptureError::Budget);
        }
        let shared = share_resource_fork(value)?;
        self.resource_fork_bytes += value.len();
        self.resource_forks
            .entry(hash)
            .or_default()
            .push(Arc::clone(&shared));
        Ok(shared)
    }

    fn capture_resource_fork(
        &mut self,
        file: &std::fs::File,
        ws_name: &str,
        rel: &str,
    ) -> Option<SharedResourceFork> {
        let result = read_resource_fork(file, self.resource_fork_limit()).and_then(|value| {
            value
                .map(|value| self.retain_resource_fork(&value))
                .transpose()
        });
        match result {
            Ok(value) => value,
            Err(error) => {
                if let Some(finding) = fork_capture_finding(ws_name, rel, error) {
                    self.capture_findings.get_mut().push(finding);
                }
                None
            }
        }
    }

    /// A guard that has captured nothing yet.
    fn empty(restore_enabled: bool, involved: &[&str], probe_plain_files: bool) -> Self {
        Self {
            restore_enabled,
            involved: involved.iter().map(|n| (*n).to_string()).collect(),
            capture_refusals: Vec::new(),
            capture_findings: RefCell::new(Vec::new()),
            involved_refusals: Vec::new(),
            candidates: BTreeMap::new(),
            probe_plain_files,
            unflagged_aliases: BTreeMap::new(),
            hard_links: BTreeMap::new(),
            resource_forks: BTreeMap::new(),
            resource_fork_bytes: 0,
            #[cfg(test)]
            resource_fork_limit: MAX_RESOURCE_FORK_SIZE,
            #[cfg(test)]
            resource_fork_budget: MAX_CAPTURE_RESOURCE_FORK_BYTES,
        }
    }

    /// Pre-operation capture across every listed workspace: one
    /// `jj file list` per workspace, then a metadata/xattr scan. Content is
    /// hashed only for the (usually tiny) set of files that carry an
    /// allowlisted xattr. Each workspace is revalidated against `ctx`
    /// immediately before it is read: the handles were assessed once, by the
    /// protection phase, and this runs `jj file list` inside each one
    /// afterwards.
    ///
    /// `involved` names the workspaces the surrounding operation is about.
    /// Everything else in `ws_paths` is a bystander swept up by the broad
    /// capture, and the two differ on one axis only:
    ///
    /// - The xattr and tracked-file work is best-effort for everyone. An
    ///   enumeration failure or an unreadable file shrinks the capture and never
    ///   fails the operation.
    /// - An identity refusal is fatal for an involved workspace: capture runs
    ///   before anything is mutated, so this returns `Err` and the operation
    ///   stops. For a bystander it stays an advisory, matching the protection
    ///   phase, which skips unusable bystanders but never the involved
    ///   source/target.
    pub fn capture(
        ctx: &RepoContext,
        ws_paths: &[AssessedWorkspace],
        involved: &[&str],
        restore_enabled: bool,
    ) -> Result<Self> {
        Self::capture_with(ctx, ws_paths, involved, restore_enabled, false)
    }

    /// [`Self::capture`] for `ji new`: its one source workspace, involved,
    /// with every tracked file there read for bookmark data, including files
    /// with no Finder metadata.
    ///
    /// The new workspace's pass scans every file it materialized, so it can
    /// say that a copy was bookmark data without the alias flag before the
    /// operation ([`FileIssue::AliasFlagAlreadyStripped`]) only if capture
    /// looked at that copy. The protection-phase capture does not read those
    /// files: it covers every attached workspace, and its restore visits only
    /// paths some workspace captured with metadata.
    pub fn capture_source(
        ctx: &RepoContext,
        source: &AssessedWorkspace,
        restore_enabled: bool,
    ) -> Result<Self> {
        Self::capture_with(
            ctx,
            std::slice::from_ref(source),
            &[source.name()],
            restore_enabled,
            true,
        )
    }

    /// The shared body of [`Self::capture`] and [`Self::capture_source`].
    fn capture_with(
        ctx: &RepoContext,
        ws_paths: &[AssessedWorkspace],
        involved: &[&str],
        restore_enabled: bool,
        probe_plain_files: bool,
    ) -> Result<Self> {
        // `jujutsu::tracked_files` revalidates the handle again inside its
        // builder. This earlier check decides the channel up front: an involved
        // refusal aborts here, a bystander's is recorded.
        let mut usable: Vec<&AssessedWorkspace> = Vec::new();
        let mut capture_refusals = Vec::new();
        for workspace in ws_paths {
            match ctx.ensure_workspace(workspace) {
                Ok(()) => usable.push(workspace),
                Err(err) if involved.contains(&workspace.name()) => {
                    return Err(err.context(format!(
                        "workspace {} is an input to this operation and stopped being usable as a \
                         workspace of this repository",
                        render_line(workspace.name())
                    )));
                }
                // A bystander that stopped being ours shrinks the capture; the
                // refusal is reported by restore.
                Err(err) => capture_refusals.push(capture_refusal(workspace, &err)),
            }
        }
        let mut guard =
            Self::capture_workspaces(ctx, &usable, involved, restore_enabled, probe_plain_files);
        guard.capture_refusals.extend(capture_refusals);
        // Checked after the scan: capture mutates nothing, so finishing it lets
        // every involved refusal be reported, not just the first.
        if !guard.involved_refusals.is_empty() {
            return Err(crate::workspace_link::joined_identity_refusals(
                &guard.involved_refusals,
            ));
        }
        Ok(guard)
    }

    /// The enumerating half of [`Self::capture`]. Private, so every caller
    /// reaches capture through the pre-check and no entry point can scan a
    /// directory nobody proved is this repository's.
    fn capture_workspaces(
        ctx: &RepoContext,
        ws_paths: &[&AssessedWorkspace],
        involved: &[&str],
        restore_enabled: bool,
        probe_plain_files: bool,
    ) -> Self {
        let mut guard = Self::empty(restore_enabled, involved, probe_plain_files);
        for workspace in ws_paths {
            let is_involved = involved.contains(&workspace.name());
            let files = match jujutsu::tracked_files(ctx, workspace) {
                Ok(files) => files,
                Err(err) => {
                    // An enumeration failure shrinks the capture for every
                    // workspace: a shorter scan set only means fewer
                    // detections. An identity refusal here means the workspace
                    // was replaced or repointed after the caller's check.
                    //
                    // Classified by the error's type, not by re-checking: a
                    // re-check reads a later filesystem state, and a pointer
                    // repaired in the interval would downgrade a real refusal
                    // to an enumeration warning.
                    if is_involved && crate::workspace_link::is_identity_refusal(&err) {
                        guard
                            .involved_refusals
                            .push(capture_refusal(workspace, &err));
                    } else {
                        guard
                            .capture_refusals
                            .push(capture_refusal(workspace, &err));
                    }
                    continue;
                }
            };
            for entry in files {
                guard.capture_file(
                    &FileTarget::guarded(ctx, workspace, is_involved),
                    &entry.path,
                );
            }
        }
        guard
    }

    /// Capture one file's Finder metadata.
    ///
    /// Re-proves before touching the file: a capture is later written back by
    /// restore, so a file read from a directory that stopped being this
    /// repository's workspace would be propagated, not just misread. One proof
    /// per workspace cannot cover a loop that runs once per tracked file.
    ///
    /// Takes no refusal channel: refusals go straight to the guard's own
    /// fields, so a caller cannot pass a throwaway and drop them.
    fn capture_file(&mut self, target: &FileTarget<'_>, rel: &str) {
        // Every filesystem access below goes through `target`, which proves
        // before each one; this function holds no path of its own.
        macro_rules! guarded {
            ($call:expr) => {
                match $call {
                    Ok(value) => value,
                    Err(Denied::Refusal(refusal)) => {
                        if target.involved {
                            self.involved_refusals.push(refusal);
                        } else {
                            self.capture_refusals.push(refusal);
                        }
                        return;
                    }
                    Err(Denied::Unavailable) => return,
                }
            };
        }

        let ws_name = target.name;
        let meta = guarded!(target.symlink_metadata(rel));
        if !meta.is_file() {
            return;
        }
        if meta.nlink() > 1 {
            self.hard_links.insert(
                (ws_name.to_string(), rel.to_string()),
                HardLink {
                    dev: meta.dev(),
                    ino: meta.ino(),
                },
            );
        }
        // Opened before the attributes are read, so every read below rides this
        // descriptor and none re-resolves the pathname. Costs one `open` per
        // tracked file, small next to the `lstat` and `jj file list`.
        let mut file = guarded!(target.open(rel));
        // Kept as the read's result rather than collapsed to an `Option`: only
        // a read that succeeded can show the alias flag is missing.
        let finder_info_read = xattr::FileExt::get_xattr(&file, FINDER_INFO_XATTR);
        let resource_fork = self.capture_resource_fork(&file, ws_name, rel);
        let has_metadata = matches!(finder_info_read, Ok(Some(_))) || resource_fork.is_some();
        if !has_metadata && !self.probe_plain_files {
            return;
        }
        let Ok(prefix) = read_prefix(&mut file) else {
            return;
        };
        if observed_without_flag(&finder_info_read, &prefix) {
            self.unflagged_aliases
                .entry(rel.to_string())
                .or_default()
                .insert(ws_name.to_string());
        }
        if !has_metadata {
            return;
        }
        let Ok(content_hash) = hash_after_prefix(&prefix, &mut file) else {
            return;
        };
        let finder_info = finder_info_read.ok().flatten();
        let is_alias = finder_info.as_deref().is_some_and(finder_info_marks_alias);
        self.candidates
            .entry(rel.to_string())
            .or_default()
            .push(Candidate {
                ws_name: ws_name.to_string(),
                finder_info,
                resource_fork,
                content_hash,
                is_alias,
            });
    }

    /// Post-operation restore over the merged candidate set, applied to every
    /// listed workspace, followed by the hard-link identity check. Returns
    /// sorted, deduplicated, non-fatal warnings.
    ///
    /// Restore writes into each workspace, so every one is revalidated against
    /// `ctx` first, and a refusal is reported rather than silently skipped.
    pub fn restore(&self, ctx: &RepoContext, ws_paths: &[AssessedWorkspace]) -> RestoreReport {
        let mut report = RestoreReport::default();
        let mut usable: Vec<FileTarget<'_>> = Vec::new();
        for workspace in ws_paths {
            let is_involved = self.involved.contains(workspace.name());
            match ctx.ensure_workspace(workspace) {
                Ok(()) => usable.push(FileTarget::guarded(ctx, workspace, is_involved)),
                Err(err) => {
                    let text = format!(
                        "did not restore Finder metadata in {}: {err:#}",
                        render_line(workspace.name())
                    );
                    if is_involved {
                        report.involved_failures.push(text);
                    } else {
                        report.warnings.push(text);
                    }
                }
            }
        }
        report.extend(self.restore_paths(&usable));
        // A workspace that could not be revalidated at capture time is reported
        // here even if it revalidates now: its pre-operation metadata was never
        // recorded. Only bystander refusals reach this point; an involved one
        // aborted the operation at capture.
        report
            .warnings
            .extend(self.capture_refusals.iter().cloned());
        // Taken, not cloned: create can restore the source again after an
        // unwind, and each skipped fork is reported once per operation.
        report.files.extend(self.capture_findings.take());
        report.finish()
    }

    /// The per-file half of [`Self::restore`], private for the same reason as
    /// [`Self::capture_workspaces`].
    ///
    /// Takes targets rather than `(name, path)` pairs so each file can re-prove
    /// its workspace.
    fn restore_paths(&self, targets: &[FileTarget<'_>]) -> RestoreReport {
        let mut report = RestoreReport::default();
        for target in targets {
            for rel in self.candidates.keys() {
                self.process_file(target, rel, &mut report);
            }
        }
        for ((ws_name, rel), captured) in &self.hard_links {
            let Some(target) = targets.iter().find(|t| t.name == ws_name) else {
                continue;
            };
            // The hard-link check reads the file too, so it re-proves like the
            // loop above.
            let ws_path = match target.prove(rel) {
                Ok(root) => root,
                Err(refusal) => {
                    target.route(refusal, &mut report);
                    continue;
                }
            };
            let path = ws_path.join(rel);
            let Ok(meta) = path.symlink_metadata() else {
                continue;
            };
            // An inode change means this path was rewritten; an nlink drop
            // means its twin was. Either way the link is severed.
            if meta.is_file()
                && (meta.dev() != captured.dev || meta.ino() != captured.ino || meta.nlink() == 1)
            {
                // A severed hard link is a fidelity finding, not an identity
                // refusal, so it stays a warning for every workspace.
                report.file(FileIssue::HardLinkBroken, ws_name, rel, None);
            }
        }
        report
    }

    /// Restore pass for a freshly created workspace: same rules, but the scan
    /// set is the workspace's full tracked-file list (everything was just
    /// materialized), so alias-magic files with no oracle are detected. Every
    /// captured hard-linked path present here is by definition an
    /// independent inode and warns.
    ///
    /// Revalidates the destination first: this pass writes Finder metadata into
    /// a directory jj created moments ago, and a directory swapped in at that
    /// pathname must be refused rather than written to.
    ///
    /// The new workspace is always involved but did not exist when the
    /// capture-time `involved` set was recorded, so its identity refusals go to
    /// `involved_failures` unconditionally.
    pub fn restore_new_workspace(
        &self,
        ctx: &RepoContext,
        workspace: &AssessedWorkspace,
    ) -> RestoreReport {
        if let Err(err) = ctx.ensure_workspace(workspace) {
            return RestoreReport {
                involved_failures: vec![format!(
                    "did not restore Finder metadata in the new workspace {}: {err:#}",
                    render_line(workspace.name())
                )],
                ..RestoreReport::default()
            }
            .finish();
        }
        let ws_name = workspace.name();
        let mut report = RestoreReport::default();
        let mut rels: BTreeSet<String> = self.candidates.keys().cloned().collect();
        match jujutsu::tracked_files(ctx, workspace) {
            Ok(files) => rels.extend(files.into_iter().map(|entry| entry.path)),
            Err(err) => {
                // Enumeration is best-effort: a shorter scan set only means
                // fewer orphan-alias detections. An identity refusal stops the
                // pass, since everything below writes into this directory.
                // Classified by type, as in `capture_workspaces`.
                if crate::workspace_link::is_identity_refusal(&err) {
                    return RestoreReport {
                        involved_failures: vec![format!(
                            "did not restore Finder metadata in the new workspace {}: {err:#}",
                            render_line(ws_name)
                        )],
                        ..RestoreReport::default()
                    }
                    .finish();
                }
                report.warnings.push(format!(
                    "could not list tracked files in the new workspace {}, so some Finder \
                     metadata may not have been restored: {err:#}",
                    render_line(ws_name)
                ));
            }
        }
        let target = FileTarget::guarded(ctx, workspace, true);
        for rel in &rels {
            self.process_file(&target, rel, &mut report);
        }
        for (_, rel) in self.hard_links.keys() {
            // Reads the file too, so it re-proves like the loop above.
            match target.symlink_metadata(rel) {
                Ok(meta) if meta.is_file() => {
                    report.file(FileIssue::HardLinkBroken, ws_name, rel, None);
                }
                Ok(_) | Err(Denied::Unavailable) => {}
                Err(Denied::Refusal(refusal)) => target.route(refusal, &mut report),
            }
        }
        report.finish()
    }

    /// Restore one file's Finder metadata.
    ///
    /// Re-proves before touching the file, as [`Self::capture_file`] does: this
    /// writes xattrs, so a loop guarded once per workspace could write into
    /// whatever replaced it partway through.
    fn process_file(&self, target: &FileTarget<'_>, rel: &str, report: &mut RestoreReport) {
        // As in `capture_file`: no path of its own, every access through
        // `target`.
        macro_rules! guarded {
            ($call:expr) => {
                match $call {
                    Ok(value) => value,
                    Err(Denied::Refusal(refusal)) => return target.route(refusal, report),
                    Err(Denied::Unavailable) => return,
                }
            };
        }

        let ws_name = target.name;
        let meta = guarded!(target.symlink_metadata(rel));
        if !meta.is_file() {
            // Never write xattrs through a symlink; a mode-120000 entry
            // round-trips by itself.
            return;
        }
        // Read through the handle from here on, including the presence check,
        // so no further proof is needed.
        let mut file = guarded!(target.open(rel));
        // Presence short-circuit: jj's rewrite is always remove + create-new,
        // stripping every xattr, so existing Finder metadata means jj never
        // touched this file. Leave it alone.
        //
        // Checks both allowlisted attributes. A resource fork is positional, so
        // a shorter captured fork written over a surviving one would leave a
        // stale tail; leaving it alone also avoids clearing it first.
        if still_has_finder_metadata(&file) != Some(false) {
            // `None` is "could not tell", and it skips too: an attribute that
            // survived but could not be read must not be treated as absent.
            return;
        }
        let candidates = self.candidates.get(rel).map_or(&[][..], Vec::as_slice);
        let Ok(prefix) = read_prefix(&mut file) else {
            return;
        };
        let is_bookmark = prefix == BOOKMARK_MAGIC;
        // Hash only when a captured candidate could match.
        let exact = if candidates.is_empty() {
            None
        } else {
            let Ok(hash) = hash_after_prefix(&prefix, &mut file) else {
                return;
            };
            pick_exact(candidates, ws_name, &hash)
        };
        // Whether what this file is given carries the alias flag.
        let flagged = if let Some(cand) = exact {
            // Byte-identical content: the capture describes this exact file,
            // so restore its full Finder metadata, whatever it holds.
            self.apply(target, &file, rel, cand, false, report);
            cand.is_alias
        } else if is_bookmark && let Some(cand) = pick_alias(candidates, ws_name) {
            // Bookmark data with a changed hash: a retargeted alias. The
            // kIsAlias flag is content-independent, but the captured
            // ResourceFork belonged to the old data fork: FinderInfo only.
            self.apply(target, &file, rel, cand, true, report);
            true
        } else {
            // A genuinely different file (e.g. an alias replaced by a plain
            // document) must not regain Finder metadata.
            false
        };
        // Bookmark data left without the flag is an alias Finder will not
        // resolve, even when other metadata (a label, a fork) came back. Said
        // whether or not the write was enabled or succeeded: those have their
        // own findings, and this one is about what the capture could give.
        if is_bookmark && !flagged {
            let issue = match self.unflagged_aliases.get(rel) {
                Some(seen) => FileIssue::AliasFlagAlreadyStripped(seen.clone()),
                None => FileIssue::AliasFlagLost,
            };
            report.file(issue, ws_name, rel, None);
        }
    }

    /// Write the restored attributes through the open descriptor, proving the
    /// workspace before each write. This is the module's only write.
    fn apply(
        &self,
        target: &FileTarget<'_>,
        file: &std::fs::File,
        rel: &str,
        cand: &Candidate,
        finder_info_only: bool,
        report: &mut RestoreReport,
    ) {
        let ws_name = target.name;
        if !self.restore_enabled {
            report.file(FileIssue::RestoreDisabled, ws_name, rel, None);
            return;
        }
        let mut attrs: Vec<(&str, &[u8])> = Vec::new();
        if let Some(info) = cand.finder_info.as_deref() {
            attrs.push((FINDER_INFO_XATTR, info));
        }
        if !finder_info_only && let Some(fork) = cand.resource_fork.as_deref() {
            attrs.push((RESOURCE_FORK_XATTR, fork));
        }
        // Re-checked here as well as at the top of `process_file`: a file read
        // and a hash lie between them, and metadata the user set in that window
        // must not be overwritten. This narrows the race but cannot close it;
        // that would need a compare-and-set for extended attributes, which
        // does not exist.
        if still_has_finder_metadata(file) != Some(false) {
            return;
        }
        for (name, value) in attrs {
            // Proved before each write even though it goes through the
            // descriptor: a `.jj/repo` retargeted during the read and hash above
            // leaves the handle valid but the directory no longer ours. Only the
            // verdict is used; the root is discarded.
            if let Err(refusal) = target.prove(rel) {
                target.route(refusal, report);
                return;
            }
            // `fsetxattr` works on a read-only handle, so this needs no second
            // open, and no pathname is resolved after the guarded one.
            if let Err(err) = xattr::FileExt::set_xattr(file, name, value) {
                report.file(
                    FileIssue::RestoreFailed,
                    ws_name,
                    rel,
                    Some(err.to_string()),
                );
            }
        }
    }
}

/// The candidate whose captured content matches `hash`, preferring the same
/// workspace, then capture order (deterministic).
fn pick_exact<'a>(
    candidates: &'a [Candidate],
    ws_name: &str,
    hash: &blake3::Hash,
) -> Option<&'a Candidate> {
    let matching = || candidates.iter().filter(|c| c.content_hash == *hash);
    matching()
        .find(|c| c.ws_name == ws_name)
        .or_else(|| matching().next())
}

/// The alias-flagged candidate to take FinderInfo from, preferring the same
/// workspace, then capture order.
fn pick_alias<'a>(candidates: &'a [Candidate], ws_name: &str) -> Option<&'a Candidate> {
    let alias = || {
        candidates
            .iter()
            .filter(|c| c.is_alias && c.finder_info.is_some())
    };
    alias()
        .find(|c| c.ws_name == ws_name)
        .or_else(|| alias().next())
}

/// One wording for a workspace whose Finder metadata was never captured,
/// wherever the refusal was noticed: before the enumeration or during it.
fn capture_refusal(workspace: &AssessedWorkspace, err: &anyhow::Error) -> String {
    format!(
        "did not capture Finder metadata in {}: {err:#}",
        render_line(workspace.name())
    )
}

fn finish_warnings(mut warnings: Vec<String>) -> Vec<String> {
    warnings.sort();
    warnings.dedup();
    warnings
}

/// The first [`BOOKMARK_MAGIC`]-length bytes an already-open handle yields,
/// or fewer for a shorter file.
///
/// Takes the reader rather than a path: opening is a guarded operation
/// ([`FileTarget::open`]), and reading through the descriptor it returns needs
/// no further proof, whereas re-opening by pathname would be a second lookup
/// behind that proof.
fn read_prefix(reader: &mut impl Read) -> Result<Vec<u8>> {
    let mut prefix = Vec::with_capacity(BOOKMARK_MAGIC.len());
    Read::by_ref(reader)
        .take(BOOKMARK_MAGIC.len() as u64)
        .read_to_end(&mut prefix)
        .context("reading the start of the file")?;
    Ok(prefix)
}

/// The content hash of a file whose first bytes, `prefix`, were already read
/// from `rest` by [`read_prefix`].
fn hash_after_prefix(prefix: &[u8], rest: &mut impl Read) -> Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(prefix);
    hasher.update_reader(rest).context("hashing")?;
    Ok(hasher.finalize())
}

/// Whether a capture saw bookmark data without the alias flag: `prefix` is
/// [`BOOKMARK_MAGIC`], and the FinderInfo read succeeded, finding either no
/// attribute or one whose kIsAlias flag is clear.
///
/// A failed read observed nothing. Treating it as absence would let a warning
/// state that a copy had lost its flag when ji could not tell.
fn observed_without_flag(finder_info: &std::io::Result<Option<Vec<u8>>>, prefix: &[u8]) -> bool {
    prefix == BOOKMARK_MAGIC
        && match finder_info {
            Ok(None) => true,
            Ok(Some(info)) => !finder_info_marks_alias(info),
            Err(_) => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(issue: FileIssue, ws: &str, rel: &str, detail: Option<&str>) -> FileFinding {
        FileFinding {
            issue,
            ws: ws.to_string(),
            rel: rel.to_string(),
            detail: detail.map(str::to_string),
        }
    }

    /// One finding as a group of one reports it.
    fn rendered_one(issue: FileIssue, ws: &str, rel: &str, detail: Option<&str>) -> String {
        let warnings = render_findings(vec![finding(issue, ws, rel, detail)]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        warnings.into_iter().next().expect("one warning")
    }

    fn seen(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn warning_format_hard_link_escapes_both_fields() {
        assert_eq!(
            rendered_one(
                FileIssue::HardLinkBroken,
                "ws\n\\name",
                "file\t\\name",
                None
            ),
            "hard link broken: ws\\u{a}\\\\name:file\\u{9}\\\\name is now an independent file (jj cannot represent hard links)"
        );
        assert_eq!(
            rendered_one(FileIssue::HardLinkBroken, "source", "dir/file", None),
            "hard link broken: source:dir/file is now an independent file (jj cannot represent hard links)"
        );
    }

    #[test]
    fn warning_format_alias_escapes_both_fields() {
        assert_eq!(
            rendered_one(FileIssue::AliasFlagLost, "ws\n\\name", "file\t\\name", None),
            "finder alias: ws\\u{a}\\\\name:file\\u{9}\\\\name has bookmark data but no restorable Finder metadata (alias flag lost)"
        );
        assert_eq!(
            rendered_one(FileIssue::AliasFlagLost, "source", "dir/file", None),
            "finder alias: source:dir/file has bookmark data but no restorable Finder metadata (alias flag lost)"
        );
    }

    /// The disabled-restore and failed-restore warnings escape every field, as
    /// the others always have. Strings only: no filesystem object here carries
    /// a control character.
    #[test]
    fn warning_format_restore_disabled_and_failed_escape_their_fields() {
        let ws = "ws\n";
        let rel = "file\t";
        let escaped = |text: &str| render_line(text);
        assert_eq!(
            rendered_one(FileIssue::RestoreDisabled, ws, rel, None),
            format!(
                "finder metadata not restored (preserve-finder-xattrs = false): {}:{}",
                escaped(ws),
                escaped(rel)
            )
        );
        assert_eq!(
            rendered_one(FileIssue::RestoreFailed, ws, rel, Some("bad\rerror")),
            format!(
                "finder metadata restore failed: {}:{}: {}",
                escaped(ws),
                escaped(rel),
                escaped("bad\rerror")
            )
        );
        for line in [
            rendered_one(FileIssue::RestoreDisabled, ws, rel, None),
            rendered_one(FileIssue::RestoreFailed, ws, rel, Some("bad\rerror")),
        ] {
            assert!(!line.chars().any(char::is_control), "{line:?}");
        }
    }

    #[test]
    fn warning_format_already_stripped_names_where_the_flag_was_missing() {
        assert_eq!(
            rendered_one(
                FileIssue::AliasFlagAlreadyStripped(seen(&["default"])),
                "feat",
                "link.alias",
                None
            ),
            "finder alias: feat:link.alias has bookmark data but no alias flag; the copy in default \
             was already stripped, so there was none to restore (see docs/xattrs.md)"
        );
        assert_eq!(
            rendered_one(
                FileIssue::AliasFlagAlreadyStripped(seen(&["b", "a"])),
                "feat",
                "link.alias",
                None
            ),
            "finder alias: feat:link.alias has bookmark data but no alias flag; the copies in a, b \
             were already stripped, so there was none to restore (see docs/xattrs.md)"
        );
    }

    /// Several files of one issue in one workspace are one warning: a header
    /// counting them, then one path per line in path order. Different issues
    /// and workspaces stay apart, and a group of one keeps the one-line form.
    #[test]
    fn findings_render_one_warning_per_issue_and_workspace() {
        let stripped = || FileIssue::AliasFlagAlreadyStripped(seen(&["default"]));
        let warnings = render_findings(vec![
            finding(stripped(), "feat", "b.alias", None),
            finding(stripped(), "feat", "a.alias", None),
            finding(stripped(), "feat", "c.alias", None),
            finding(FileIssue::HardLinkBroken, "feat", "x.sh", None),
            finding(stripped(), "other", "a.alias", None),
        ]);
        assert_eq!(
            warnings,
            [
                "hard link broken: feat:x.sh is now an independent file (jj cannot represent hard \
                 links)",
                "finder alias: 3 files in feat have bookmark data but no alias flag; their copies \
                 in default were already stripped, so there was none to restore (see \
                 docs/xattrs.md):\n  a.alias\n  b.alias\n  c.alias",
                "finder alias: other:a.alias has bookmark data but no alias flag; the copy in \
                 default was already stripped, so there was none to restore (see docs/xattrs.md)",
            ]
        );
    }

    #[test]
    fn group_headers_for_every_issue() {
        let pair = |issue: FileIssue, detail: Option<&str>| {
            render_findings(vec![
                finding(issue.clone(), "ws", "a", detail),
                finding(issue, "ws", "b", detail),
            ])
        };
        assert_eq!(
            pair(
                FileIssue::ForkNotCaptured,
                Some("over the per-fork size limit")
            ),
            [
                "resource fork not captured: 2 files in ws; lost if jj rewrote them:\n  a (over the \
              per-fork size limit)\n  b (over the per-fork size limit)"
            ]
        );
        assert_eq!(
            pair(FileIssue::HardLinkBroken, None),
            [
                "hard link broken: 2 files in ws are now independent files (jj cannot represent hard \
              links):\n  a\n  b"
            ]
        );
        assert_eq!(
            pair(FileIssue::AliasFlagLost, None),
            [
                "finder alias: 2 files in ws have bookmark data but no restorable Finder metadata \
              (alias flag lost):\n  a\n  b"
            ]
        );
        assert_eq!(
            pair(FileIssue::RestoreDisabled, None),
            [
                "finder metadata not restored (preserve-finder-xattrs = false): 2 files in ws:\n  a\n  b"
            ]
        );
        assert_eq!(
            pair(FileIssue::RestoreFailed, Some("denied")),
            ["finder metadata restore failed: 2 files in ws:\n  a: denied\n  b: denied"]
        );
    }

    /// Entries are deduplicated before they are counted, and the header counts
    /// paths: a finding reported twice is one line, while two different errors
    /// on one path are two lines under `1 file`.
    #[test]
    fn findings_are_deduplicated_before_they_are_counted() {
        let failed = |error: &str| finding(FileIssue::RestoreFailed, "ws", "a", Some(error));
        assert_eq!(
            render_findings(vec![failed("one"), failed("one")]),
            ["finder metadata restore failed: ws:a: one"]
        );
        assert_eq!(
            render_findings(vec![failed("two"), failed("one"), failed("one")]),
            ["finder metadata restore failed: 1 file in ws:\n  a: one\n  a: two"]
        );
    }

    /// Only a FinderInfo read that succeeded can show a copy lacked the flag.
    #[test]
    fn only_a_successful_read_observes_a_missing_alias_flag() {
        let magic = BOOKMARK_MAGIC.as_slice();
        let mut unflagged = alias_finder_info();
        unflagged[8] = 0;
        assert!(observed_without_flag(&Ok(None), magic));
        assert!(observed_without_flag(&Ok(Some(unflagged)), magic));
        assert!(!observed_without_flag(
            &Ok(Some(alias_finder_info())),
            magic
        ));
        assert!(
            !observed_without_flag(&Err(std::io::Error::other("unreadable")), magic),
            "an unreadable attribute observed nothing"
        );
        assert!(!observed_without_flag(&Ok(None), b"plain text"));
    }

    fn alias_finder_info() -> Vec<u8> {
        let mut info = vec![0u8; 32];
        info[..8].copy_from_slice(b"alisMACS");
        info[8] = 0x80;
        info
    }

    fn candidate(ws_name: &str, content: &[u8], is_alias: bool) -> Candidate {
        Candidate {
            ws_name: ws_name.to_string(),
            finder_info: is_alias.then(alias_finder_info),
            resource_fork: None,
            content_hash: blake3::hash(content),
            is_alias,
        }
    }

    fn resource_fork_round_trip(size: usize) {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("fork.bin");
        let content = b"data fork\n";
        std::fs::write(&path, content).unwrap();
        let mut expected = vec![0; size];
        blake3::Hasher::new()
            .update(b"resource fork round trip")
            .finalize_xof()
            .fill(&mut expected);
        set_xattr(&path, RESOURCE_FORK_XATTR, &expected).unwrap();
        let fork_path = path.join("..namedfork/rsrc");
        assert_eq!(std::fs::read(&fork_path).unwrap(), expected);

        let target = FileTarget::unguarded("ws", tmp.path());
        let mut guard = empty_guard(&[]);
        guard.capture_file(&target, "fork.bin");

        // jj materializes by removing the old file and creating a fresh one.
        std::fs::remove_file(&path).unwrap();
        let mut rewritten = std::fs::File::create_new(&path).unwrap();
        std::io::Write::write_all(&mut rewritten, content).unwrap();
        assert_eq!(get_xattr(&path, RESOURCE_FORK_XATTR).unwrap(), None);

        let report = guard.restore_paths(&[target]).finish();
        assert!(report.warnings.is_empty(), "{report:?}");
        assert!(report.involved_failures.is_empty(), "{report:?}");
        // Independent oracle: an ordinary read of the named fork, not the
        // xattr helper whose truncation this test must catch.
        let actual = std::fs::read(&fork_path).unwrap();
        assert_eq!(actual.len(), expected.len(), "restored fork length");
        assert_eq!(actual, expected, "restored fork bytes");
    }

    #[test]
    fn resource_fork_round_trip_4096_bytes() {
        resource_fork_round_trip(4096);
    }

    #[test]
    fn resource_fork_round_trip_4097_bytes() {
        resource_fork_round_trip(4097);
    }

    #[test]
    fn resource_fork_round_trip_100_kib() {
        resource_fork_round_trip(100 * 1024);
    }

    #[test]
    fn resource_fork_round_trip_with_an_open_writer_and_stale_size_probe() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("fork.bin");
        let content = b"data fork\n";
        std::fs::write(&path, content).unwrap();
        let mut expected = vec![0; 100 * 1024];
        blake3::Hasher::new()
            .update(b"resource fork with an open writer")
            .finalize_xof()
            .fill(&mut expected);
        set_xattr(&path, RESOURCE_FORK_XATTR, &expected[..4096]).unwrap();
        let fork_path = path.join("..namedfork/rsrc");
        let mut writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&fork_path)
            .unwrap();
        std::io::Write::write_all(&mut writer, &expected[4096..]).unwrap();

        // Opening the data file after this extension can still yield a 4096
        // byte xattr size probe until the named-fork writer is closed.
        let target = FileTarget::unguarded("ws", tmp.path());
        let mut guard = empty_guard(&[]);
        guard.capture_file(&target, "fork.bin");
        drop(writer);

        std::fs::remove_file(&path).unwrap();
        let mut rewritten = std::fs::File::create_new(&path).unwrap();
        std::io::Write::write_all(&mut rewritten, content).unwrap();
        let report = guard.restore_paths(&[target]).finish();
        let actual = std::fs::read(&fork_path).unwrap();
        assert!(
            actual == expected,
            "restored {} of {} bytes with an open named-fork writer: {report:?}",
            actual.len(),
            expected.len()
        );
    }

    fn new_resource_fork_with_open_writer() -> (tempfile::TempDir, std::fs::File, Vec<u8>) {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("fork.bin");
        std::fs::write(&path, b"data fork\n").unwrap();
        let mut expected = vec![0; 100 * 1024];
        blake3::Hasher::new()
            .update(b"new resource fork with an open writer")
            .finalize_xof()
            .fill(&mut expected);
        // No pre-existing ResourceFork xattr: until this writer closes, an
        // empty-buffer fgetxattr can report NOATTR despite readable fork data.
        let mut writer = std::fs::File::create(path.join("..namedfork/rsrc")).unwrap();
        std::io::Write::write_all(&mut writer, &expected).unwrap();
        (tmp, writer, expected)
    }

    #[test]
    fn a_new_resource_fork_with_open_writer_is_captured_and_restored() {
        let (tmp, writer, expected) = new_resource_fork_with_open_writer();
        let path = tmp.path().join("fork.bin");
        let target = FileTarget::unguarded("ws", tmp.path());
        let mut guard = empty_guard(&[]);
        guard.capture_file(&target, "fork.bin");
        drop(writer);

        std::fs::remove_file(&path).unwrap();
        let mut rewritten = std::fs::File::create_new(&path).unwrap();
        std::io::Write::write_all(&mut rewritten, b"data fork\n").unwrap();
        let report = guard.restore_paths(&[target]).finish();
        let actual = std::fs::read(path.join("..namedfork/rsrc")).unwrap();
        assert!(
            actual == expected,
            "restored {} of {} bytes from a new fork with an open writer: {report:?}",
            actual.len(),
            expected.len()
        );
    }

    #[test]
    fn a_new_resource_fork_with_open_writer_is_not_overwritten() {
        let (tmp, writer, expected) = new_resource_fork_with_open_writer();
        let path = tmp.path().join("fork.bin");
        let mut cand = candidate("ws", b"data fork\n", false);
        cand.resource_fork = Some(share_resource_fork(b"different captured fork").unwrap());
        let guard = guard_with("fork.bin", vec![cand], true);
        let report = guard
            .restore_paths(&[FileTarget::unguarded("ws", tmp.path())])
            .finish();
        drop(writer);

        let actual = std::fs::read(path.join("..namedfork/rsrc")).unwrap();
        assert!(
            actual == expected,
            "restore must leave a new fork with an open writer byte-identical: {report:?}"
        );
    }

    #[test]
    fn resource_fork_buffer_size_rejects_oversized_forks() {
        // Exercise the boundary without allocating a 256 MiB fixture.
        assert!(resource_fork_buffer_size(MAX_RESOURCE_FORK_SIZE + 1).is_err());
        assert_eq!(
            resource_fork_buffer_size(MAX_RESOURCE_FORK_SIZE).unwrap(),
            MAX_RESOURCE_FORK_SIZE + 1
        );
    }

    /// A skipped fork's warning, as a group of one reports it.
    fn fork_warning(ws: &str, rel: &str, error: ForkCaptureError) -> Option<String> {
        fork_capture_finding(ws, rel, error).map(|found| {
            let warnings = render_findings(vec![found]);
            warnings.into_iter().next().expect("one warning")
        })
    }

    /// The warnings the forks capture skipped will become.
    fn captured_warnings(guard: &XattrGuard) -> Vec<String> {
        render_findings(guard.capture_findings.borrow().clone())
    }

    fn guard_with_fork_limits(limit: usize, budget: usize) -> XattrGuard {
        assert!(limit <= MAX_RESOURCE_FORK_SIZE);
        assert!(budget <= MAX_CAPTURE_RESOURCE_FORK_BYTES);
        let mut guard = empty_guard(&[]);
        guard.resource_fork_limit = limit;
        guard.resource_fork_budget = budget;
        guard
    }

    fn rewrite_without_metadata(path: &Path, content: &[u8]) {
        std::fs::remove_file(path).unwrap();
        let mut file = std::fs::File::create_new(path).unwrap();
        std::io::Write::write_all(&mut file, content).unwrap();
    }

    fn deduplicated_fork_round_trip(hard_link: bool) {
        let (_env, ctx) = repo_with_tracked_files(&["a", "b"]);
        let workspace = jujutsu::assess_default_workspace(&ctx).unwrap();
        let a = workspace.root().join("a");
        let b = workspace.root().join("b");
        if hard_link {
            std::fs::remove_file(&b).unwrap();
            std::fs::hard_link(&a, &b).unwrap();
        }
        let mut expected = vec![0; 5000];
        blake3::Hasher::new()
            .update(b"deduplicated fork")
            .finalize_xof()
            .fill(&mut expected);
        set_xattr(&a, RESOURCE_FORK_XATTR, &expected).unwrap();
        set_xattr(&b, RESOURCE_FORK_XATTR, &expected).unwrap();
        let mut guard = guard_with_fork_limits(8192, 16384);
        let target = FileTarget::guarded(&ctx, &workspace, false);
        guard.capture_file(&target, "a");
        guard.capture_file(&target, "b");
        let first = guard.candidates["a"][0].resource_fork.as_ref().unwrap();
        let second = guard.candidates["b"][0].resource_fork.as_ref().unwrap();
        assert!(
            Arc::ptr_eq(first, second),
            "identical forks must share one allocation"
        );
        assert_eq!(guard.resource_fork_bytes, expected.len(), "charge once");
        for path in [&a, &b] {
            rewrite_without_metadata(path, &std::fs::read(path).unwrap());
        }
        let report = guard.restore(&ctx, std::slice::from_ref(&workspace));
        assert!(report.involved_failures.is_empty(), "{report:?}");
        for path in [&a, &b] {
            assert_eq!(
                std::fs::read(path.join("..namedfork/rsrc")).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn resource_fork_deduplicates_hard_links_and_restores_both() {
        deduplicated_fork_round_trip(true);
    }

    #[test]
    fn resource_fork_deduplicates_separate_files_and_restores_both() {
        deduplicated_fork_round_trip(false);
    }

    #[test]
    fn resource_fork_budget_skips_distinct_values_but_keeps_duplicates_and_finder_info() {
        let dir = tempfile::tempdir().unwrap();
        let content = b"data fork\n";
        let info = alias_finder_info();
        let mut guard = guard_with_fork_limits(8, 4);
        let target = FileTarget::unguarded("ws", dir.path());
        for (name, fork) in [("a", b"abcd"), ("b", b"efgh"), ("c", b"abcd")] {
            let path = dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            set_xattr(&path, FINDER_INFO_XATTR, &info).unwrap();
            set_xattr(&path, RESOURCE_FORK_XATTR, fork).unwrap();
            guard.capture_file(&target, name);
        }
        let skipped = &guard.candidates["b"][0];
        assert!(
            skipped.resource_fork.is_none(),
            "a distinct fork exceeds the budget"
        );
        assert_eq!(skipped.finder_info.as_ref(), Some(&info));
        assert_eq!(skipped.content_hash, blake3::hash(content));
        assert!(skipped.is_alias);
        let first = guard.candidates["a"][0].resource_fork.as_ref().unwrap();
        let duplicate = guard.candidates["c"][0].resource_fork.as_ref().unwrap();
        assert!(
            Arc::ptr_eq(first, duplicate),
            "duplicates remain capturable at the budget"
        );
        assert_eq!(guard.resource_fork_bytes, 4);
        assert_eq!(
            captured_warnings(&guard),
            [
                "resource fork not captured: ws:b (over the capture's total budget); lost if jj rewrote the file"
            ]
        );
        for name in ["a", "b", "c"] {
            rewrite_without_metadata(&dir.path().join(name), content);
        }
        guard.restore_paths(&[target]);
        for name in ["a", "c"] {
            assert_eq!(
                std::fs::read(dir.path().join(name).join("..namedfork/rsrc")).unwrap(),
                b"abcd"
            );
        }
        assert_eq!(
            get_xattr(&dir.path().join("b"), FINDER_INFO_XATTR).unwrap(),
            Some(info)
        );
        assert_eq!(
            get_xattr(&dir.path().join("b"), RESOURCE_FORK_XATTR).unwrap(),
            None
        );
    }

    #[test]
    fn resource_fork_size_limit_warns_and_keeps_finder_info() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big");
        let content = b"data fork\n";
        let info = alias_finder_info();
        std::fs::write(&path, content).unwrap();
        set_xattr(&path, FINDER_INFO_XATTR, &info).unwrap();
        set_xattr(&path, RESOURCE_FORK_XATTR, b"12345").unwrap();
        let mut guard = guard_with_fork_limits(4, 16);
        let target = FileTarget::unguarded("ws", dir.path());
        guard.capture_file(&target, "big");
        let skipped = &guard.candidates["big"][0];
        assert!(skipped.resource_fork.is_none());
        assert_eq!(skipped.finder_info.as_ref(), Some(&info));
        assert_eq!(skipped.content_hash, blake3::hash(content));
        assert!(skipped.is_alias);
        assert_eq!(
            captured_warnings(&guard),
            [
                "resource fork not captured: ws:big (over the per-fork size limit); lost if jj rewrote the file"
            ]
        );
        rewrite_without_metadata(&path, content);
        guard.restore_paths(&[target]);
        assert_eq!(get_xattr(&path, FINDER_INFO_XATTR).unwrap(), Some(info));
        assert_eq!(get_xattr(&path, RESOURCE_FORK_XATTR).unwrap(), None);
    }

    #[test]
    fn resource_fork_allocation_failure_warning_is_typed() {
        assert_eq!(
            fork_warning("ws", "file", ForkCaptureError::AllocationFailed).as_deref(),
            Some(
                "resource fork not captured: ws:file (buffer allocation failed); lost if jj rewrote the file"
            )
        );
        assert!(fork_warning("ws", "file", ForkCaptureError::Read).is_none());
    }

    #[test]
    fn resource_fork_warning_escapes_workspace_and_path() {
        assert_eq!(
            fork_warning("ws\u{1b}\r\n", "file\u{1b}\r\n", ForkCaptureError::Budget).unwrap(),
            "resource fork not captured: ws\\u{1b}\\u{d}\\u{a}:file\\u{1b}\\u{d}\\u{a} (over the capture's total budget); lost if jj rewrote the file"
        );
    }

    #[test]
    fn resource_fork_warning_is_delivered_once_across_create_restore_passes() {
        let (env, ctx) = repo_with_tracked_files(&["big"]);
        let workspace = jujutsu::assess_default_workspace(&ctx).unwrap();
        set_xattr(&workspace.root().join("big"), RESOURCE_FORK_XATTR, b"12345").unwrap();
        let mut guard = guard_with_fork_limits(4, 16);
        guard.capture_file(&FileTarget::guarded(&ctx, &workspace, true), "big");
        let new_root = env.path().join("new");
        env.jj(
            workspace.root(),
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "new",
                new_root.to_str().unwrap(),
            ],
        );
        let destination = ctx
            .assess_workspace("new", jujutsu::WorkspaceRoot::Resolved(&new_root))
            .unwrap()
            .unwrap();
        let report = guard.restore(&ctx, std::slice::from_ref(&workspace));
        assert_eq!(
            report.warnings,
            [
                "resource fork not captured: default:big (over the per-fork size limit); lost if jj rewrote the file"
            ]
        );
        assert_eq!(
            guard.restore_new_workspace(&ctx, &destination).warnings,
            Vec::<String>::new()
        );
        // A create unwind can restore the source a second time.
        assert_eq!(
            guard.restore(&ctx, &[workspace]).warnings,
            Vec::<String>::new()
        );
    }

    #[test]
    fn finder_info_alias_flag_detected() {
        assert!(finder_info_marks_alias(&alias_finder_info()));
    }

    #[test]
    fn finder_info_without_flag_rejected() {
        let mut info = vec![0u8; 32];
        info[..8].copy_from_slice(b"alisMACS");
        assert!(!finder_info_marks_alias(&info));
    }

    #[test]
    fn finder_info_wrong_length_rejected() {
        assert!(!finder_info_marks_alias(b"alisMACS"));
        assert!(!finder_info_marks_alias(&[0x80u8; 64]));
    }

    #[test]
    fn pick_exact_prefers_same_workspace() {
        let cands = vec![
            candidate("other", b"data", true),
            candidate("mine", b"data", true),
        ];
        let hash = blake3::hash(b"data");
        assert_eq!(pick_exact(&cands, "mine", &hash).unwrap().ws_name, "mine");
        assert_eq!(
            pick_exact(&cands, "absent", &hash).unwrap().ws_name,
            "other"
        );
        assert!(pick_exact(&cands, "mine", &blake3::hash(b"else")).is_none());
    }

    #[test]
    fn pick_alias_skips_non_alias_candidates() {
        let cands = vec![candidate("a", b"x", false), candidate("b", b"y", true)];
        assert_eq!(pick_alias(&cands, "a").unwrap().ws_name, "b");
        assert!(pick_alias(&cands[..1], "a").is_none());
    }

    // Restore-rule tests on real files (no jj repo needed): guards are built
    // via struct literals, exercising process_file/apply directly.

    /// An attached workspace over a filesystem-only repo tree, plus a second
    /// context that will refuse it.
    ///
    /// `AssessedWorkspace` is only built by a real assessment, so the tree has
    /// a repo-holding root with a `.jj/repo` directory and a workspace pointing
    /// at it with the relative spelling jj writes. No jj binary is needed.
    ///
    /// The refusing context is `RepoContext::for_test`, which touches no
    /// filesystem and so fails every guarded call. Pairing it with a genuinely
    /// attached handle produces an identity refusal on demand, without a race.
    fn attached_workspace_and_a_context_that_refuses_it()
    -> (tempfile::TempDir, AssessedWorkspace, RepoContext) {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(repo_root.join(".jj").join("repo")).unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join(".jj")).unwrap();
        std::fs::write(ws.join(".jj").join("repo"), b"../../repo/.jj/repo").unwrap();

        let real = RepoContext::anchor_between(&repo_root, &repo_root).unwrap();
        let assessed = real
            .assess_workspace("ws", jujutsu::WorkspaceRoot::Resolved(&ws))
            .expect("the assessment is determinate")
            .expect("the fixture workspace is attached");
        (
            tmp,
            assessed,
            RepoContext::for_test(std::path::PathBuf::from("/nowhere")),
        )
    }

    /// A guard with nothing captured, for driving `capture_file` and `restore`
    /// directly.
    fn empty_guard(involved: &[&str]) -> XattrGuard {
        XattrGuard::empty(true, involved, false)
    }

    /// A per-file identity refusal must survive on the guard, in the channel
    /// the workspace's role calls for.
    ///
    /// Drives `capture_file` directly; the per-file proof inside the full
    /// capture loop is covered by the `set_phase_hook` test below.
    #[test]
    fn a_per_file_identity_refusal_is_retained_in_the_channel_its_role_calls_for() {
        for involved in [false, true] {
            let (_tmp, assessed, refusing) = attached_workspace_and_a_context_that_refuses_it();
            std::fs::write(assessed.root().join("a.txt"), b"content").unwrap();

            let mut guard = empty_guard(if involved { &["ws"] } else { &[] });
            guard.capture_file(
                &FileTarget::guarded(&refusing, &assessed, involved),
                "a.txt",
            );

            let (kept, other) = if involved {
                (&guard.involved_refusals, &guard.capture_refusals)
            } else {
                (&guard.capture_refusals, &guard.involved_refusals)
            };
            assert_eq!(
                kept.len(),
                1,
                "involved={involved}: the refusal must be kept, not dropped"
            );
            assert!(
                other.is_empty(),
                "involved={involved}: and must not also land in the other channel: {other:?}"
            );
            assert!(
                kept[0].contains("ws") && kept[0].contains("a.txt"),
                "a refusal names the workspace and the file it gave up on: {:?}",
                kept[0]
            );
            assert!(
                guard.candidates.is_empty() && guard.hard_links.is_empty(),
                "and nothing was read out of the unproven directory"
            );
        }
    }

    /// A real repository with `files` tracked files, each carrying Finder
    /// metadata so every one is a capture candidate.
    fn repo_with_tracked_files(files: &[&str]) -> (ji_test_support::TestEnv, RepoContext) {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        for name in files {
            let path = root.join(name);
            std::fs::write(&path, format!("content of {name}\n")).unwrap();
            set_xattr(&path, FINDER_INFO_XATTR, &alias_finder_info()).unwrap();
        }
        env.jj(&root, &["commit", "--message", "base"]);
        let root = std::fs::canonicalize(&root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        (env, ctx)
    }

    #[test]
    fn typed_tracking_keeps_finder_eligibility_based_on_disk_metadata() {
        let (env, ctx) = repo_with_tracked_files(&["target"]);
        let path = ctx.root().join("link");
        std::os::unix::fs::symlink("target", &path).unwrap();
        env.jj(ctx.root(), &["status"]);
        let ws = jujutsu::assess_default_workspace(&ctx).unwrap();
        let entries = jujutsu::tracked_files(&ctx, &ws).unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry.path == "link" && entry.file_type == "symlink")
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "regular replacement\n").unwrap();
        set_xattr(&path, FINDER_INFO_XATTR, &alias_finder_info()).unwrap();
        let guard = XattrGuard::capture(&ctx, std::slice::from_ref(&ws), &[], true).unwrap();
        assert!(
            guard.candidates.contains_key("link"),
            "the recorded type must not filter an eligible disk file"
        );
    }

    /// The capture loop proves per file, and a refusal that arrives mid-loop
    /// is recorded rather than ending the capture silently.
    ///
    /// Uses `RepoContext::set_phase_hook`: a workspace broken before capture
    /// begins refuses at the pre-check, which cannot tell "proved per file"
    /// from "proved once at the top".
    #[test]
    fn the_capture_loop_proves_once_per_file_and_records_a_mid_loop_refusal() {
        // Counting run: two files cost exactly two more proofs than none.
        let baseline = {
            let (_env, mut ctx) = repo_with_tracked_files(&[]);
            ctx.set_phase_hook(|_| {});
            let ws = jujutsu::assess_default_workspace(&ctx).unwrap();
            XattrGuard::capture(&ctx, std::slice::from_ref(&ws), &[], true).unwrap();
            ctx.proofs_taken()
        };
        let (_env, mut ctx) = repo_with_tracked_files(&["a.txt", "b.txt"]);
        ctx.set_phase_hook(|_| {});
        let ws = jujutsu::assess_default_workspace(&ctx).unwrap();
        XattrGuard::capture(&ctx, std::slice::from_ref(&ws), &[], true).unwrap();
        // Two per file: `capture_file` makes exactly two pathname lookups,
        // `symlink_metadata` and `open`, and each proves first. Both xattrs and
        // the content are read through the open descriptor.
        //
        // The source-text check in `jujutsu.rs` sees only that the body has no
        // bare `fs::` call; this counts the proofs that actually ran.
        assert_eq!(
            ctx.proofs_taken(),
            baseline + 2 * 2,
            "one proof per pathname lookup, two per file"
        );

        // Breaking run: the last proof of the capture is made to fail, so one
        // file is captured and one is refused, a state no pre-broken workspace
        // can produce.
        let last = ctx.proofs_taken() - 1;
        let (_env2, mut ctx2) = repo_with_tracked_files(&["a.txt", "b.txt"]);
        let root = ctx2.root().to_path_buf();
        ctx2.set_phase_hook(move |n| {
            if n == last {
                // Renamed, not overwritten: the default workspace's `.jj/repo`
                // is a directory, unlike a linked workspace's file pointer.
                let jj = root.join(".jj");
                std::fs::rename(jj.join("repo"), jj.join("repo-moved")).unwrap();
            }
        });
        let ws2 = jujutsu::assess_default_workspace(&ctx2).unwrap();
        let guard = XattrGuard::capture(&ctx2, std::slice::from_ref(&ws2), &[], true).unwrap();

        assert_eq!(
            guard.capture_refusals.len(),
            1,
            "exactly the file whose own proof failed: {:?}",
            guard.capture_refusals
        );
        assert_eq!(
            guard.candidates.len(),
            1,
            "and the file proved before it was still captured"
        );
        let refused = &guard.capture_refusals[0];
        assert!(
            refused.contains("stopped handling Finder metadata"),
            "{refused}"
        );
    }

    /// A failed read answers "could not tell", never "not there".
    ///
    /// The fail-closed branch of [`still_has_finder_metadata`]. `/dev/null` is
    /// a character device, and `fgetxattr` on it fails with `EPERM`.
    ///
    /// Pins the distinction, not the errno: an attribute that cannot be read
    /// must not be reported as absent, because absence lets restore write.
    #[test]
    fn an_unreadable_attribute_is_not_reported_as_absent() {
        let unreadable = std::fs::File::open("/dev/null").expect("open /dev/null");
        assert_eq!(
            still_has_finder_metadata(&unreadable),
            None,
            "a failed read must answer `could not tell`, never `absent`"
        );

        // The control: readable files answer `Some`, so the `None` above comes
        // from the failed read and not from a helper that always answers `None`.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plain");
        std::fs::write(&path, b"x").unwrap();
        let plain = std::fs::File::open(&path).unwrap();
        assert_eq!(still_has_finder_metadata(&plain), Some(false));
        set_xattr(&path, FINDER_INFO_XATTR, &alias_finder_info()).unwrap();
        let marked = std::fs::File::open(&path).unwrap();
        assert_eq!(still_has_finder_metadata(&marked), Some(true));
    }

    /// A file that still carries Finder metadata is left completely alone.
    ///
    /// The rule `docs/xattrs.md` states, for both allowlisted attributes. A
    /// resource fork is positional, so a shorter captured value would overwrite
    /// its head and leave the old tail. Covers surviving forks larger than the
    /// xattr crate's buffer.
    #[test]
    fn a_file_that_still_has_finder_metadata_is_not_written_to() {
        for existing in [vec![0xAAu8; 100], vec![0xCCu8; 16 * 1024]] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a");
            let content = bookmark_content(b"payload");
            std::fs::write(&path, &content).unwrap();
            // A surviving fork and no FinderInfo: the presence check must still
            // see it.
            set_xattr(&path, RESOURCE_FORK_XATTR, &existing).unwrap();

            let mut cand = candidate("ws", &content, false);
            cand.finder_info = None;
            cand.resource_fork = Some(share_resource_fork(&[0xBBu8; 50]).unwrap());
            let guard = guard_with("a", vec![cand], true);

            let warnings = guard
                .restore_paths(&[FileTarget::unguarded("ws", dir.path())])
                .finish()
                .warnings;
            assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

            let back = std::fs::read(path.join("..namedfork/rsrc")).unwrap();
            assert_eq!(
                back,
                existing,
                "a surviving fork must not be overwritten, even in part \
                 (existing len {})",
                existing.len()
            );
        }
    }

    /// The classification the enumeration arm depends on: an identity refusal
    /// is recognizable by type, through the layers that carry it.
    ///
    /// Asserted through `jujutsu::tracked_files`, not only `ensure_workspace`,
    /// because the marker must survive the call the classifier inspects.
    #[test]
    fn an_identity_refusal_is_recognisable_by_type_through_tracked_files() {
        let (_tmp, assessed, refusing) = attached_workspace_and_a_context_that_refuses_it();

        let direct = ctx_refusal(&refusing, &assessed);
        assert!(
            crate::workspace_link::is_identity_refusal(&direct),
            "ensure_workspace's own refusal must carry the marker: {direct:#}"
        );

        let through = match jujutsu::tracked_files(&refusing, &assessed) {
            Ok(files) => panic!("the refusing context must not enumerate: {files:?}"),
            Err(err) => err,
        };
        assert!(
            crate::workspace_link::is_identity_refusal(&through),
            "and must still carry it after the builder propagates it: {through:#}"
        );

        // The negative half, or the classifier would be a constant.
        let unrelated = anyhow::anyhow!("jj file list failed: some unrelated jj problem");
        assert!(!crate::workspace_link::is_identity_refusal(&unrelated));
    }

    fn ctx_refusal(ctx: &RepoContext, ws: &AssessedWorkspace) -> anyhow::Error {
        match ctx.ensure_workspace(ws) {
            Ok(()) => panic!("the refusing context must refuse"),
            Err(err) => err,
        }
    }

    /// One identity change reaches a path through both restore loops, the
    /// candidate scan and the hard-link scan, so the same refusal is produced
    /// twice. `restore` and `restore_new_workspace` both end in `finish`.
    #[test]
    fn a_finished_report_deduplicates_both_channels() {
        let report = RestoreReport {
            warnings: vec!["b".into(), "a".into(), "b".into()],
            involved_failures: vec!["z".into(), "z".into(), "y".into()],
            ..RestoreReport::default()
        }
        .finish();
        assert_eq!(report.warnings, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(
            report.involved_failures,
            vec!["y".to_string(), "z".to_string()]
        );
    }

    #[test]
    fn capture_enumeration_refuses_an_involved_workspace_at_its_own_proof() {
        use crate::workspace_link::test_support::{RefusalMode, repo_tree};

        for mode in RefusalMode::ALL {
            let tmp = tempfile::TempDir::new().unwrap();
            let (root, linked) = repo_tree(tmp.path(), 1);
            let mut ctx = RepoContext::anchor_between(&linked[0], &root).unwrap();
            let ws = ctx
                .assess_workspace("ws0", jujutsu::WorkspaceRoot::Resolved(&linked[0]))
                .unwrap()
                .unwrap();
            let refused = linked[0].clone();
            ctx.set_phase_hook(move |n| {
                if n == 1 {
                    mode.apply(&refused);
                }
            });
            let error = XattrGuard::capture(&ctx, &[ws], &["ws0"], true)
                .err()
                .expect("the involved workspace's enumeration proof must abort capture");
            assert_eq!(ctx.proofs_taken(), 2, "{mode:?}: {error:#}");
            assert!(format!("{error:#}").contains("ws0"), "{error:#}");
        }
    }

    /// The aggregated abort stays in the typed channel: a consumer that asks
    /// `is_identity_refusal` must not read it as an ordinary failure. Two
    /// involved workspaces exercise the join, and the rendering is pinned so
    /// typing it cannot change what the user sees.
    #[test]
    fn capture_aggregates_involved_refusals_as_one_identity_refusal() {
        use crate::workspace_link::test_support::{RefusalMode, repo_tree};

        for mode in RefusalMode::ALL {
            let tmp = tempfile::TempDir::new().unwrap();
            let (root, linked) = repo_tree(tmp.path(), 2);
            let mut ctx = RepoContext::anchor_between(&linked[0], &root).unwrap();
            let workspaces: Vec<_> = ["ws0", "ws1"]
                .into_iter()
                .zip(&linked)
                .map(|(name, path)| {
                    ctx.assess_workspace(name, jujutsu::WorkspaceRoot::Resolved(path))
                        .unwrap()
                        .unwrap()
                })
                .collect();
            let refused = linked;
            // After both pre-checks pass, so each enumeration proof refuses.
            ctx.set_phase_hook(move |n| {
                if n == 2 {
                    for path in &refused {
                        mode.apply(path);
                    }
                }
            });
            let error = XattrGuard::capture(&ctx, &workspaces, &["ws0", "ws1"], true)
                .err()
                .expect("both involved workspaces' enumeration proofs must abort capture");
            assert_eq!(ctx.proofs_taken(), 4, "{mode:?}: {error:#}");

            let expected = workspaces
                .iter()
                .map(|ws| match jujutsu::tracked_files(&ctx, ws) {
                    Ok(files) => panic!("{mode:?}: the refused workspace enumerated: {files:?}"),
                    Err(err) => capture_refusal(ws, &err),
                })
                .collect::<Vec<_>>()
                .join("; ");
            assert!(
                crate::workspace_link::is_identity_refusal(&error),
                "{mode:?}: the aggregate must be typed: {error:#}"
            );
            assert_eq!(format!("{error}"), expected, "{mode:?}");
            assert_eq!(format!("{error:#}"), expected, "{mode:?}");
            assert_eq!(
                error.chain().map(ToString::to_string).collect::<Vec<_>>(),
                vec![expected],
                "{mode:?}"
            );
        }
    }

    #[test]
    fn capture_warns_on_an_ordinary_enumeration_failure_after_successful_proofs() {
        let (_env, mut ctx) = repo_with_tracked_files(&[]);
        let ws = ctx
            .assess_workspace("default", jujutsu::WorkspaceRoot::Resolved(ctx.root()))
            .unwrap()
            .unwrap();
        let working_copy = ctx.root().join(".jj/working_copy");
        ctx.set_phase_hook(move |n| {
            if n == 1 {
                std::fs::rename(&working_copy, working_copy.with_extension("retained")).unwrap();
            }
        });
        let guard = XattrGuard::capture(&ctx, &[ws], &["default"], true)
            .expect("an ordinary enumeration failure must leave capture best-effort");
        assert_eq!(ctx.proofs_taken(), 2, "both identity proofs passed");
        let report = guard.restore(&ctx, &[]);
        assert_eq!(report.warnings.len(), 1, "{report:?}");
        assert!(report.warnings[0].contains("default"), "{report:?}");
        assert!(report.involved_failures.is_empty(), "{report:?}");
    }

    /// An identity refusal on a workspace the operation is about stops the
    /// operation; the same state on a bystander does not.
    ///
    /// Capture runs before anything is mutated, so "fatal" here means `Err`,
    /// unlike restore, which runs afterwards and can only report.
    #[test]
    fn capture_aborts_for_an_involved_workspace_and_warns_for_a_bystander() {
        let (_tmp, assessed, refusing) = attached_workspace_and_a_context_that_refuses_it();
        let only = std::slice::from_ref(&assessed);

        // Matched rather than `expect_err`, which would need `XattrGuard: Debug`
        // and so a `Debug` on every captured blob it holds.
        let Err(err) = XattrGuard::capture(&refusing, only, &["ws"], true) else {
            panic!("an involved workspace that stopped being ours must abort");
        };
        let text = format!("{err:#}");
        assert!(
            text.contains("input to this operation") && text.contains("ws"),
            "the abort must say which workspace and why: {text}"
        );

        let guard = XattrGuard::capture(&refusing, only, &[], true)
            .expect("a bystander in the same state must not abort the operation");
        let report = guard.restore(&refusing, &[]);
        assert_eq!(
            report.warnings.len(),
            1,
            "the bystander's refusal is still reported: {report:?}"
        );
        assert!(report.involved_failures.is_empty(), "{report:?}");
    }

    /// The same split on the restore side, where it cannot abort.
    ///
    /// Restore runs after the mutation, so an involved refusal goes to
    /// `involved_failures`, which callers raise as a post-operation error.
    #[test]
    fn restore_routes_an_identity_refusal_by_role() {
        let (_tmp, assessed, refusing) = attached_workspace_and_a_context_that_refuses_it();
        let only = std::slice::from_ref(&assessed);

        let report = empty_guard(&[]).restore(&refusing, only);
        assert_eq!(report.warnings.len(), 1, "{report:?}");
        assert!(report.involved_failures.is_empty(), "{report:?}");

        let report = empty_guard(&["ws"]).restore(&refusing, only);
        assert!(report.warnings.is_empty(), "{report:?}");
        assert_eq!(
            report.involved_failures.len(),
            1,
            "an involved workspace's refusal is not an advisory: {report:?}"
        );
        assert!(report.involved_failures[0].contains("did not restore"));

        // The new workspace is involved by definition, not by name lookup: it
        // did not exist when `involved` was recorded at capture time.
        let report = empty_guard(&[]).restore_new_workspace(&refusing, &assessed);
        assert!(report.warnings.is_empty(), "{report:?}");
        assert_eq!(report.involved_failures.len(), 1, "{report:?}");
    }

    /// A guard holding `cands` for `rel`. An empty `cands` still makes `rel` a
    /// candidate path, so `restore_paths` visits it.
    fn guard_with(rel: &str, cands: Vec<Candidate>, restore_enabled: bool) -> XattrGuard {
        let mut guard = XattrGuard::empty(restore_enabled, &[], false);
        guard.candidates.insert(rel.to_string(), cands);
        guard
    }

    /// [`guard_with`], where capture saw the copies in `seen` as bookmark data
    /// without the alias flag.
    fn guard_with_unflagged(rel: &str, cands: Vec<Candidate>, seen_in: &[&str]) -> XattrGuard {
        let mut guard = guard_with(rel, cands, true);
        guard
            .unflagged_aliases
            .insert(rel.to_string(), seen(seen_in));
        guard
    }

    fn bookmark_content(payload: &[u8]) -> Vec<u8> {
        let mut content = BOOKMARK_MAGIC.to_vec();
        content.extend_from_slice(payload);
        content
    }

    #[test]
    fn restore_applies_finder_info_on_exact_content_match() {
        let dir = tempfile::tempdir().unwrap();
        let content = bookmark_content(b"payload");
        std::fs::write(dir.path().join("a"), &content).unwrap();
        let guard = guard_with("a", vec![candidate("ws", &content, true)], true);
        let warnings = guard
            .restore_paths(&[FileTarget::unguarded("ws", dir.path())])
            .finish()
            .warnings;
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        let info = get_xattr(&dir.path().join("a"), FINDER_INFO_XATTR)
            .unwrap()
            .unwrap();
        assert!(finder_info_marks_alias(&info));
    }

    #[test]
    fn restore_applies_flag_only_on_retargeted_bookmark() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), bookmark_content(b"new-target")).unwrap();
        let mut cand = candidate("ws", &bookmark_content(b"old-target"), true);
        cand.resource_fork = Some(share_resource_fork(b"stale fork").unwrap());
        let guard = guard_with("a", vec![cand], true);
        let warnings = guard
            .restore_paths(&[FileTarget::unguarded("ws", dir.path())])
            .finish()
            .warnings;
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        let path = dir.path().join("a");
        assert!(finder_info_marks_alias(
            &get_xattr(&path, FINDER_INFO_XATTR).unwrap().unwrap()
        ));
        assert_eq!(get_xattr(&path, RESOURCE_FORK_XATTR).unwrap(), None);
    }

    #[test]
    fn restore_leaves_plain_replacement_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"plain text now").unwrap();
        let guard = guard_with(
            "a",
            vec![candidate("ws", &bookmark_content(b"old"), true)],
            true,
        );
        let warnings = guard
            .restore_paths(&[FileTarget::unguarded("ws", dir.path())])
            .finish()
            .warnings;
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(
            get_xattr(&dir.path().join("a"), FINDER_INFO_XATTR).unwrap(),
            None
        );
    }

    #[test]
    fn restore_disabled_warns_instead_of_writing() {
        let dir = tempfile::tempdir().unwrap();
        let content = bookmark_content(b"payload");
        std::fs::write(dir.path().join("a"), &content).unwrap();
        let guard = guard_with("a", vec![candidate("ws", &content, true)], false);
        let warnings = guard
            .restore_paths(&[FileTarget::unguarded("ws", dir.path())])
            .finish()
            .warnings;
        assert_eq!(warnings.len(), 1, "got: {warnings:?}");
        assert!(
            warnings[0].contains("preserve-finder-xattrs = false"),
            "got: {warnings:?}"
        );
        assert_eq!(
            get_xattr(&dir.path().join("a"), FINDER_INFO_XATTR).unwrap(),
            None
        );
    }

    #[test]
    fn restore_skips_file_with_existing_finder_info() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, bookmark_content(b"payload")).unwrap();
        let mut user_set = alias_finder_info();
        user_set[9] = 0x01; // distinguishable from the captured value
        set_xattr(&path, FINDER_INFO_XATTR, &user_set).unwrap();
        let guard = guard_with(
            "a",
            vec![candidate("ws", &bookmark_content(b"payload"), true)],
            true,
        );
        let warnings = guard
            .restore_paths(&[FileTarget::unguarded("ws", dir.path())])
            .finish()
            .warnings;
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(
            get_xattr(&path, FINDER_INFO_XATTR).unwrap().unwrap(),
            user_set
        );
    }

    #[test]
    fn orphan_bookmark_data_warns() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), bookmark_content(b"payload")).unwrap();
        let guard = guard_with("a", Vec::new(), true);
        let warnings = guard
            .restore_paths(&[FileTarget::unguarded("ws", dir.path())])
            .finish()
            .warnings;
        assert_eq!(warnings.len(), 1, "got: {warnings:?}");
        assert!(warnings[0].contains("alias flag lost"), "got: {warnings:?}");
    }

    const STRIPPED_IN_DEFAULT: &str = "finder alias: feat:a has bookmark data but no alias flag; \
                                       the copy in default was already stripped, so there was none \
                                       to restore (see docs/xattrs.md)";

    /// Restore `cand`, an exact copy of `content`, into a fresh `feat` file,
    /// with `default`'s copy observed as unflagged when `observed`.
    fn restore_exact(
        cand: Candidate,
        content: &[u8],
        observed: bool,
    ) -> (tempfile::TempDir, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), content).unwrap();
        let guard = if observed {
            guard_with_unflagged("a", vec![cand], &["default"])
        } else {
            guard_with("a", vec![cand], true)
        };
        let warnings = guard
            .restore_paths(&[FileTarget::unguarded("feat", dir.path())])
            .finish()
            .warnings;
        (dir, warnings)
    }

    /// An exact match whose copy had FinderInfo without the alias flag (a
    /// label, say) gets that FinderInfo back and is still a broken alias.
    #[test]
    fn an_exact_match_with_flagless_finder_info_restores_it_and_warns() {
        let content = bookmark_content(b"payload");
        let mut labeled = alias_finder_info();
        labeled[8] = 0;
        labeled[9] = 0x0e;
        let mut cand = candidate("default", &content, false);
        cand.finder_info = Some(labeled.clone());
        let (dir, warnings) = restore_exact(cand, &content, true);
        assert_eq!(warnings, [STRIPPED_IN_DEFAULT]);
        assert_eq!(
            get_xattr(&dir.path().join("a"), FINDER_INFO_XATTR).unwrap(),
            Some(labeled),
            "the metadata the copy had still comes back"
        );
    }

    #[test]
    fn an_exact_match_with_only_a_fork_restores_it_and_warns() {
        let content = bookmark_content(b"payload");
        let mut cand = candidate("default", &content, false);
        cand.resource_fork = Some(share_resource_fork(b"a fork").unwrap());
        let (dir, warnings) = restore_exact(cand, &content, true);
        assert_eq!(warnings, [STRIPPED_IN_DEFAULT]);
        assert_eq!(
            std::fs::read(dir.path().join("a").join("..namedfork/rsrc")).unwrap(),
            b"a fork"
        );
    }

    /// Without an observation, ji does not claim the copy lacked the flag.
    #[test]
    fn an_unflagged_exact_match_nothing_observed_says_the_flag_was_lost() {
        let content = bookmark_content(b"payload");
        let mut cand = candidate("default", &content, false);
        cand.resource_fork = Some(share_resource_fork(b"a fork").unwrap());
        let (_dir, warnings) = restore_exact(cand, &content, false);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("alias flag lost"), "{warnings:?}");
    }

    /// The case `ji new` reported as lost: no candidate at all, and a source
    /// copy capture saw as bookmark data without the flag.
    #[test]
    fn bookmark_data_whose_source_copy_was_unflagged_is_already_stripped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), bookmark_content(b"payload")).unwrap();
        let guard = guard_with_unflagged("a", Vec::new(), &["default"]);
        let warnings = guard
            .restore_paths(&[FileTarget::unguarded("feat", dir.path())])
            .finish()
            .warnings;
        assert_eq!(warnings, [STRIPPED_IN_DEFAULT]);
    }

    /// `capture_source` observes every tracked file of the source; the
    /// protection-phase `capture` observes only files carrying metadata.
    #[test]
    fn capture_source_observes_files_without_metadata_and_capture_does_not() {
        let names = ["alias", "flagless", "fork-only", "no-meta", "plain"];
        let (_env, ctx) = repo_with_tracked_files(&names);
        let mut unflagged = alias_finder_info();
        unflagged[8] = 0;
        for name in names {
            let path = ctx.root().join(name);
            let content = if name == "plain" {
                b"plain\n".to_vec()
            } else {
                bookmark_content(name.as_bytes())
            };
            rewrite_without_metadata(&path, &content);
            match name {
                "alias" => set_xattr(&path, FINDER_INFO_XATTR, &alias_finder_info()).unwrap(),
                "flagless" => set_xattr(&path, FINDER_INFO_XATTR, &unflagged).unwrap(),
                "fork-only" => set_xattr(&path, RESOURCE_FORK_XATTR, b"a fork").unwrap(),
                _ => {}
            }
        }
        let ws = jujutsu::assess_default_workspace(&ctx).unwrap();
        let observed = |guard: &XattrGuard| {
            guard
                .unflagged_aliases
                .iter()
                .map(|(rel, seen_in)| (rel.clone(), seen_in.clone()))
                .collect::<Vec<_>>()
        };
        let in_default = |rel: &str| (rel.to_string(), seen(&["default"]));

        let guard = XattrGuard::capture_source(&ctx, &ws, true).unwrap();
        assert_eq!(
            observed(&guard),
            [
                in_default("flagless"),
                in_default("fork-only"),
                in_default("no-meta")
            ]
        );
        let guard = XattrGuard::capture(&ctx, std::slice::from_ref(&ws), &[], true).unwrap();
        assert_eq!(
            observed(&guard),
            [in_default("flagless"), in_default("fork-only")],
            "the protection-phase capture reads only files that carry metadata"
        );
    }

    /// The extra read `capture_source` makes goes through the descriptor
    /// `open` returned, so a file with no metadata still costs two proofs.
    #[test]
    fn capture_source_proves_twice_per_file_including_files_without_metadata() {
        let proofs = |files: &[&str]| {
            let (_env, mut ctx) = repo_with_tracked_files(files);
            for name in files {
                rewrite_without_metadata(&ctx.root().join(name), b"plain\n");
            }
            ctx.set_phase_hook(|_| {});
            let ws = jujutsu::assess_default_workspace(&ctx).unwrap();
            XattrGuard::capture_source(&ctx, &ws, true).unwrap();
            ctx.proofs_taken()
        };
        assert_eq!(proofs(&["a.txt", "b.txt"]), proofs(&[]) + 2 * 2);
    }
}
