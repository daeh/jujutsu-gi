//! Hook approval gate.
//!
//! `.config/ji.toml` is checked into the repository and its `[pre-start]` /
//! `[post-start]` entries run arbitrary shell. This module is what stands
//! between a cloned repository and that shell running: a hook command executes
//! only after the user has seen its exact pre-expansion template and
//! approved it for this repository.
//!
//! Three properties do the work:
//!
//! - The key is the exact template. Editing a hook, by even one character,
//!   invalidates the approval and re-prompts. There are no digests anywhere in
//!   the contract; templates are compared verbatim.
//! - Approval precedes every mutation. A refusal leaves the repository
//!   untouched, so there is no interaction with the creation unwind at all.
//! - What crosses the mutation boundary is the approved plan itself
//!   ([`ApprovedHookPlan`]), not a set of approved names. A list of names
//!   would not stop later code re-reading the configuration and running
//!   something the user never saw.
//!
//! Everything else fails closed: a malformed store, a store ji cannot read, a
//! repository path that is not valid UTF-8, a store file or directory with
//! permissions that would let another local user rewrite it.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::workspace_link::RepoContext;

/// Environment variable overriding the store location. Tests set it so they
/// never touch the real one.
pub const APPROVALS_PATH_ENV: &str = "JI_APPROVALS_PATH";

/// Which hook phase a command belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    PreStart,
    PostStart,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::PreStart => "pre-start",
            Self::PostStart => "post-start",
        }
    }
}

/// One configured hook, frozen before expansion.
///
/// The template is what the user reads and what the store keys on, so it is
/// deliberately the *unexpanded* text: expanding first would key approvals on
/// values that change per workspace, and re-prompt for every new workspace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct HookCommand {
    pub phase: Phase,
    pub name: String,
    pub template: String,
}

impl HookCommand {
    /// `phase/name`, escaped for display.
    ///
    /// The name is a key in the repository's checked-in `.config/ji.toml`, so
    /// it is exactly as untrusted as the template beside it: a TOML basic
    /// string admits ``, and an approval prompt is the last place to let
    /// a repository repaint the terminal. Every use of this is a display use;
    /// nothing keys on it.
    pub fn label(&self) -> String {
        render_line(&format!("{}/{}", self.phase.label(), self.name))
    }
}

/// Every hook a creation would run, in execution order, frozen at config load.
pub fn configured_hooks(config: &Config) -> Vec<HookCommand> {
    let pre = config.pre_start.iter().map(|(name, template)| HookCommand {
        phase: Phase::PreStart,
        name: name.clone(),
        template: template.clone(),
    });
    let post = config
        .post_start
        .iter()
        .map(|(name, template)| HookCommand {
            phase: Phase::PostStart,
            name: name.clone(),
            template: template.clone(),
        });
    pre.chain(post).collect()
}

/// The approved batch, carried across the mutation boundary and executed from.
///
/// Construct it only through [`gate`] or [`revalidate`], both of which prove
/// every entry approved. `phase_map` reproduces the shape `hooks::run_*`
/// consumes, from the approved templates rather than from the configuration,
/// which is the point of the type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApprovedHookPlan {
    entries: Vec<HookCommand>,
}

impl ApprovedHookPlan {
    pub fn entries(&self) -> &[HookCommand] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The `name -> template` map for one phase.
    ///
    /// Every occurrence is retained: deduplication happens when deciding what
    /// to *ask* about, never when deciding what to run.
    pub fn phase_map(&self, phase: Phase) -> BTreeMap<String, String> {
        self.entries
            .iter()
            .filter(|e| e.phase == phase)
            .map(|e| (e.name.clone(), e.template.clone()))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Repository identity
// ---------------------------------------------------------------------------

/// The approval key for a repository: its canonical root path.
///
/// Not a remote URL. `jj git remote list` is human-formatted with no template
/// option (jj 0.48.0, `cli/src/commands/git/remote/list.rs:27-29`), emitting
/// `<no URL>` and `name fetch-url (push: …)` forms
/// (jj 0.48.0, `cli/src/commands/git/remote/list.rs:45-68`)
/// that cannot be parsed unambiguously, and a misparse there would silently
/// share one repository's approvals with another. Path identity costs one
/// prompt per clone and involves no `jj git` call at all.
///
/// A path that is not valid UTF-8 fails closed rather than being encoded: the
/// store is a TOML table keyed by this string, and a reversible byte encoding
/// is a subsystem this gate does not need.
///
/// The key is a canonical path string, not a `DirIdentity`, because it has to
/// stay byte-stable across runs (`identity_is_the_canonical_repository_path`
/// pins it). It is computed only on a root `ctx` has just re-proved, so the
/// lookup never runs under a repository that is no longer ours.
pub fn repo_identity(ctx: &RepoContext) -> Result<String> {
    ctx.ensure_current()?;
    let repo_root = ctx.root();
    let canonical = repo_root
        .canonicalize()
        .with_context(|| format!("resolving repository path {}", repo_root.display()))?;
    identity_from_canonical(&canonical)
}

/// The UTF-8 half of [`repo_identity`], split out because macOS will not let a
/// test create a non-UTF-8 filename to exercise it through the filesystem.
fn identity_from_canonical(canonical: &Path) -> Result<String> {
    canonical.to_str().map(str::to_string).with_context(|| {
        format!(
            "repository path {} is not valid UTF-8, so hook approvals cannot be keyed to it",
            canonical.display()
        )
    })
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// Approved templates, per repository.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Approvals {
    #[serde(default)]
    projects: BTreeMap<String, ApprovedProject>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ApprovedProject {
    #[serde(
        default,
        rename = "approved-commands",
        skip_serializing_if = "Vec::is_empty"
    )]
    approved_commands: Vec<String>,
}

impl Approvals {
    /// Whether this repository has approved this exact template.
    pub fn is_approved(&self, identity: &str, template: &str) -> bool {
        self.projects
            .get(identity)
            .is_some_and(|p| p.approved_commands.iter().any(|c| c == template))
    }

    /// Add templates to a repository's approvals, keeping them sorted and unique.
    pub fn approve(&mut self, identity: &str, templates: impl IntoIterator<Item = String>) {
        let project = self.projects.entry(identity.to_string()).or_default();
        for template in templates {
            if !project.approved_commands.contains(&template) {
                project.approved_commands.push(template);
            }
        }
        project.approved_commands.sort();
    }

    /// Drop a repository's approvals entirely. Returns whether anything went.
    pub fn remove(&mut self, identity: &str) -> bool {
        self.projects.remove(identity).is_some()
    }

    /// Every repository and its approved templates, in identity order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &[String])> {
        self.projects
            .iter()
            .map(|(id, p)| (id.as_str(), p.approved_commands.as_slice()))
    }
}

/// Where the store lives: `$JI_APPROVALS_PATH`, else
/// `${XDG_CONFIG_HOME:-~/.config}/ji/approvals.toml`.
pub fn store_path() -> Result<PathBuf> {
    if let Ok(path) = std::env::var(APPROVALS_PATH_ENV)
        && !path.is_empty()
    {
        return Ok(PathBuf::from(path));
    }
    let dir = if let Some(xdg) = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
    {
        PathBuf::from(xdg)
    } else {
        let home = std::env::var("HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .context(
                "cannot locate the hook-approvals store: neither XDG_CONFIG_HOME nor HOME is set",
            )?;
        PathBuf::from(home).join(".config")
    };
    Ok(dir.join("ji").join("approvals.toml"))
}

/// Read the store, failing closed on anything ji cannot vouch for.
///
/// A store that is absent is simply empty; that is the first-run case, not a
/// failure. A store that exists but is malformed, unreadable, owned by someone
/// else, or writable by group or world is an error: the file exists so that
/// nothing but this user can decide what runs.
pub fn load(path: &Path) -> Result<Approvals> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Approvals::default()),
        Err(e) => {
            return Err(e).with_context(|| format!("reading {}", path.display()));
        }
    };
    check_file_security(path, &meta)?;
    if let Some(parent) = path.parent()
        && let Ok(dir_meta) = fs::metadata(parent)
    {
        check_dir_security(parent, &dir_meta)?;
    }
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| {
        format!(
            "{} is not a readable approvals file. \
             Inspect it, or remove it to re-approve this repository's hooks from scratch",
            path.display()
        )
    })
}

/// Ownership and mode rules for the store file.
fn check_file_security(path: &Path, meta: &fs::Metadata) -> Result<()> {
    anyhow::ensure!(
        meta.is_file(),
        "{} is not a regular file; hook approvals will not be read from it",
        path.display()
    );
    let uid = rustix::process::getuid().as_raw();
    anyhow::ensure!(
        meta.uid() == uid,
        "{} is owned by uid {} rather than by you (uid {uid}). \
         Move it aside and re-approve this repository's hooks",
        path.display(),
        meta.uid()
    );
    let mode = meta.permissions().mode() & 0o777;
    anyhow::ensure!(
        mode.trailing_zeros() >= 6,
        "{} is mode {mode:04o}; the hook-approvals file must be readable and writable by you \
         only. Run `chmod 600 {}`",
        path.display(),
        path.display()
    );
    Ok(())
}

/// Ownership and mode rules for the directory holding the store.
///
/// Deliberately narrower than the file's rule: an existing `ji/` config
/// directory is legitimately `0755`, and rejecting it for being readable would
/// break current installations for no security gain. What matters is that
/// nobody else can *replace* the file, so only group/world write is refused.
fn check_dir_security(path: &Path, meta: &fs::Metadata) -> Result<()> {
    let uid = rustix::process::getuid().as_raw();
    anyhow::ensure!(
        meta.uid() == uid,
        "{} is owned by uid {} rather than by you (uid {uid}); \
         hook approvals stored there cannot be trusted",
        path.display(),
        meta.uid()
    );
    let mode = meta.permissions().mode() & 0o777;
    anyhow::ensure!(
        mode & 0o022 == 0,
        "{} is mode {mode:04o} — group- or world-writable, so another local user could replace \
         the hook-approvals file. Run `chmod go-w {}`",
        path.display(),
        path.display()
    );
    Ok(())
}

/// Write the store atomically, under the lock, at mode 0600.
///
/// Creating the `ji/` directory ourselves means creating it `0700`; an existing
/// one is checked, never chmod-ed, and the shared XDG parent is never touched
/// at all.
pub fn save(approvals: &Approvals, path: &Path) -> Result<()> {
    ensure_store_dir(path)?;
    let _lock = Lock::acquire(path)?;
    write_locked(approvals, path)
}

/// The write itself, with the lock already held.
///
/// Split from [`save`] because flock is per open file description: a second
/// `Lock::acquire` in the same process opens a second description and blocks
/// on the first, which is a deadlock rather than a no-op.
fn write_locked(approvals: &Approvals, path: &Path) -> Result<()> {
    use std::io::Write as _;

    let text = toml::to_string_pretty(approvals).context("serializing hook approvals")?;
    let tmp = path.with_extension("toml.tmp");

    // Owner-only from the moment the inode exists. Writing first and chmod-ing
    // afterwards would leave a window at `0666 & !umask`: the store directory
    // may be `0755` (`check_dir_security` permits it), so under a
    // group-writable umask another local user could open the temp file then,
    // and that descriptor stays writable through the rename because
    // permissions are checked at open time.
    //
    // A leftover `.tmp` is residue from a run that died between create and
    // rename; the exclusive lock is held, so no concurrent writer owns it.
    // Clear it, then `create_new` guarantees we write through the file we just
    // made, with the mode we asked for.
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("clearing the stale {}", tmp.display()));
        }
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    file.write_all(text.as_bytes())
        .with_context(|| format!("writing {}", tmp.display()))?;
    drop(file);

    // `mode()` is the `open(2)` argument, so the umask still subtracts from it:
    // asking for 0600 under `umask 0422` yields a write-only 0200 store that the
    // next run cannot read, so set the mode explicitly as well. This chmod is
    // safe because `mode(0o600)` already kept the file from ever being more
    // permissive than 0600; it only adds back owner bits the umask removed.
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("securing {}", tmp.display()))?;

    fs::rename(&tmp, path).with_context(|| format!("replacing {} atomically", path.display()))?;
    Ok(())
}

/// Make sure the directory holding the store exists and is ji's to write in.
///
/// A directory ji creates is `0700`. One that already exists is checked and
/// never chmod-ed, and the shared XDG parent above it is not touched at all.
fn ensure_store_dir(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .context("the approvals path has no parent directory")?;
    match fs::metadata(parent) {
        Ok(meta) => check_dir_security(parent, &meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("securing {}", parent.display()))
        }
        Err(e) => Err(e).with_context(|| format!("inspecting {}", parent.display())),
    }
}

/// An exclusive advisory lock over the store, held on a separate stable
/// file.
///
/// Locking `approvals.toml` itself would not work: the save replaces that path,
/// so a concurrent process holding a lock on the old inode would be guarding a
/// file nobody reads any more.
struct Lock {
    file: fs::File,
}

/// Whether there is a terminal to run the approval prompt on.
///
/// Both ends are required. The prompt writes to stderr and reads stdin, so with
/// stdin a terminal and stderr redirected the question lands in the redirect
/// while the read waits, a hang with no visible cause. Requiring both turns
/// that into the ordinary non-interactive refusal, which says what to do.
pub fn can_prompt() -> bool {
    use std::io::IsTerminal as _;
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// How long to wait for the approvals lock before giving up.
///
/// The critical section is a read, an edit and a rename, so anything near this
/// long means the holder is wedged rather than busy. Waiting forever would hang
/// `ji new` at the approval gate with no output and no way to tell why.
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// How often to retry while waiting for the lock.
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(50);

impl Lock {
    fn acquire(store: &Path) -> Result<Self> {
        Self::acquire_within(store, LOCK_TIMEOUT)
    }

    /// [`Lock::acquire`] with the deadline supplied, so a test can assert the
    /// timeout fires without waiting out the production one.
    fn acquire_within(store: &Path, timeout: Duration) -> Result<Self> {
        let path = store.with_extension("lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("opening the approvals lock {}", path.display()))?;

        // Poll a non-blocking lock rather than blocking in the kernel: std's
        // `File::lock` (like the `flock(2)` it calls on macOS) offers no
        // timeout, and bounding the wait needs no thread this way.
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(fs::TryLockError::WouldBlock) => {
                    // Checked after the attempt, so a lock that frees just past
                    // the deadline is still taken rather than refused. The
                    // deadline bounds how long ji waits, not how precisely it
                    // gives up.
                    anyhow::ensure!(
                        Instant::now() < deadline,
                        "another process has held the approvals lock {} for over {} seconds. \
                         If nothing else is using ji, delete that file and try again.",
                        path.display(),
                        timeout.as_secs()
                    );
                    std::thread::sleep(LOCK_POLL_INTERVAL);
                }
                Err(fs::TryLockError::Error(e)) => {
                    return Err(e).with_context(|| format!("locking {}", path.display()));
                }
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Read the store, modify it, and write it back while holding the lock.
pub fn update(path: &Path, edit: impl FnOnce(&mut Approvals)) -> Result<()> {
    ensure_store_dir(path)?;
    let _lock = Lock::acquire(path)?;
    let mut approvals = load(path)?;
    edit(&mut approvals);
    write_locked(&approvals, path)
}

// ---------------------------------------------------------------------------
// The gate
// ---------------------------------------------------------------------------

/// What the gate decided.
pub enum Gate {
    /// Nothing needs asking: every configured hook is already approved (or
    /// there are none). The plan may be executed.
    Approved(ApprovedHookPlan),
    /// These templates have never been approved for this repository. The
    /// caller must confirm them, and only them, before executing.
    NeedsApproval {
        plan: ApprovedHookPlan,
        unapproved: Vec<HookCommand>,
    },
}

/// Compare the configured hooks against the store.
///
/// The unapproved list is deduplicated by template, because that is what
/// the user is being asked about: the same command under two names is one
/// question. The plan keeps every occurrence, because that is what runs.
pub fn gate(config: &Config, identity: &str, approvals: &Approvals) -> Gate {
    let entries = configured_hooks(config);
    let mut unapproved: Vec<HookCommand> = Vec::new();
    for entry in &entries {
        if approvals.is_approved(identity, &entry.template) {
            continue;
        }
        if unapproved.iter().any(|u| u.template == entry.template) {
            continue;
        }
        unapproved.push(entry.clone());
    }
    let plan = ApprovedHookPlan { entries };
    if unapproved.is_empty() {
        Gate::Approved(plan)
    } else {
        Gate::NeedsApproval { plan, unapproved }
    }
}

/// Re-prove a plan immediately before the first mutation.
///
/// Between the prompt and the mutation another process can revoke an approval
/// or corrupt the store, and the cached read from before the prompt would not
/// notice. So the store is re-read here and every entry must be either still
/// stored or among the templates the user just confirmed on screen; those need
/// no second confirmation.
///
/// This is point-in-time: a revocation landing immediately after this check
/// is still not caught. Holding the lock across creation and hook execution
/// would close that, and is out of proportion to the risk.
pub fn revalidate(
    plan: &ApprovedHookPlan,
    identity: &str,
    just_confirmed: &[String],
    path: &Path,
) -> Result<()> {
    if plan.is_empty() {
        return Ok(());
    }
    let approvals = load(path).context("re-reading hook approvals before running anything")?;
    for entry in plan.entries() {
        let stored = approvals.is_approved(identity, &entry.template);
        let confirmed = just_confirmed.contains(&entry.template);
        anyhow::ensure!(
            stored || confirmed,
            "the approval for hook {} was withdrawn while ji was asking; nothing has been created",
            entry.label()
        );
    }
    Ok(())
}

/// What a surface needs after gating, to execute and to report.
pub struct GateOutcome {
    /// The frozen, approved batch. Execution runs this, not the configuration.
    pub plan: ApprovedHookPlan,
    /// Templates confirmed just now, which [`revalidate`] accepts without a
    /// second look; they were on screen a moment ago.
    pub just_confirmed: Vec<String>,
    /// Set when the approval could not be persisted.
    pub warning: Option<String>,
    /// The repository this was gated against, and the store it was gated
    /// against. Carried rather than re-derived so the pre-mutation
    /// revalidation cannot end up checking a different pair. `None` when the
    /// repository configures no hooks, in which case neither was ever resolved.
    pub identity: Option<String>,
    pub store: Option<PathBuf>,
}

impl GateOutcome {
    /// Re-prove the plan immediately before the first mutation.
    ///
    /// Point-in-time, and documented as such: a revocation landing after this
    /// returns is not caught. See [`revalidate`].
    pub fn revalidate(&self) -> Result<()> {
        let (Some(identity), Some(store)) = (&self.identity, &self.store) else {
            return Ok(());
        };
        revalidate(&self.plan, identity, &self.just_confirmed, store)
    }
}

/// Persist an approval, degrading to a warning rather than an error.
///
/// The run the user has just confirmed goes ahead, nothing is remembered, and
/// the next run asks again. Refusing a run the user explicitly authorized
/// because of an unrelated filesystem problem would be the worse failure.
pub fn persist(identity: &str, templates: &[String], path: &Path) -> Option<String> {
    if templates.is_empty() {
        return None;
    }
    let owned: Vec<String> = templates.to_vec();
    match update(path, |a| a.approve(identity, owned)) {
        Ok(()) => None,
        Err(e) => Some(format!(
            "could not save the hook approval ({e:#}); ji will ask again next time"
        )),
    }
}

/// The complete gate for a command-line surface.
///
/// Reads the store, asks about anything unapproved when there is a terminal to
/// ask on, persists what was approved, and returns the frozen plan. A
/// non-interactive run with unapproved hooks fails closed, and a decline is an
/// error too: declining cancels the command, because ji has no
/// create-without-hooks mode.
pub fn gate_interactive(
    config: &Config,
    ctx: &RepoContext,
    interactive: bool,
) -> Result<GateOutcome> {
    let configured = configured_hooks(config);
    if configured.is_empty() {
        // Identity resolution is lazy: a repository with no hooks never
        // touches the store, and never needs a canonical path at all. The
        // repository guard stays inside `repo_identity` for that reason: an
        // eager check here would fail `ji new` in hook-free repos on paths jj
        // accepts but `canonicalize` does not.
        return Ok(GateOutcome {
            plan: ApprovedHookPlan::default(),
            just_confirmed: Vec::new(),
            warning: None,
            identity: None,
            store: None,
        });
    }

    let identity = repo_identity(ctx)?;
    let path = store_path()?;
    let approvals = load(&path)?;
    let (plan, unapproved) = match gate(config, &identity, &approvals) {
        Gate::Approved(plan) => {
            return Ok(GateOutcome {
                plan,
                just_confirmed: Vec::new(),
                warning: None,
                identity: Some(identity),
                store: Some(path),
            });
        }
        Gate::NeedsApproval { plan, unapproved } => (plan, unapproved),
    };

    anyhow::ensure!(
        interactive,
        "{} hook command(s) in this repository have not been approved, and there is no \
         terminal to ask on. Run `ji config approvals add --configured` (add `--yes` for \
         automation) to approve them, or edit `.config/ji.toml`",
        unapproved.len()
    );
    anyhow::ensure!(
        prompt_for_approval(&identity, &unapproved)?,
        "hook commands were not approved, so nothing was created"
    );

    let just_confirmed: Vec<String> = unapproved.into_iter().map(|c| c.template).collect();
    let warning = persist(&identity, &just_confirmed, &path);
    Ok(GateOutcome {
        plan,
        just_confirmed,
        warning,
        identity: Some(identity),
        store: Some(path),
    })
}

/// Show the exact templates and read a yes/no answer from the terminal.
///
/// Writes to stderr and reads stdin, like every other ji prompt. The caller
/// decides whether there is a terminal to ask on; this only asks.
pub fn prompt_for_approval(identity: &str, unapproved: &[HookCommand]) -> Result<bool> {
    use std::io::Write as _;

    // Not truncated to the terminal width: this is the text the user is
    // approving, so anything hidden is approved unseen. A hook whose first 70
    // columns are innocuous and whose tail is `; <something else>` would show
    // as the innocuous prefix and an ellipsis. The TUI modal truncates only
    // because it must fit a box.
    let count = unapproved.len();
    let plural = if count == 1 { "" } else { "s" };
    // Escaped like the templates below: a path can carry an escape sequence
    // as easily as a hook name can.
    let identity = render_line(identity);
    eprintln!(
        "(ji)::approval {identity}\n\
         (ji)::approval needs approval to run {count} hook command{plural} from .config/ji.toml:"
    );
    for command in unapproved {
        eprintln!("  {}", command.label());
        for line in render_template(&command.template) {
            eprintln!("    {line}");
        }
    }
    eprintln!(
        "(ji)::approval declining cancels the command — ji has no \"create without hooks\" mode."
    );
    eprint!("(ji)::approval approve these commands for this repository? [y/N] ");
    std::io::stderr().flush().ok();

    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .context("reading the approval answer")?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

/// Render one line for display, with control characters made visible.
///
/// The escaping is injective: distinct inputs render distinctly. That matters
/// because the prompt is what the user approves against, so two templates that
/// differ must not look identical on screen. A tab therefore renders as
/// `\u{9}` rather than spaces, and backslash is escaped so that a literal
/// `\u{9}` in the text cannot be mistaken for a real tab.
pub fn render_line(line: &str) -> String {
    line.chars()
        .map(|c| match c {
            '\\' => "\\\\".to_string(),
            c if c.is_control() => format!("\\u{{{:x}}}", c as u32),
            c => c.to_string(),
        })
        .collect()
}

/// Render raw bytes for display, with control characters *and* non-UTF-8 bytes
/// made visible. The byte-level sibling of [`render_line`].
///
/// Needed because some attacker-adjacent values are not `str` and must not be
/// forced through one: a workspace's `.jj/repo` pointer is raw bytes that jj
/// itself never requires to be UTF-8, and `to_string_lossy` would collapse every
/// invalid sequence to U+FFFD. That destroys the injectivity the escaper exists
/// for: two different broken pointers would render identically, while the
/// message tells the user to correct the pointer without showing what it is.
///
/// Injective for the same reason `render_line` is: a literal backslash escapes
/// to `\\`, so text containing `\xff` cannot be confused with the escape of the
/// byte `0xff`.
pub fn render_bytes(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                out.push_str(&render_line(valid));
                return out;
            }
            Err(err) => {
                let (valid, invalid) = rest.split_at(err.valid_up_to());
                out.push_str(&render_line(
                    std::str::from_utf8(valid).expect("valid_up_to bounds valid UTF-8"),
                ));
                // `None` means the input ended mid-sequence: everything left is
                // unusable, so escape all of it rather than looping forever.
                let skip = err.error_len().unwrap_or(invalid.len());
                for byte in &invalid[..skip] {
                    let _ = write!(out, "\\x{byte:02x}");
                }
                rest = &invalid[skip..];
            }
        }
    }
}

/// Render a filesystem path for display. A path is bytes, not `str`, so it goes
/// through [`render_bytes`] rather than `display()`, which would replace
/// non-UTF-8 sequences with U+FFFD.
pub fn render_path(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    render_bytes(path.as_os_str().as_bytes())
}

/// Render a template for display, with control characters made visible.
///
/// A hook template is arbitrary text from a checked-in file: it can be
/// multiline, and it can contain escape sequences that would otherwise repaint
/// the terminal, the last thing an approval prompt should let a repository do.
pub fn render_template(template: &str) -> Vec<String> {
    template.split('\n').map(render_line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(pre: &[(&str, &str)], post: &[(&str, &str)]) -> Config {
        let mut config = Config::default();
        for (name, template) in pre {
            config
                .pre_start
                .insert((*name).to_string(), (*template).to_string());
        }
        for (name, template) in post {
            config
                .post_start
                .insert((*name).to_string(), (*template).to_string());
        }
        config
    }

    fn store(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("ji").join("approvals.toml")
    }

    // -- gate --

    #[test]
    fn a_repository_with_no_hooks_needs_no_approval() {
        let gate = gate(&Config::default(), "/repo", &Approvals::default());
        assert!(matches!(gate, Gate::Approved(plan) if plan.is_empty()));
    }

    #[test]
    fn an_unapproved_hook_is_asked_about_and_an_approved_one_is_not() {
        let config = config_with(&[("deps", "uv sync")], &[("watch", "npm run watch")]);
        let mut approvals = Approvals::default();
        approvals.approve("/repo", ["uv sync".to_string()]);

        let Gate::NeedsApproval { unapproved, plan } = gate(&config, "/repo", &approvals) else {
            panic!("the post-start hook is unapproved");
        };
        assert_eq!(unapproved.len(), 1);
        assert_eq!(unapproved[0].template, "npm run watch");
        assert_eq!(unapproved[0].phase, Phase::PostStart);
        // The plan still carries both: approval decides what to ask, not what
        // to run.
        assert_eq!(plan.entries().len(), 2);
    }

    #[test]
    fn editing_a_template_by_one_character_re_prompts() {
        let mut approvals = Approvals::default();
        approvals.approve("/repo", ["uv sync".to_string()]);
        let edited = config_with(&[("deps", "uv sync --frozen")], &[]);
        assert!(matches!(
            gate(&edited, "/repo", &approvals),
            Gate::NeedsApproval { .. }
        ));
    }

    #[test]
    fn approval_is_per_repository() {
        let mut approvals = Approvals::default();
        approvals.approve("/repo-a", ["uv sync".to_string()]);
        let config = config_with(&[("deps", "uv sync")], &[]);
        assert!(matches!(
            gate(&config, "/repo-b", &approvals),
            Gate::NeedsApproval { .. }
        ));
    }

    #[test]
    fn one_command_under_two_names_is_one_question_but_two_runs() {
        let config = config_with(&[("a", "make setup"), ("b", "make setup")], &[]);
        let Gate::NeedsApproval { unapproved, plan } =
            gate(&config, "/repo", &Approvals::default())
        else {
            panic!("nothing is approved yet");
        };
        assert_eq!(
            unapproved.len(),
            1,
            "the user is asked once: {unapproved:?}"
        );
        assert_eq!(
            plan.phase_map(Phase::PreStart).len(),
            2,
            "both entries still run"
        );
    }

    #[test]
    fn the_plan_reproduces_the_per_phase_maps_execution_consumes() {
        let config = config_with(&[("deps", "uv sync")], &[("watch", "npm run watch")]);
        let Gate::NeedsApproval { plan, .. } = gate(&config, "/repo", &Approvals::default()) else {
            panic!("nothing is approved yet");
        };
        assert_eq!(
            plan.phase_map(Phase::PreStart),
            BTreeMap::from([("deps".to_string(), "uv sync".to_string())])
        );
        assert_eq!(
            plan.phase_map(Phase::PostStart),
            BTreeMap::from([("watch".to_string(), "npm run watch".to_string())])
        );
    }

    // -- store --

    #[test]
    fn an_absent_store_is_empty_rather_than_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(&store(&dir)).unwrap(), Approvals::default());
    }

    #[test]
    fn a_saved_store_round_trips_and_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = store(&dir);
        let mut approvals = Approvals::default();
        approvals.approve("/repo", ["uv sync".to_string(), "make".to_string()]);
        save(&approvals, &path).unwrap();

        assert_eq!(load(&path).unwrap(), approvals);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the store must be owner-only, got {mode:04o}");
        let dir_mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "a directory ji creates must be 0700");
    }

    #[test]
    fn the_temporary_file_is_owner_only_before_the_rename() {
        // A write-then-chmod would leave the temp file at `0666 & !umask`
        // until the chmod (see `save`). Observed by making the rename fail so
        // the temp file survives: renaming onto a non-empty directory cannot
        // succeed.
        let dir = tempfile::tempdir().unwrap();
        let path = store(&dir);
        fs::create_dir_all(path.join("occupied")).unwrap();

        assert!(
            save(&Approvals::default(), &path).is_err(),
            "renaming onto a non-empty directory must fail"
        );
        let tmp = path.with_extension("toml.tmp");
        let mode = fs::metadata(&tmp).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "the temporary file must be owner-only from creation, got {mode:04o}"
        );
    }

    #[test]
    fn a_stale_temporary_file_does_not_block_the_next_write() {
        // A rename that died leaves `approvals.toml.tmp` behind. The write is
        // under the exclusive lock, so no concurrent writer can own it: clear
        // it and carry on rather than failing every save from then on.
        let dir = tempfile::tempdir().unwrap();
        let path = store(&dir);
        save(&Approvals::default(), &path).unwrap();
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, "residue from a crash").unwrap();

        let mut approvals = Approvals::default();
        approvals.approve("/repo", ["uv sync".to_string()]);
        save(&approvals, &path).unwrap();

        assert_eq!(load(&path).unwrap(), approvals);
        assert!(
            !tmp.exists(),
            "the temporary file must not survive the write"
        );
    }

    #[test]
    fn a_held_lock_times_out_rather_than_hanging_forever() {
        // `File::lock` offers no timeout, so the wait is polled against a deadline
        // (see `LOCK_TIMEOUT`).
        let dir = tempfile::tempdir().unwrap();
        let path = store(&dir);
        ensure_store_dir(&path).unwrap();
        let held = Lock::acquire(&path).unwrap();

        let brief = Duration::from_millis(300);
        let started = Instant::now();
        let Err(err) = Lock::acquire_within(&path, brief) else {
            panic!("a second lock must not be granted while the first is held");
        };
        let waited = started.elapsed();
        drop(held);

        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("approvals.lock"),
            "the error must name the file to delete, got: {rendered}"
        );
        assert!(
            waited >= brief && waited < brief * 10,
            "should wait about {brief:?}, waited {waited:?}"
        );
    }

    #[test]
    fn a_malformed_store_fails_closed_with_the_path_to_fix() {
        let dir = tempfile::tempdir().unwrap();
        let path = store(&dir);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "this is not toml {{{").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let err = format!("{:#}", load(&path).unwrap_err());
        assert!(err.contains("approvals"), "{err}");
        assert!(err.contains(&path.display().to_string()), "{err}");
    }

    #[test]
    fn a_group_writable_store_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = store(&dir);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();

        let err = format!("{:#}", load(&path).unwrap_err());
        assert!(err.contains("chmod 600"), "the fix must be named: {err}");
    }

    #[test]
    fn a_group_writable_directory_fails_closed_but_a_readable_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = store(&dir);
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent).unwrap();
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        // 0755 is what an existing ji config directory legitimately looks like.
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            load(&path).is_ok(),
            "a merely readable directory must stay usable"
        );

        fs::set_permissions(parent, fs::Permissions::from_mode(0o775)).unwrap();
        let err = format!("{:#}", load(&path).unwrap_err());
        assert!(err.contains("chmod go-w"), "the fix must be named: {err}");
    }

    #[test]
    fn an_update_reads_modifies_and_writes_under_one_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = store(&dir);
        update(&path, |a| a.approve("/repo", ["one".to_string()])).unwrap();
        update(&path, |a| a.approve("/repo", ["two".to_string()])).unwrap();

        let approvals = load(&path).unwrap();
        assert!(approvals.is_approved("/repo", "one"));
        assert!(approvals.is_approved("/repo", "two"));
        assert!(
            path.with_extension("lock").exists(),
            "the lock is a separate stable file, not the store itself"
        );
    }

    #[test]
    fn remove_drops_one_repository_and_leaves_the_others() {
        let mut approvals = Approvals::default();
        approvals.approve("/a", ["x".to_string()]);
        approvals.approve("/b", ["y".to_string()]);
        assert!(approvals.remove("/a"));
        assert!(!approvals.remove("/a"));
        assert!(!approvals.is_approved("/a", "x"));
        assert!(approvals.is_approved("/b", "y"));
    }

    // -- revalidation --

    #[test]
    fn revalidation_accepts_what_was_just_confirmed_and_what_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let path = store(&dir);
        update(&path, |a| a.approve("/repo", ["stored".to_string()])).unwrap();
        let plan = ApprovedHookPlan {
            entries: vec![
                HookCommand {
                    phase: Phase::PreStart,
                    name: "a".to_string(),
                    template: "stored".to_string(),
                },
                HookCommand {
                    phase: Phase::PreStart,
                    name: "b".to_string(),
                    template: "fresh".to_string(),
                },
            ],
        };
        revalidate(&plan, "/repo", &["fresh".to_string()], &path).expect("both are accounted for");
    }

    #[test]
    fn an_approval_revoked_between_prompt_and_mutation_is_caught() {
        let dir = tempfile::tempdir().unwrap();
        let path = store(&dir);
        update(&path, |a| a.approve("/repo", ["uv sync".to_string()])).unwrap();
        let plan = ApprovedHookPlan {
            entries: vec![HookCommand {
                phase: Phase::PreStart,
                name: "deps".to_string(),
                template: "uv sync".to_string(),
            }],
        };
        // Another process withdraws it while the user is reading the prompt.
        update(&path, |a| {
            a.remove("/repo");
        })
        .unwrap();

        let err = format!("{:#}", revalidate(&plan, "/repo", &[], &path).unwrap_err());
        assert!(err.contains("withdrawn"), "{err}");
        assert!(err.contains("nothing has been created"), "{err}");
    }

    #[test]
    fn revalidation_fails_closed_on_a_store_that_became_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let path = store(&dir);
        update(&path, |a| a.approve("/repo", ["uv sync".to_string()])).unwrap();
        fs::write(&path, "not toml {{{").unwrap();
        let plan = ApprovedHookPlan {
            entries: vec![HookCommand {
                phase: Phase::PreStart,
                name: "deps".to_string(),
                template: "uv sync".to_string(),
            }],
        };
        assert!(revalidate(&plan, "/repo", &[], &path).is_err());
    }

    // -- rendering --

    #[test]
    fn rendering_defuses_control_characters_and_keeps_lines_apart() {
        let rendered = render_template("echo one\n\x1b[2Jecho two\tend");
        assert_eq!(
            rendered,
            vec![
                "echo one".to_string(),
                "\\u{1b}[2Jecho two\\u{9}end".to_string()
            ]
        );
    }

    #[test]
    fn rendering_is_injective_so_two_templates_never_look_alike() {
        // Different bytes, different approvals: they must not look alike on
        // the screen the user approves from.
        assert_ne!(render_line("a\tb"), render_line("a    b"));
        // Escaping the backslash keeps the escape form from colliding with
        // text that spells it out.
        assert_ne!(render_line("a\tb"), render_line("a\\u{9}b"));
    }

    #[test]
    fn a_repository_path_cannot_repaint_the_terminal_either() {
        // A directory name can carry an escape sequence as well as a hook
        // name can. Every surface that prints the identity (CLI prompt,
        // `approvals list`, add/remove, TUI modal) uses the same escaping.
        let rendered = render_line("/Users/x/\x1b[2Jrepo");
        assert_eq!(rendered, "/Users/x/\\u{1b}[2Jrepo");
        assert!(!rendered.contains('\x1b'));
    }

    #[test]
    fn a_hook_name_cannot_repaint_the_terminal() {
        // The name is a key in the repository's own `.config/ji.toml`, and TOML
        // admits `` in a basic string.
        let command = HookCommand {
            phase: Phase::PreStart,
            name: "\x1b[2Jwipe".to_string(),
            template: "echo hi".to_string(),
        };
        let label = command.label();
        assert_eq!(label, "pre-start/\\u{1b}[2Jwipe");
        assert!(!label.contains('\x1b'));
    }

    // -- identity --

    #[test]
    fn identity_is_the_canonical_repository_path() {
        // The root is spelled with a `..` component so this proves
        // canonicalization: `anchor_with` keeps the spelling it is handed, and
        // the kernel resolves `repo/sub/../.jj/repo`. `identity_from_canonical`
        // would not test this; it only converts an already-canonical path to
        // UTF-8.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        fs::create_dir(repo_root.join("sub")).unwrap();
        let spelled = repo_root.join("sub").join("..");
        let ctx = crate::workspace_link::RepoContext::anchor_between(&linked[0], &spelled).unwrap();

        let identity = repo_identity(&ctx).unwrap();
        assert_eq!(
            identity,
            repo_root.canonicalize().unwrap().to_str().unwrap()
        );
    }

    #[test]
    fn the_approval_identity_refuses_a_repository_that_stopped_being_ours() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();
        // The key is the canonical path string.
        assert_eq!(
            repo_identity(&ctx).unwrap(),
            repo_root.canonicalize().unwrap().to_str().unwrap()
        );

        fs::remove_dir_all(repo_root.join(".jj")).unwrap();
        assert!(
            repo_identity(&ctx).is_err(),
            "hook approvals must not be looked up under a repository we cannot prove"
        );
    }

    #[test]
    fn a_non_utf8_repository_path_fails_closed() {
        // Checked below the `canonicalize` boundary: APFS refuses to create a
        // non-UTF-8 filename at all, so the rule cannot be exercised through a
        // real path on macOS.
        use std::os::unix::ffi::OsStrExt;
        let bad = PathBuf::from(std::ffi::OsStr::from_bytes(b"/repos/re\xffpo"));
        let err = format!("{:#}", identity_from_canonical(&bad).unwrap_err());
        assert!(err.contains("not valid UTF-8"), "{err}");
    }
}
