//! Shared harness for the integration binaries.
//!
//! This module holds what is specific to *integration* tests (repository
//! layout, the `ji` binary glue) over the hermetic environment that
//! `ji-test-support` provides to unit and integration tests alike. It is the
//! same split jj itself uses (`lib/testutils` + `cli/tests/common/`).
//!
//! # Identity
//!
//! Identity comes from `JJ_USER`/`JJ_EMAIL` in the recipe, never from
//! `jj config set --repo user.*`. jj applies the variables at layer 7
//! (`EnvOverrides`), above every config file and *when a commit is created*.
//! The config form allocates a permanent entry in the machine-global store,
//! and because `jj git init` creates the working-copy commit before any config
//! line runs, it cannot bind that commit's author.

// Every binary uses a different subset; a helper (or a re-export) that one
// binary does not touch is not dead code. `unreachable_pub` is inherent to the
// shape: this is a module of a test binary, so nothing here is reachable from
// outside the crate by construction.
#![allow(dead_code, unused_imports, unreachable_pub)]

pub mod pty;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub use ji_test_support::{TEST_EMAIL, TEST_USER, TestEnv};

/// Where a fixture puts its repository, relative to the environment root.
///
/// Kept explicit because some tests depend on the layout (a repo at
/// `<tmp>/repo/main` leaves `<tmp>` free for sibling workspaces) and others do
/// not care.
pub const LAYOUT_MAIN: &str = "repo/main";
pub const LAYOUT_FLAT: &str = "repo";

/// A real jj repository in an isolated environment.
///
/// **Hold this for the whole test.** It owns the [`TestEnv`], which carries both
/// the isolation and the allocation sentinel; dropping it early would take the
/// fixture's config with it and fire the sentinel before the test had run.
pub struct TestRepo {
    pub env: TestEnv,
    root: PathBuf,
    /// Anchored at most once per fixture, like a real session. Lazy, so a test
    /// that never touches a repo-root API pays nothing; cached, so the call
    /// sites do not each spend two `jj workspace root` calls.
    ctx: std::cell::OnceCell<ji::workspace_link::RepoContext>,
}

impl Default for TestRepo {
    fn default() -> Self {
        Self::new()
    }
}

impl TestRepo {
    /// A repository at `<env>/repo/main`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_layout(LAYOUT_MAIN)
    }

    /// A repository whose secondary workspaces inherit Git colocation.
    pub fn colocated() -> Self {
        let env = TestEnv::new();
        let root = env.path().join(LAYOUT_MAIN);
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--colocate"]);
        Self {
            env,
            root,
            ctx: std::cell::OnceCell::new(),
        }
    }

    /// jj initialized inside a linked Git worktree, with a separate common directory.
    pub fn linked_colocated() -> Self {
        let env = TestEnv::new();
        let git = real_git(&env);
        let main = env.path().join("G");
        let root = env.path().join("L");
        std::fs::create_dir(&main).unwrap();
        for args in [
            vec!["init"],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "--message",
                "base",
            ],
            vec!["worktree", "add", "../L"],
        ] {
            let out = env.audited_utility(&git, &main, &args).output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        env.jj(&root, &["git", "init", "--colocate"]);
        Self {
            env,
            root,
            ctx: std::cell::OnceCell::new(),
        }
    }

    /// A repository at `<env>/<layout>`.
    #[must_use]
    pub fn with_layout(layout: &str) -> Self {
        let env = TestEnv::new();
        let root = env.path().join(layout);
        std::fs::create_dir_all(&root).expect("create fixture repository directory");
        env.jj(&root, &["git", "init", "--no-colocate"]);
        Self {
            env,
            root,
            ctx: std::cell::OnceCell::new(),
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The environment root, where sibling workspaces go.
    #[must_use]
    pub fn tmp(&self) -> &Path {
        self.env.path()
    }

    /// The anchored repository context every command entry point takes.
    ///
    /// `discover_from_with_env` rather than `discover_from`: the environment has
    /// to reach discovery itself, which spawns jj before any context exists. And
    /// `discover_from` rather than `discover`, because a test must not depend on
    /// the process working directory: `cargo test` runs these in parallel
    /// threads of one process.
    #[must_use]
    pub fn ctx(&self) -> ji::workspace_link::RepoContext {
        self.ctx
            .get_or_init(|| {
                ji::workspace_link::RepoContext::discover_from_with_env(&self.root, self.jj_env())
                    .expect("anchor the test repository")
            })
            .clone()
    }

    /// This fixture's environment, as production code takes it.
    #[must_use]
    pub fn jj_env(&self) -> ji::jujutsu::JjEnv {
        ji::jujutsu::JjEnv::exact(self.env.env_map().clone(), self.env.tmp_dir().to_path_buf())
    }

    /// Run jj in the repository root.
    pub fn jj(&self, args: &[&str]) -> String {
        self.env.jj(&self.root, args)
    }

    /// Run jj in an arbitrary directory inside the fixture (a linked workspace).
    pub fn jj_at(&self, cwd: &Path, args: &[&str]) -> String {
        self.env.jj(cwd, args)
    }

    /// Run jj against a repository by path, without depending on the cwd.
    pub fn jj_r(&self, repo: &Path, args: &[&str]) -> String {
        let mut full = vec!["--repository", repo.to_str().expect("utf-8 fixture path")];
        full.extend_from_slice(args);
        self.env.jj(repo, &full)
    }

    /// The workspace names jj's registry holds, read through a machine
    /// template. jj's human listing decorates the current workspace's name
    /// (`name (current): …`), so it is no basis for a membership check.
    pub fn registered_workspaces(&self, repo: &Path) -> Vec<String> {
        self.jj_r(
            repo,
            &["workspace", "list", "--template", r#"json(name) ++ "\n""#],
        )
        .lines()
        .map(|line| {
            serde_json::from_str::<String>(line).unwrap_or_else(|e| {
                panic!("workspace list line {line:?} is not a JSON string: {e}")
            })
        })
        .collect()
    }

    /// A single-template query against a repository.
    pub fn jj_query(&self, repo: &Path, revset: &str, template: &str) -> String {
        self.jj_r(
            repo,
            &[
                "log",
                "--no-graph",
                "--revision",
                revset,
                "--template",
                template,
            ],
        )
    }

    /// Whether a revset resolves to anything. Unlike the other helpers this
    /// tolerates failure, because "the revset matched nothing" and "the revset
    /// is invalid" are both legitimate answers here.
    #[must_use]
    pub fn rev_exists(&self, revset: &str) -> bool {
        let out = self.env.jj_output(
            &self.root,
            &[
                "--repository",
                self.root.to_str().expect("utf-8 fixture path"),
                "log",
                "--no-graph",
                "--revision",
                revset,
                "--template",
                "\"x\"",
            ],
        );
        out.status.success() && !out.stdout.is_empty()
    }

    pub fn change_id(&self, revset: &str) -> String {
        self.jj_query(&self.root, revset, "change_id")
    }

    pub fn change_ids(&self, revset: &str) -> Vec<String> {
        split_lines(&self.jj_query(&self.root, revset, "change_id ++ \"\\n\""))
    }

    pub fn descriptions(&self, revset: &str) -> Vec<String> {
        split_lines(&self.jj_query(&self.root, revset, "description.first_line() ++ \"\\n\""))
    }

    #[must_use]
    pub fn rev_count(&self, revset: &str) -> usize {
        self.change_ids(revset).len()
    }

    pub fn commit_file(&self, filename: &str, content: &str, msg: &str) {
        std::fs::write(self.root.join(filename), content).expect("write fixture file");
        self.jj(&["describe", "-m", msg]);
    }

    pub fn jj_new(&self, msg: &str) {
        self.jj(&["new", "-m", msg]);
    }

    /// A workspace as the workspace APIs take it: the handle this fixture's
    /// anchored context assessed, not a bare path.
    #[must_use]
    pub fn assessed(&self, name: &str, path: &Path) -> ji::workspace_link::AssessedWorkspace {
        self.ctx()
            .assess_workspace(name, ji::jujutsu::WorkspaceRoot::Resolved(path))
            .expect("assessing a test workspace")
            .expect("a test workspace is attached to its repository")
    }

    /// The default workspace's handle, at the fixture's own root.
    #[must_use]
    pub fn assessed_default(&self) -> ji::workspace_link::AssessedWorkspace {
        self.assessed("default", &self.root)
    }

    /// The `ji` binary, inside this fixture's boundary.
    ///
    /// Callers add their own `JI_*` on top. Built here rather than in
    /// `ji-test-support` because no `src/` unit test spawns the binary.
    #[must_use]
    pub fn ji(&self) -> Command {
        ji_in(&self.env, &self.root)
    }
}

/// A repository plus a private hook-approvals store, so a test never touches
/// the developer's real one.
pub struct HookRepo {
    pub base: TestRepo,
    pub store: PathBuf,
}

impl Default for HookRepo {
    fn default() -> Self {
        Self::new()
    }
}

impl HookRepo {
    /// A jj repo with one commit, plus a private approvals store.
    #[must_use]
    pub fn new() -> Self {
        let base = TestRepo::with_layout(LAYOUT_FLAT);
        std::fs::write(base.root().join("base.txt"), "base").unwrap();
        base.jj(&["describe", "-m", "base revision"]);
        let store = base.tmp().join("approvals").join("approvals.toml");
        Self { base, store }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        self.base.root()
    }

    /// Write `.config/ji.toml` with one `[pre-start]` hook.
    pub fn with_hook(&self, command: &str) -> &Self {
        let config_dir = self.root().join(".config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("ji.toml"),
            format!("[pre-start]\nmark = {command:?}\n"),
        )
        .unwrap();
        self
    }

    /// Run `ji` in the repository, with the private store and no TTY.
    ///
    /// `JI_APPROVALS_PATH` is a permitted per-test overlay on the hermetic
    /// recipe; everything else the binary sees comes from the fixture.
    pub fn ji(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run ji")
    }

    /// [`Self::ji`], not started yet.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut cmd = self.base.ji();
        cmd.args(args)
            .env("JI_APPROVALS_PATH", &self.store)
            .env_remove("JI_DIRECTIVE_FILE");
        cmd
    }

    pub fn workspace_names(&self) -> Vec<String> {
        self.base
            .jj(&[
                "--ignore-working-copy",
                "workspace",
                "list",
                "--template",
                r#"name ++ "\n""#,
            ])
            .lines()
            .map(str::to_string)
            .collect()
    }

    pub fn op_head(&self) -> String {
        self.base.jj(&[
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-n",
            "1",
            "--template",
            "id",
        ])
    }

    #[must_use]
    pub fn marker(&self) -> PathBuf {
        self.base.tmp().join("hook-ran")
    }
}

pub fn real_git(env: &TestEnv) -> PathBuf {
    let out = env
        .audited_utility(Path::new("/bin/sh"), env.path(), &["-c", "command -v git"])
        .output()
        .unwrap();
    assert!(out.status.success());
    PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
}

/// Fail one Git worktree subcommand, allowing jj's leading global arguments.
pub fn fail_git_worktree(env: &TestEnv, subcommand: &str, stderr: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let git = real_git(env);
    let script = env.path().join("fixture-git");
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    std::fs::write(&script, format!(
        "#!/bin/sh\nprevious=\nfor arg do\n  if [ \"$previous\" = worktree ] && [ \"$arg\" = {} ]; then\n    printf '%s\\n' {} >&2\n    exit 1\n  fi\n  previous=$arg\ndone\nexec {} \"$@\"\n",
        quote(subcommand), quote(stderr), quote(git.to_str().unwrap())
    )).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    env.add_config(&format!(
        "[git]\nexecutable-path = {:?}\n",
        script.to_str().unwrap()
    ));
}

/// The `ji` binary in an isolated environment, without a repository.
///
/// For the shell-integration tests, which need an isolated `HOME` but no jj
/// repo at all. Uses the same recipe, so an installed wrapper or a stray
/// `JI_*` on the developer's machine cannot reach the binary under test.
#[must_use]
pub fn ji_in(env: &TestEnv, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ji"));
    cmd.current_dir(cwd);
    cmd.env_clear();
    for (key, value) in env.env_map() {
        cmd.env(key, value);
    }
    cmd
}

// ---------------------------------------------------------------------------
// Scenario helpers
//
// The topologies and the hostile states the binaries build over `TestRepo`,
// shared so every binary breaks a workspace's link the same way and the matrix
// in `tests/workspace_link.rs` reuses the scenarios `tests/jj_integration.rs`
// builds.
// ---------------------------------------------------------------------------

/// Add a workspace at `<env>/<name>` branching from `rev`, returning its path.
pub fn add_ws(repo: &TestRepo, name: &str, rev: &str) -> PathBuf {
    let path = repo.tmp().join(name);
    repo.jj_r(
        repo.root(),
        &[
            "workspace",
            "add",
            &path.to_string_lossy(),
            "--name",
            name,
            "--revision",
            rev,
            "-m",
            &format!("{name} start"),
        ],
    );
    path
}

/// The repository's current operation heads.
///
/// The witness for "nothing was mutated": every jj operation moves it, so a test
/// that captures it before an expected refusal and compares afterwards proves no
/// snapshot, rebase or progression happened in between.
///
/// Caveat for a fixture with divergent operation heads: the read itself is pure
/// filesystem, and `TestRepo::ctx()` caches its anchor, whose one jj call is
/// `--ignore-working-copy` and so cannot snapshot. But *any* jj invocation
/// against such a repository merges the heads while loading it, so the
/// anchoring call would move the head this is meant to witness. Every current
/// caller starts from a repository with a single operation head.
#[must_use]
pub fn op_head(repo: &TestRepo) -> ji::jujutsu::OpHeads {
    ji::jujutsu::read_op_heads(&repo.ctx()).expect("read the repository's operation heads")
}

/// ji's error report on stderr without anyhow's `Stack backtrace:` section.
///
/// Fixtures run ji with `RUST_BACKTRACE=1`, so a failing command's stderr ends
/// with frames that name source paths and functions. Assert *absence* against
/// this, not the raw stderr: a word the message must not contain can appear in
/// the checkout path (`jj run` builds under `.jj/run/default/…`) or in a frame
/// name (`closest_ancestor_workspace`).
#[must_use]
pub fn without_backtrace(stderr: &str) -> &str {
    stderr
        .split_once("\n\nStack backtrace:")
        .map_or(stderr, |(message, _)| message)
}

/// Make workspace `ws` jj-stale by rewriting its `@` tree from the default
/// workspace: write `filename` in default and squash it into `<ws>@`. The
/// workspace's on-disk working copy then lags the operation that rewrote its
/// commit. A description-only rewrite is not enough: jj treats the unchanged
/// tree as fresh (jj 0.48.0, `lib/src/workspace.rs:747-756`). Only a tree change
/// leaves the workspace stale.
pub fn make_stale(repo: &TestRepo, ws: &str, filename: &str) {
    std::fs::write(repo.root().join(filename), "stale-maker").expect("write the stale-maker file");
    // cwd-based invocation: the fileset resolves relative to the repo root.
    repo.jj_at(
        repo.root(),
        &[
            "squash",
            "--from",
            "default@",
            "--into",
            &format!("{ws}@"),
            "-m",
            "external tree rewrite",
            "--",
            filename,
        ],
    );
}

/// Topology shared by the protection tests:
///   M0 (default@ stays here unless noted) ← feat-start ← F1 (feat@)
/// Returns (`m0_change_id`, `feat_path`).
pub fn protection_setup(repo: &TestRepo) -> (String, PathBuf) {
    repo.commit_file("base.txt", "base", "M0");
    let m0 = repo.change_id("@");
    let feat = add_ws(repo, "feat", &m0);
    repo.jj_at(&feat, &["new", "-m", "F1"]);
    std::fs::write(feat.join("feat.txt"), "feat-work").expect("write the feature file");
    repo.jj_at(&feat, &["describe", "-m", "F1: feature work"]);
    (m0, feat)
}

/// The pointer [`BreakMode::Dangling`] writes.
///
/// A constant rather than a literal repeated in each assertion: the tests that
/// check an advisory names the pointer are checking that *this* helper's bytes
/// survive to the message, and a second spelling in the assertion would let the
/// two drift apart silently.
pub const DANGLING_POINTER: &str = "../../nowhere/.jj/repo";

/// How to break a workspace's link to the repository it is registered in.
///
/// One variant per state [`ji::workspace_link`] can reach from the filesystem,
/// so the matrix reads as a list of states rather than a list of `fs` calls.
/// Every variant leaves the repo-side *registration* intact, which is what
/// makes these states dangerous: `jj workspace list` still reports the
/// workspace as healthy while jj cannot load it.
///
/// Only the states a real filesystem can hold are here. Corrupt *transport*
/// (bytes no jj binary emits) is not a filesystem state and is not reachable
/// through this helper.
pub enum BreakMode<'a> {
    /// `.jj/repo` names a relative path that does not exist, the way a renamed
    /// repository directory leaves it. ⇒ `LinkBreak::DanglingPointer`.
    Dangling,
    /// The healthy pointer with one `\n` appended. jj does not trim it
    /// (`file_util::path_from_bytes`), so neither may ji.
    /// ⇒ `LinkBreak::DanglingPointer`.
    TrailingNewline,
    /// `.jj` removed outright. ⇒ `LinkBreak::NoJjDir`.
    NoJjDir,
    /// `.jj` replaced by a regular file. ⇒ `LinkBreak::NoJjDir`, via metadata
    /// rather than absence.
    JjNotADirectory,
    /// `.jj/repo` removed. ⇒ `LinkBreak::MissingRepoEntry`.
    NoRepoEntry,
    /// `.jj/repo` replaced by a symlink to nothing. Distinct from
    /// [`Self::NoRepoEntry`] only in how the absence is reached, and that route
    /// is what this case covers: `metadata` follows the link, `symlink_metadata`
    /// would not.
    /// ⇒ `LinkBreak::MissingRepoEntry`.
    DanglingRepoEntryLink,
    /// `.jj/repo` replaced by a FIFO, which is neither file nor directory.
    /// ⇒ `LinkBreak::InvalidRepoEntry`.
    ///
    /// A FIFO rather than a Unix-domain socket: macOS caps `sun_path` at 104
    /// bytes, and the fixture path (`$TMPDIR` + a random suffix + the workspace
    /// name) can exceed that, since a jailed `$TMPDIR` alone can reach 95. A
    /// FIFO reaches the same classifier arm (`metadata` says neither file nor
    /// directory) with no path limit. `stat` on a FIFO does not block; only
    /// `open` would.
    FifoRepoEntry,
    /// `.jj/repo` points at a regular file that exists.
    /// ⇒ `LinkBreak::NotARepoDir`.
    PointerToFile,
    /// `.jj/repo` points at another repository's `.jj/repo`.
    /// ⇒ `LinkBreak::DifferentRepoDir`.
    PointerTo(&'a Path),
    /// `.jj/repo` holds exactly these bytes. The pointer is file *contents*, not
    /// a filename, so unlike a root path it may be non-UTF-8, which is how the
    /// escaping in a diagnostic gets a case at all.
    PointerBytes(&'a [u8]),
    /// `.jj/repo` points into a two-link symlink cycle. ELOOP is neither
    /// absence nor an answer, so this is the *indeterminate* state; it must
    /// abort, never skip. Not `chmod 000`: permission behavior
    /// varies under root and on unusual CI, ELOOP does not.
    SymlinkLoop,
}

/// Break `ws`'s link to its repository in the named way.
///
/// Takes the fixture, not just the path, because one state needs a file type
/// `std::fs` cannot create: the FIFO comes from `/usr/bin/mkfifo` run through
/// [`TestEnv::audited_utility`], so it is spawned inside the same hermetic
/// boundary and by absolute path, rather than by a bare `Command` that `PATH`
/// could redirect.
pub fn break_ws_link(repo: &TestRepo, ws: &Path, mode: BreakMode<'_>) {
    let jj_dir = ws.join(".jj");
    let repo_entry = jj_dir.join("repo");
    let write = |bytes: &[u8]| {
        std::fs::write(&repo_entry, bytes).expect("write the repository pointer");
    };
    match mode {
        BreakMode::Dangling => write(DANGLING_POINTER.as_bytes()),
        BreakMode::TrailingNewline => {
            let mut stored = std::fs::read(&repo_entry).expect("read the healthy repo pointer");
            stored.push(b'\n');
            write(&stored);
        }
        BreakMode::NoJjDir => {
            std::fs::remove_dir_all(&jj_dir).expect("remove the .jj directory");
        }
        BreakMode::JjNotADirectory => {
            std::fs::remove_dir_all(&jj_dir).expect("remove the .jj directory");
            std::fs::write(&jj_dir, b"not a directory").expect("write a file at .jj");
        }
        BreakMode::NoRepoEntry => {
            std::fs::remove_file(&repo_entry).expect("remove the repository pointer");
        }
        BreakMode::DanglingRepoEntryLink => {
            std::fs::remove_file(&repo_entry).expect("remove the repository pointer");
            std::os::unix::fs::symlink("nowhere", &repo_entry)
                .expect("symlink the repo entry at nothing");
        }
        BreakMode::FifoRepoEntry => {
            std::fs::remove_file(&repo_entry).expect("remove the repository pointer");
            let status = repo
                .env
                .audited_utility(
                    Path::new("/usr/bin/mkfifo"),
                    ws,
                    &[repo_entry.as_os_str().to_os_string()],
                )
                .status()
                .expect("spawn mkfifo");
            assert!(
                status.success(),
                "mkfifo failed at {}: {status}",
                repo_entry.display()
            );
        }
        BreakMode::PointerToFile => {
            let target = jj_dir.join("not-a-repo");
            std::fs::write(&target, b"a regular file").expect("write the pointer's target");
            write(b"not-a-repo");
        }
        BreakMode::PointerTo(repo_dir) => write(repo_dir.as_os_str().as_encoded_bytes()),
        BreakMode::PointerBytes(bytes) => write(bytes),
        BreakMode::SymlinkLoop => {
            let a = jj_dir.join("loop-a");
            let b = jj_dir.join("loop-b");
            std::os::unix::fs::symlink("loop-b", &a).expect("symlink loop-a at loop-b");
            std::os::unix::fs::symlink("loop-a", &b).expect("symlink loop-b at loop-a");
            write(b"loop-a");
        }
    }
}

/// The bytes currently in `<ws>/.jj/repo`.
///
/// For the assertions about what a diagnostic quotes: they compare against what
/// is really on disk rather than against a second copy of the literal, so a
/// helper and the message it is meant to produce cannot drift apart.
#[must_use]
pub fn stored_pointer(ws: &Path) -> Vec<u8> {
    std::fs::read(ws.join(".jj").join("repo")).expect("read the repository pointer")
}

/// Which part of a healthy workspace's link to route through a symlink.
///
/// Not a break: both must still classify `Attached`. They are the guards
/// against a future `symlink_metadata` "fix", which would reject a
/// legitimately symlinked `.jj`. jj follows symlinks, so ji must too.
pub enum Indirection {
    JjDir,
    RepoEntry,
}

/// Move `ws`'s `.jj` (or its `.jj/repo`) aside and leave a symlink in its place.
pub fn symlink_ws_link(ws: &Path, part: Indirection) {
    let (path, aside) = match part {
        Indirection::JjDir => (ws.join(".jj"), ws.join("jj-elsewhere")),
        Indirection::RepoEntry => {
            let jj_dir = ws.join(".jj");
            (jj_dir.join("repo"), jj_dir.join("repo-elsewhere"))
        }
    };
    std::fs::rename(&path, &aside).expect("move the link target aside");
    std::os::unix::fs::symlink(&aside, &path).expect("symlink the moved target back into place");
}

fn split_lines(out: &str) -> Vec<String> {
    out.lines()
        .filter(|l| !l.is_empty())
        .map(ToString::to_string)
        .collect()
}

/// Revisions reachable from `ws_head` but not from `default_head`.
#[must_use]
pub fn ws_revisions(repo: &TestRepo, ws_head: &str, default_head: &str) -> Vec<String> {
    let revset = format!("::{ws_head} ~ ::{default_head}");
    split_lines(&repo.jj_query(repo.root(), &revset, "change_id ++ \"\\n\""))
}
