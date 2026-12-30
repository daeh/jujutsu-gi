//! Hermetic fixture environment for `ji`'s tests.
//!
//! # Why this crate exists
//!
//! jj keeps per-repo config outside the repository: `jj config set --repo`
//! allocates a directory under `$XDG_CONFIG_HOME/jj/repos/<random-id>/` and
//! writes `.jj/repo/config-id` into the repo (jj 0.48.0,
//! `config/src/secure_config.rs:163-198,405-419`). Run against a throwaway fixture with the
//! ambient environment, that orphans an entry in the developer's machine-global
//! store the moment the fixture is deleted; only a manual `jj config gc`
//! reclaims entries in both `repos/` and `workspaces/` (jj 0.48.0,
//! `cli/src/commands/config/gc.rs:43-53,96-106`). It also cannot set the fixture's
//! identity: author identity binds at commit *creation*, and `jj git init` creates the
//! working-copy commit before any config line runs.
//!
//! `TestEnv` avoids both. Identity comes from `JJ_USER`/`JJ_EMAIL`, jj's
//! `EnvOverrides` layer (precedence 7, above every config file, applied at
//! commit creation), and the whole environment is built from nothing rather
//! than inherited.
//!
//! # The boundary
//!
//! Three layers, each with a different job:
//!
//! 1. This recipe: an exact child environment. `env_clear()` plus an
//!    explicit allowlist, because targeted removal would depend on remembering
//!    every present and future jj/git/shell input.
//! 2. [`SealedCommand`]: the caller never receives a mutable `Command`, so
//!    the recipe cannot be reopened after validation. This matters most for the
//!    environment: a caller who re-pointed `XDG_CONFIG_HOME` at the real store
//!    would leave [`TestEnv`]'s drop sentinel inspecting a still-clean fixture
//!    store while the command wrote globally.
//! 3. The drop sentinel: every fixture checks its own store, so the
//!    guarantee does not rest on the one test that names it.
//!
//! The outer `cargo test` jail is the fourth layer, and lives in the shared
//! runner rather than here; it contains subprocesses that bypass this crate
//! entirely.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use tempfile::TempDir;

/// Fixture identity. Applied via `JJ_USER`/`JJ_EMAIL`, so it binds when a
/// commit is *created* rather than when a config file is written.
pub const TEST_USER: &str = "Test";
/// See [`TEST_USER`].
pub const TEST_EMAIL: &str = "t@t.com";

const OP_HOSTNAME: &str = "host.example.com";
const OP_USERNAME: &str = "test-username";

/// Environment variables a test may add on top of the recipe, and nothing else.
///
/// Each corresponds to something a test exercises: `ji` branches on
/// `SHELL`/`ZDOTDIR` for shell integration, `JI_*` are the binary's own inputs,
/// and clap's dynamic completion is driven entirely by `_CLAP_COMPLETE_*`/
/// `COMPLETE`.
fn overlay_is_permitted(key: &OsStr) -> bool {
    let bytes = key.as_encoded_bytes();
    matches!(bytes, b"SHELL" | b"ZDOTDIR" | b"COMPLETE")
        || bytes.starts_with(b"JI_")
        || bytes.starts_with(b"_CLAP_COMPLETE")
}

/// A command bound to a [`TestEnv`], validated immediately before execution.
///
/// Holds the pieces rather than a [`Command`]: a `Command` handed
/// to a caller can have its environment or argv changed after any check, which
/// would make every guarantee in this crate advisory. The real `Command` is
/// built inside [`SealedCommand::exec`], after validation, and is never
/// reachable from outside.
pub struct SealedCommand {
    program: OsString,
    cwd: PathBuf,
    args: Vec<OsString>,
    env: BTreeMap<OsString, OsString>,
    /// Keys added via [`SealedCommand::overlay`], checked against
    /// [`overlay_is_permitted`] at execution time as well as on insert.
    overlays: Vec<OsString>,
    stdin_null: bool,
    stdin_file: Option<PathBuf>,
}

impl fmt::Debug for SealedCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedCommand")
            .field("program", &self.program)
            .field("cwd", &self.cwd)
            .field("args", &self.args)
            .finish_non_exhaustive()
    }
}

impl SealedCommand {
    /// Add one permitted per-test variable.
    ///
    /// # Panics
    /// If `key` is not in the permitted overlay set, or would shadow a recipe
    /// variable. Both are programming errors: the point of the allowlist is
    /// that widening it is a deliberate edit here, not an ad-hoc call site.
    #[must_use]
    pub fn overlay(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        let key = key.as_ref().to_os_string();
        assert!(
            overlay_is_permitted(&key),
            "{} is not a permitted per-test overlay; widen `overlay_is_permitted` deliberately \
             if a test genuinely needs it",
            key.display()
        );
        assert!(
            !self.env.contains_key(&key),
            "{} is part of the hermetic recipe and must not be overridden per-test",
            key.display()
        );
        self.env.insert(key.clone(), value.as_ref().to_os_string());
        self.overlays.push(key);
        self
    }

    /// Attach `/dev/null` as stdin, so a command that would prompt fails fast.
    #[must_use]
    pub fn stdin_null(mut self) -> Self {
        self.stdin_null = true;
        self
    }

    /// Read stdin from a fixture file while retaining the sealed argv and environment.
    #[must_use]
    pub fn stdin_file(mut self, path: &Path) -> Self {
        self.stdin_file = Some(path.to_path_buf());
        self
    }

    /// The exact environment this command will run with.
    #[must_use]
    pub fn env(&self) -> &BTreeMap<OsString, OsString> {
        &self.env
    }

    fn validate(&self) {
        for key in &self.overlays {
            assert!(
                overlay_is_permitted(key),
                "{} is not a permitted per-test overlay",
                key.display()
            );
        }
        // The store root is the one variable whose loss is silent: the drop
        // sentinel would inspect a clean fixture store while jj wrote globally.
        assert!(
            self.env.contains_key(OsStr::new("XDG_CONFIG_HOME")),
            "XDG_CONFIG_HOME missing — the fixture's secure-config containment is gone"
        );
        for arg in &self.args {
            assert_argument_permitted(arg);
        }
    }

    fn exec(&self, capture: bool) -> io::Result<Output> {
        self.validate();
        let mut cmd = Command::new(&self.program);
        cmd.current_dir(&self.cwd);
        cmd.args(&self.args);
        cmd.env_clear();
        for (key, value) in &self.env {
            cmd.env(key, value);
        }
        if let Some(path) = &self.stdin_file {
            cmd.stdin(std::fs::File::open(path)?);
        } else if self.stdin_null {
            cmd.stdin(Stdio::null());
        }
        if capture {
            cmd.output()
        } else {
            cmd.status().map(|status| Output {
                status,
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
    }

    /// Run and capture stdout/stderr.
    ///
    /// # Errors
    /// If the process could not be spawned.
    pub fn output(&self) -> io::Result<Output> {
        self.exec(true)
    }

    /// Run with inherited stdio, returning only the exit status.
    ///
    /// # Errors
    /// If the process could not be spawned.
    pub fn status(&self) -> io::Result<std::process::ExitStatus> {
        self.exec(false).map(|out| out.status)
    }
}

/// Reject arguments that can defeat the boundary.
///
/// `--repo`/`--workspace` are the repo-scoped config selectors: `jj config
/// set/edit/unset/path` with either one force-allocates a directory in the
/// machine-global store, and `unset` does so even when it then exits nonzero.
///
/// `--config`/`--config-file` are rejected for a different reason. They cannot
/// smuggle in a command alias, because jj refuses to load aliases from them
/// (jj 0.48.0, `cli/src/cli_util.rs:4634-4644`), but they sit at the highest
/// precedence layer (jj 0.48.0, `config/src/config.rs:282-300`) and can change
/// `git.colocate`, revset aliases, templates and subprocess policy, i.e. defeat
/// the fixture's config layer outright.
///
/// Matching is exact, never by prefix: `--repository` (which ji passes on
/// nearly every call) starts with `--repo`.
fn assert_argument_permitted(arg: &OsStr) {
    let bytes = arg.as_encoded_bytes();
    assert!(
        !matches!(bytes, b"--repo" | b"--workspace"),
        "{} is a repo/workspace-scoped config selector: it force-allocates an entry in the \
         machine-global jj config store. Use JJ_USER/JJ_EMAIL for identity, or TestEnv::add_config \
         for anything else.",
        arg.display()
    );
    let forbidden_prefix = bytes.starts_with(b"--config=") || bytes.starts_with(b"--config-file=");
    assert!(
        !matches!(bytes, b"--config" | b"--config-file") && !forbidden_prefix,
        "{} injects a config layer above the fixture's own. Use TestEnv::add_config instead.",
        arg.display()
    );
}

/// An isolated jj environment: its own `HOME`, `XDG_CONFIG_HOME`, `TMPDIR`,
/// `JJ_CONFIG`, identity, and git configuration.
///
/// **Must outlive the whole fixture workload.** A `TestEnv` dropped at the end
/// of a constructor takes its config with it, fires its sentinel before the
/// test has run, and leaves later commands outside the boundary, so fixtures
/// return a struct owning their `TestEnv`, never a tuple of paths.
pub struct TestEnv {
    /// `Option` so `Drop` can take it: on an unwinding drop the directory is
    /// kept rather than deleted, and `TempDir::keep` consumes `self`.
    root: Option<TempDir>,
    path: PathBuf,
    home: PathBuf,
    config_dir: PathBuf,
    tmp_dir: PathBuf,
    config_seq: AtomicU32,
    env: BTreeMap<OsString, OsString>,
    /// Store entries [`TestEnv::seed_secure_config`] wrote on purpose; the
    /// allocation sentinel accepts exactly these.
    seeded: std::sync::Mutex<Vec<PathBuf>>,
}

/// Which secure-config layer [`TestEnv::seed_secure_config`] writes.
#[derive(Clone, Copy, Debug)]
pub enum SecureScope {
    /// `.jj/repo/config-id` → `<store>/repos/<id>/`.
    Repo,
    /// `.jj/workspace-config-id` → `<store>/workspaces/<id>/`.
    Workspace,
}

impl fmt::Debug for TestEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestEnv")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Default for TestEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl TestEnv {
    /// Build a fresh isolated environment.
    ///
    /// Panics rather than returning `Result`: a failure here is an unusable
    /// test host, and threading `Result` through ~150 fixture call sites would
    /// convert a panic with a good message into a panic with a worse one. This
    /// is the test-fixture exception to the crate-wide `anyhow::Result`
    /// convention, and matches jj's own `TestEnvironment`.
    ///
    /// # Panics
    /// If the temporary tree cannot be created, or `PATH` is unset or empty.
    #[must_use]
    pub fn new() -> Self {
        let root = TempDir::with_prefix("ji-test-").expect("create fixture temp dir");
        // macOS $TMPDIR lives under /var, a symlink to /private/var. jj
        // canonicalizes both $HOME and the cwd, so an uncanonicalized root
        // makes recorded metadata paths and returned workspace roots disagree
        // with what the fixture holds.
        let path = std::fs::canonicalize(root.path()).expect("canonicalize fixture root");
        let home = path.join("home");
        let config_dir = path.join("config");
        let tmp_dir = path.join("tmp");
        for dir in [&home, &home.join(".config"), &config_dir, &tmp_dir] {
            std::fs::create_dir_all(dir)
                .unwrap_or_else(|e| panic!("create fixture dir {}: {e}", dir.display()));
        }

        let env = build_recipe(&home, &config_dir, &tmp_dir);

        Self {
            root: Some(root),
            path,
            home,
            config_dir,
            tmp_dir,
            config_seq: AtomicU32::new(0),
            env,
            seeded: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The canonicalized fixture root.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The fixture's `HOME`.
    #[must_use]
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The fixture's `TMPDIR`. Anything a test wants a subprocess to write
    /// outside the repository belongs here, not in the ambient temp directory.
    #[must_use]
    pub fn tmp_dir(&self) -> &Path {
        &self.tmp_dir
    }

    /// The exact environment every fixture subprocess receives.
    ///
    /// Public because the integration binaries link `ji` as an ordinary
    /// dependency and need this to build an environment-aware `RepoContext`;
    /// `#[cfg(test)]` items are invisible to them.
    #[must_use]
    pub fn env_map(&self) -> &BTreeMap<OsString, OsString> {
        &self.env
    }

    /// A sealed `jj` invocation.
    pub fn jj_cmd<S: AsRef<OsStr>>(&self, cwd: &Path, args: &[S]) -> SealedCommand {
        self.sealed(OsStr::new("jj"), cwd, args)
    }

    /// An audited absolute-path utility (`/usr/bin/env`, `/bin/sh`, …) run
    /// through the *same* validation as [`Self::jj_cmd`].
    ///
    /// This is what lets a test assert the recipe end-to-end without anyone
    /// holding a bare `Command`: inspecting the internal map instead would be
    /// tautological.
    ///
    /// # Panics
    /// If `program` is not absolute.
    pub fn audited_utility<S: AsRef<OsStr>>(
        &self,
        program: &Path,
        cwd: &Path,
        args: &[S],
    ) -> SealedCommand {
        assert!(
            program.is_absolute(),
            "audited utilities are named by absolute path so PATH cannot redirect them: {}",
            program.display()
        );
        self.sealed(program.as_os_str(), cwd, args)
    }

    fn sealed<S: AsRef<OsStr>>(&self, program: &OsStr, cwd: &Path, args: &[S]) -> SealedCommand {
        SealedCommand {
            program: program.to_os_string(),
            cwd: cwd.to_path_buf(),
            args: args.iter().map(|a| a.as_ref().to_os_string()).collect(),
            env: self.env.clone(),
            overlays: Vec::new(),
            stdin_null: false,
            stdin_file: None,
        }
    }

    /// Run `jj`, asserting success, and return trimmed stdout.
    ///
    /// # Panics
    /// If the command cannot be spawned or exits nonzero.
    pub fn jj<S: AsRef<OsStr>>(&self, cwd: &Path, args: &[S]) -> String {
        let out = self.jj_output(cwd, args);
        assert!(
            out.status.success(),
            "jj {:?} failed:\nstdout: {}\nstderr: {}",
            args.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        String::from_utf8(out.stdout)
            .expect("jj stdout is valid utf-8")
            .trim()
            .to_string()
    }

    /// Run `jj` and return the raw [`Output`], success or not.
    ///
    /// # Panics
    /// If the command cannot be spawned.
    pub fn jj_output<S: AsRef<OsStr>>(&self, cwd: &Path, args: &[S]) -> Output {
        self.jj_cmd(cwd, args)
            .stdin_null()
            .output()
            .unwrap_or_else(|e| panic!("spawn jj: {e}"))
    }

    /// A recording `jj` shim for in-process calls made through
    /// `JjEnv::Exact`: see [`JjRecorder`].
    ///
    /// # Panics
    /// If no `jj` is found on the ambient `PATH`, or the shim cannot be written.
    #[must_use]
    pub fn jj_recorder(&self) -> JjRecorder {
        let n = self.config_seq.fetch_add(1, Ordering::SeqCst) + 1;
        JjRecorder::install(&self.tmp_dir.join(format!("jj-recorder-{n:04}")), &self.env)
    }

    /// Add a TOML document to the fixture's *user* config layer.
    ///
    /// Written as a new numbered file rather than appended: concatenating two
    /// valid TOML documents does not generally produce a valid one.
    ///
    /// # Panics
    /// If `doc` is not valid TOML, or defines command aliases. Aliases are
    /// refused because an alias can expand to a repo-scoped config write that
    /// argv inspection never sees. `[aliases]`, `aliases.x = …` and
    /// `aliases = { … }` all produce the same top-level key, so the check is on
    /// the parsed document rather than the text.
    pub fn add_config(&self, doc: &str) {
        let parsed: toml::Table = doc.parse().expect("fixture config is valid TOML");
        assert!(
            !parsed.contains_key("aliases"),
            "command aliases are not permitted in fixture config: an alias can expand to a \
             repo-scoped config write that the argv guard cannot see"
        );
        let n = self.config_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let file = self.config_dir.join(format!("config{n:04}.toml"));
        std::fs::write(&file, doc)
            .unwrap_or_else(|e| panic!("write fixture config {}: {e}", file.display()));
    }

    /// Assert this fixture's isolated secure-config store never allocated.
    ///
    /// The bar is absence, not emptiness: an empty `repos/` can be residue
    /// from an allocation whose entry was later removed, and nothing in a
    /// fixture's lifetime removes entries.
    ///
    /// # Panics
    /// If either store directory exists in any filesystem form.
    pub fn assert_isolated_store_unallocated(&self) {
        if let Some(found) = self.isolated_store_allocation() {
            panic!(
                "{}: jj allocated a secure-config store entry — some command reached a \
                 force-allocating path (`config set/edit/unset/path --repo|--workspace`, \
                 `git init --git-repo`, or `git clone` writing a preset)",
                found.display()
            );
        }
    }

    /// Write a complete repo- or workspace-layer store entry as jj itself
    /// would: the marker in `dot_jj` (the resolved `.jj/repo` for
    /// [`SecureScope::Repo`], the workspace's `.jj` for
    /// [`SecureScope::Workspace`]), `config.toml` holding `doc`, and a
    /// `metadata.binpb` recording `dot_jj`'s canonical path in protobuf
    /// `ConfigMetadata { optional bytes path = 1; }` (jj 0.48.0,
    /// `config/src/protos/secure_config.proto:19-25`), so jj loads it without repairing
    /// anything. The only sanctioned way for a fixture to have a store entry:
    /// `jj config set --repo` is banned in tests.
    ///
    /// # Panics
    /// If `doc` is not valid TOML, `dot_jj` cannot be canonicalized, or a write
    /// fails.
    pub fn seed_secure_config(&self, dot_jj: &Path, scope: SecureScope, doc: &str) {
        let _: toml::Table = doc.parse().expect("seeded config is valid TOML");
        let (marker, kind) = match scope {
            SecureScope::Repo => ("config-id", "repos"),
            SecureScope::Workspace => ("workspace-config-id", "workspaces"),
        };
        let mut seeded = self.seeded.lock().expect("seed registry");
        let id = format!("{:020x}", 0xa11a5_u64 + seeded.len() as u64);
        let entry = self.home.join(".config").join("jj").join(kind).join(&id);
        std::fs::create_dir_all(&entry).expect("create the seeded store entry");
        std::fs::write(entry.join("config.toml"), doc).expect("write the seeded config");
        let path = std::fs::canonicalize(dot_jj).expect("canonicalize the seeded layer's dir");
        let bytes = path.as_os_str().as_encoded_bytes();
        let mut metadata = vec![0x0a];
        let mut len = bytes.len();
        loop {
            let byte = (len & 0x7f) as u8;
            len >>= 7;
            if len == 0 {
                metadata.push(byte);
                break;
            }
            metadata.push(byte | 0x80);
        }
        metadata.extend_from_slice(bytes);
        std::fs::write(entry.join("metadata.binpb"), metadata).expect("write the seeded metadata");
        std::fs::write(dot_jj.join(marker), &id).expect("write the seeded marker");
        seeded.push(entry);
    }

    /// The first allocated store directory, if any.
    ///
    /// Returns rather than asserts so `Drop` can retain the fixture *before*
    /// panicking: the store is inside the fixture, so a sentinel that panicked
    /// first would delete the only evidence of what allocated.
    fn isolated_store_allocation(&self) -> Option<PathBuf> {
        let jj_config_root = self.home.join(".config").join("jj");
        let seeded = self.seeded.lock().map(|s| s.clone()).unwrap_or_default();
        for dir in ["repos", "workspaces"].map(|name| jj_config_root.join(name)) {
            match std::fs::symlink_metadata(&dir) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                // A store directory with only seeded entries is the fixture's
                // own doing; anything else in it is an allocation.
                Ok(meta) if meta.is_dir() && seeded.iter().any(|e| e.starts_with(&dir)) => {
                    let Ok(entries) = std::fs::read_dir(&dir) else {
                        return Some(dir);
                    };
                    for entry in entries {
                        let Ok(entry) = entry else { return Some(dir) };
                        if !seeded.contains(&entry.path()) {
                            return Some(entry.path());
                        }
                    }
                }
                // Any other metadata (a file, a symlink, an unseeded
                // directory) counts, and so does an I/O error: "cannot tell"
                // must not read as "clean".
                _ => return Some(dir),
            }
        }
        None
    }

    /// Assert no repo or workspace has acquired a secure-config marker.
    ///
    /// `repo_dir` is the *real* repository directory (the one holding
    /// `.jj/repo` as a directory). Linked workspaces are named in
    /// `workspace_roots`; their `.jj/repo` is a pointer *file*, so probing
    /// `<ws>/.jj/repo/config-id` there fails `ENOTDIR` and would read as
    /// harmless absence.
    ///
    /// # Panics
    /// If any marker exists.
    pub fn assert_no_config_markers(&self, repo_dir: &Path, workspace_roots: &[&Path]) {
        assert_absent(
            &repo_dir.join(".jj").join("repo").join("config-id"),
            "the repository acquired a secure-config id",
        );
        for ws in workspace_roots {
            assert_absent(
                &ws.join(".jj").join("workspace-config-id"),
                "a workspace acquired a secure-config id (an orphaned fixture entry is \
                 reclaimed only by a manual `jj config gc`)",
            );
        }
    }
}

/// `symlink_metadata`, not `exists()` or `try_exists()`.
///
/// `exists()` maps I/O errors to `false`; `try_exists()` fixes that but still
/// follows symlinks, so a dangling marker symlink returns `Ok(false)` and reads
/// as absence. Stat the link itself to prove the path is absent in *any*
/// filesystem form.
fn assert_absent(path: &Path, why: &str) {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => panic!("{}: {why}", path.display()),
        Err(e) => panic!("cannot determine whether {} exists: {e}", path.display()),
    }
}

/// A directory put first on `PATH` whose `jj` script records each call's
/// arguments and then execs the real `jj` by absolute path.
///
/// Only the map from [`JjRecorder::env_map`] carries it, so a test hands that
/// map to `JjEnv::exact` and keeps its own fixture commands, made through
/// [`TestEnv::jj`], out of the log.
///
/// The script can also hold one call: [`JjRecorder::pause_before`] names an
/// argument sequence and a number of matches to let through, and the next
/// call containing it waits for
/// [`JjRecorder::release`] (30 s at most, after which it exits 125 without
/// running jj) before it runs.
#[derive(Debug)]
pub struct JjRecorder {
    dir: PathBuf,
    env: BTreeMap<OsString, OsString>,
}

/// Separates arguments within a record.
const ARG_SEP: u8 = 0x1f;
/// Ends a record.
const RECORD_END: u8 = 0x1e;
/// How long a held call waits for its release.
const PAUSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

impl JjRecorder {
    fn install(dir: &Path, recipe: &BTreeMap<OsString, OsString>) -> Self {
        let path = recipe
            .get(OsStr::new("PATH"))
            .expect("the recipe carries PATH");
        let real = std::env::split_paths(path)
            .map(|d| d.join("jj"))
            .find(|candidate| candidate.is_file())
            .expect("a jj on the ambient PATH");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin)
            .unwrap_or_else(|e| panic!("create recorder dir {}: {e}", bin.display()));
        let quote = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', r"'\''"));
        // One `printf` per record, so concurrent calls append whole records.
        let script = format!(
            r#"#!/bin/sh
dir={dir}
rec=$(printf '%s\037' "$@"; printf x)
printf '%s\036' "${{rec%x}}" >> "$dir/calls"
if [ -e "$dir/pause" ]; then
  pat=$(cat "$dir/pause")
  case " $* " in
    *" $pat "*)
      skip=$(cat "$dir/pause-skip")
      if [ "$skip" -gt 0 ]; then
        printf '%s' "$((skip - 1))" > "$dir/pause-skip"
      elif mv "$dir/pause" "$dir/paused" 2>/dev/null; then
        n=0
        while [ ! -e "$dir/release" ]; do
          n=$((n + 1))
          [ "$n" -gt {ticks} ] && exit 125
          sleep 0.02
        done
      fi
      ;;
  esac
fi
if [ -e "$dir/response" ]; then
  pat=$(cat "$dir/response")
  case " $* " in
    *" $pat "*)
      skip=$(cat "$dir/response-skip")
      left=$(cat "$dir/response-left")
      if [ "$skip" -gt 0 ]; then
        printf '%s' "$((skip - 1))" > "$dir/response-skip"
      elif [ "$left" -gt 1 ] || mv "$dir/response" "$dir/responded" 2>/dev/null; then
        if [ "$left" -gt 1 ]; then
          printf '%s' "$((left - 1))" > "$dir/response-left"
        fi
        cat "$dir/response-stdout"
        cat "$dir/response-stderr" >&2
        exit "$(cat "$dir/response-status")"
      fi
      ;;
  esac
fi
exec {real} "$@"
"#,
            dir = quote(dir),
            real = quote(&real),
            ticks = PAUSE_TIMEOUT.as_millis() / 20,
        );
        let shim = bin.join("jj");
        std::fs::write(&shim, script)
            .unwrap_or_else(|e| panic!("write recorder {}: {e}", shim.display()));
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))
                .unwrap_or_else(|e| panic!("chmod recorder {}: {e}", shim.display()));
        }
        let mut env = recipe.clone();
        let mut dirs = vec![bin];
        dirs.extend(std::env::split_paths(path));
        env.insert(
            OsString::from("PATH"),
            std::env::join_paths(dirs).expect("recorder PATH joins"),
        );
        Self {
            dir: dir.to_path_buf(),
            env,
        }
    }

    /// The fixture's recipe with the recorder first on `PATH`.
    #[must_use]
    pub fn env_map(&self) -> &BTreeMap<OsString, OsString> {
        &self.env
    }

    /// Every recorded call so far, oldest first, as its argument list.
    ///
    /// # Panics
    /// If the log exists but cannot be read.
    #[must_use]
    pub fn calls(&self) -> Vec<Vec<String>> {
        let bytes = match std::fs::read(self.dir.join("calls")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Vec::new(),
            Err(e) => panic!("read recorder log: {e}"),
        };
        bytes
            .split(|b| *b == RECORD_END)
            .filter(|record| !record.is_empty())
            .map(|record| {
                let mut args: Vec<String> = record
                    .split(|b| *b == ARG_SEP)
                    .map(|arg| String::from_utf8_lossy(arg).into_owned())
                    .collect();
                // Every argument, the last included, is followed by ARG_SEP.
                args.pop();
                args
            })
            .collect()
    }

    /// The recorded calls containing `needle` as a contiguous run of
    /// arguments.
    #[must_use]
    pub fn calls_with(&self, needle: &[&str]) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter(|args| args.windows(needle.len()).any(|w| w == needle))
            .collect()
    }

    /// Hold a call whose arguments contain `needle` (space-joined) as a
    /// contiguous run, after it is recorded and before it runs: the first
    /// such call after `skip` others have run. Matching is sequential, so
    /// `skip` assumes the matching calls do not overlap.
    ///
    /// # Panics
    /// If a pause is already armed or held, or the file cannot be written.
    pub fn pause_before(&self, needle: &[&str], skip: usize) {
        assert!(
            !self.dir.join("pause").exists() && !self.dir.join("paused").exists(),
            "one pause at a time"
        );
        let _ = std::fs::remove_file(self.dir.join("release"));
        std::fs::write(self.dir.join("pause-skip"), skip.to_string())
            .expect("write recorder pause count");
        let tmp = self.dir.join("pause.tmp");
        std::fs::write(&tmp, needle.join(" ")).expect("write recorder pause");
        std::fs::rename(&tmp, self.dir.join("pause")).expect("arm recorder pause");
    }

    /// Return a recorded response once for matching argv, after `skip` matches.
    /// Unlike temporarily breaking a repository at a pause, this leaves it usable
    /// for the next command in a compound operation (including creation hooks).
    ///
    /// # Panics
    /// If another response is armed or its files cannot be written.
    pub fn respond_once(
        &self,
        needle: &[&str],
        skip: usize,
        status: u8,
        stdout: &str,
        stderr: &str,
    ) {
        self.respond_times(needle, skip, 1, status, stdout, stderr);
    }

    /// Return the same response for `count` consecutive matching calls after
    /// `skip` matches. As with skipping, repeated matches must be sequential.
    ///
    /// # Panics
    /// If `count` is zero, another response is armed, or its files cannot be written.
    pub fn respond_times(
        &self,
        needle: &[&str],
        skip: usize,
        count: usize,
        status: u8,
        stdout: &str,
        stderr: &str,
    ) {
        assert!(count > 0, "at least one response");
        assert!(
            !self.dir.join("response").exists(),
            "one response at a time"
        );
        for (name, value) in [
            ("response-skip", skip.to_string()),
            ("response-left", count.to_string()),
            ("response-status", status.to_string()),
            ("response-stdout", stdout.to_string()),
            ("response-stderr", stderr.to_string()),
        ] {
            std::fs::write(self.dir.join(name), value).expect("write recorded response");
        }
        let tmp = self.dir.join("response.tmp");
        std::fs::write(&tmp, needle.join(" ")).expect("write response pattern");
        std::fs::rename(&tmp, self.dir.join("response")).expect("arm recorded response");
    }

    /// Wait until the armed pause holds a call.
    ///
    /// # Panics
    /// If no call reaches it within 30 s.
    pub fn wait_paused(&self) {
        let deadline = std::time::Instant::now() + PAUSE_TIMEOUT;
        while !self.dir.join("paused").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "no jj call reached the recorder's pause; calls: {:?}",
                self.calls()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Let the held call run.
    ///
    /// # Panics
    /// If the release file cannot be written.
    pub fn release(&self) {
        std::fs::write(self.dir.join("release"), b"").expect("release recorder pause");
        let _ = std::fs::remove_file(self.dir.join("paused"));
    }
}

fn build_recipe(home: &Path, config_dir: &Path, tmp_dir: &Path) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
    let mut set = |k: &str, v: &OsStr| {
        env.insert(OsString::from(k), v.to_os_string());
    };

    // The only inherited variables. Kept as OsString so paths never pass
    // through UTF-8.
    let path = std::env::var_os("PATH").unwrap_or_default();
    assert!(
        !path.is_empty(),
        "ambient PATH is unset or empty; jj cannot find git and ji cannot find a shell"
    );
    set("PATH", &path);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        set("LLVM_PROFILE_FILE", &profile);
    }

    // XDG_CONFIG_HOME is the only lever on jj's secure-config root: JJ_CONFIG
    // moves the *user layer* but not the store. HOME is set alongside it
    // because with HOME absent the home lookup falls back to getpwuid_r.
    set("HOME", home.as_os_str());
    set("XDG_CONFIG_HOME", home.join(".config").as_os_str());
    set("TMPDIR", tmp_dir.as_os_str());
    // Replaces the user layer and suppresses /etc/jj.
    set("JJ_CONFIG", config_dir.as_os_str());

    // jj's EnvOverrides layer: precedence 7, above repo, workspace and user
    // config, and applied when a commit is created rather than rewritten.
    set("JJ_USER", OsStr::new(TEST_USER));
    set("JJ_EMAIL", OsStr::new(TEST_EMAIL));
    set("JJ_OP_HOSTNAME", OsStr::new(OP_HOSTNAME));
    set("JJ_OP_USERNAME", OsStr::new(OP_USERNAME));

    // git: config *and* attributes are separate system layers.
    set("GIT_CONFIG_SYSTEM", OsStr::new("/dev/null"));
    set("GIT_CONFIG_GLOBAL", OsStr::new("/dev/null"));
    set("GIT_CONFIG_COUNT", OsStr::new("1"));
    set("GIT_CONFIG_KEY_0", OsStr::new("init.defaultBranch"));
    set("GIT_CONFIG_VALUE_0", OsStr::new("master"));
    set("GIT_ATTR_NOSYSTEM", OsStr::new("1"));
    set("GIT_TERMINAL_PROMPT", OsStr::new("0"));

    set("RUST_BACKTRACE", OsStr::new("1"));
    set("COLUMNS", OsStr::new("100"));
    set("TERM", OsStr::new("dumb"));
    // `C`, not `C.UTF-8`: the latter exists on some macOS releases but is a
    // glibc name with no Apple contract. A test needing UTF-8 ctype overlays it.
    set("LC_ALL", OsStr::new("C"));

    env
}

impl Drop for TestEnv {
    /// The lifecycle sentinel.
    ///
    /// Each `TestEnv` redirects `XDG_CONFIG_HOME` into its own `TempDir`, so an
    /// allocation made through a fixture is invisible to the outer `cargo test`
    /// jail and vanishes when the fixture drops. Checking here means every
    /// fixture carries the assertion, not just the one test that names it.
    ///
    /// Skipped while unwinding, or a fixture dropped by a failing test would
    /// turn that failure into a double-panic abort. The store would then vanish
    /// with nothing able to inspect it, so on an unwinding drop the directory is
    /// kept and its path printed instead.
    fn drop(&mut self) {
        // Already unwinding: checking would abort the process with a
        // double panic and bury the real failure.
        let already_failing = std::thread::panicking();
        let dirty = !already_failing && self.isolated_store_allocation().is_some();

        // Retain the tree on any failure, the sentinel's own included: the
        // store lives inside the fixture and is the only evidence of what
        // allocated.
        if (already_failing || dirty)
            && let Some(root) = self.root.take()
        {
            eprintln!(
                "note: fixture retained for inspection: {}",
                root.keep().display()
            );
        }

        if let Some(found) = (!already_failing)
            .then(|| self.isolated_store_allocation())
            .flatten()
        {
            panic!(
                "{}: jj allocated a secure-config store entry — some command reached a \
                 force-allocating path (`config set/edit/unset/path --repo|--workspace`, \
                 `git init --git-repo`, or `git clone` writing a preset)",
                found.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(recorder: &JjRecorder, cwd: &Path, args: &[&str]) -> Output {
        Command::new("jj")
            .env_clear()
            .envs(recorder.env_map())
            .current_dir(cwd)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("spawn jj through the recorder")
    }

    #[test]
    fn the_recorder_returns_one_matching_response_then_runs_real_jj() {
        let env = TestEnv::new();
        let recorder = env.jj_recorder();
        recorder.respond_once(
            &["--version"],
            1,
            7,
            "recorded stdout\n",
            "recorded stderr\n",
        );
        assert!(
            run(&recorder, env.tmp_dir(), &["--version"])
                .status
                .success()
        );
        let output = run(&recorder, env.tmp_dir(), &["--version"]);
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout, b"recorded stdout\n");
        assert_eq!(output.stderr, b"recorded stderr\n");
        assert!(
            run(&recorder, env.tmp_dir(), &["--version"])
                .status
                .success()
        );
        assert_eq!(recorder.calls_with(&["--version"]).len(), 3);
    }

    #[test]
    fn the_recorder_logs_each_call_whole_and_runs_the_real_jj() {
        let env = TestEnv::new();
        let recorder = env.jj_recorder();
        let out = run(&recorder, env.tmp_dir(), &["--version"]);
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("jj "));
        let odd = "a b\nc'd\"";
        let _ = run(&recorder, env.tmp_dir(), &["log", odd, ""]);
        assert_eq!(
            recorder.calls(),
            vec![
                vec!["--version".to_string()],
                vec!["log".to_string(), odd.to_string(), String::new()],
            ]
        );
        assert_eq!(recorder.calls_with(&["--version"]).len(), 1);
        env.jj(env.tmp_dir(), &["--version"]);
        assert_eq!(recorder.calls().len(), 2, "fixture commands stay unlogged");
    }

    #[test]
    fn the_recorder_holds_the_chosen_matching_call_until_released() {
        let env = TestEnv::new();
        let recorder = env.jj_recorder();
        recorder.pause_before(&["util", "snapshot"], 1);
        let _ = run(&recorder, env.tmp_dir(), &["--version"]);
        let _ = run(&recorder, env.tmp_dir(), &["util", "snapshot"]);
        let held = std::thread::scope(|scope| {
            let call = scope.spawn(|| run(&recorder, env.tmp_dir(), &["util", "snapshot"]));
            recorder.wait_paused();
            std::thread::sleep(std::time::Duration::from_millis(100));
            let held = !call.is_finished();
            recorder.release();
            call.join().unwrap();
            held
        });
        assert!(held, "the second matching call waits for its release");
        let started = std::time::Instant::now();
        let _ = run(&recorder, env.tmp_dir(), &["util", "snapshot"]);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "only the first match is held"
        );
        assert_eq!(recorder.calls_with(&["util", "snapshot"]).len(), 3);
    }
}
