//! Binary-level integration tests for `ji`'s parent-shell cd behavior.
//!
//! Each test runs the real `ji` binary (`CARGO_BIN_EXE_ji`) in a temp jj repo
//! with an isolated shell env (`HOME`/`XDG_CONFIG_HOME`/`ZDOTDIR`/`SHELL`, null stdin,
//! and a controlled `JI_DIRECTIVE_FILE`), so a developer's real installed
//! wrapper can't affect the result. These assert exit status / target path /
//! quiet stderr / rescue wording — not the exact diagnosed reason (the
//! process-tree walk sees the real ancestor shell), which is covered by the
//! pure `cd_reason` unit tests in `src/shell.rs`.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

mod common;

use common::TestRepo;

struct Repo {
    base: TestRepo,
    feature_ws: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let base = TestRepo::with_layout(common::LAYOUT_FLAT);
        std::fs::write(base.root().join("README"), "hi").unwrap();
        base.jj(&["describe", "-m", "init"]);
        // Second workspace named "feature" (jj creates the directory), with a
        // distinct change so an adaptive close into default has something to do.
        let feature_ws = base.tmp().join("feature");
        base.jj(&[
            "workspace",
            "add",
            "--revision",
            "@-",
            "--name",
            "feature",
            feature_ws.to_str().unwrap(),
        ]);
        std::fs::write(feature_ws.join("feat.txt"), "x").unwrap();
        base.jj_at(&feature_ws, &["describe", "-m", "feature work"]);
        Self { base, feature_ws }
    }

    fn default_ws(&self) -> &Path {
        self.base.root()
    }

    /// Point `feature`'s `.jj/repo` at a path that does not exist, leaving the
    /// directory and its registration intact. `switch` must still be able to
    /// reach a workspace in this state.
    fn break_feature_link(&self) {
        common::break_ws_link(&self.base, &self.feature_ws, common::BreakMode::Dangling);
    }

    /// Run `ji` from `cwd` with the fixture's environment. `directive` controls
    /// `JI_DIRECTIVE_FILE`: `None` = unset, `Some(path)` = set (wrapper active),
    /// `Some("")` = empty.
    ///
    /// `HOME`/`XDG_CONFIG_HOME` already come from the hermetic recipe, so a
    /// developer's real installed wrapper cannot affect the result. `ZDOTDIR`
    /// and `SHELL` are permitted per-test overlays, because `ji` branches on
    /// them and these tests are about that branch.
    fn run(&self, cwd: &Path, args: &[&str], directive: Option<&str>) -> Output {
        let mut c = self.base.ji();
        c.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null()) // non-TTY -> install never prompts/hangs
            .env("ZDOTDIR", self.base.env.home())
            .env("SHELL", "/bin/zsh");
        match directive {
            None => {
                c.env_remove("JI_DIRECTIVE_FILE");
            }
            Some(v) => {
                c.env("JI_DIRECTIVE_FILE", v);
            }
        }
        c.output().expect("run ji")
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn switch_unwrapped_exits_nonzero_with_clean_cd_note() {
    let r = Repo::new();
    let o = r.run(r.default_ws(), &["switch", "feature"], None);
    let e = stderr(&o);
    assert!(!o.status.success(), "expected non-zero; stderr: {e}");
    assert!(e.contains("(ji)::cd"), "missing cd note: {e}");
    assert!(
        e.contains("feature"),
        "hint should name the target path: {e}"
    );
    assert!(
        !e.contains("Error:"),
        "should be a clean exit, not an anyhow dump: {e}"
    );
}

#[test]
fn switch_wrapped_writes_cd_directive() {
    let r = Repo::new();
    let directive = r.base.tmp().join("directive");
    let o = r.run(
        r.default_ws(),
        &["switch", "feature"],
        Some(directive.to_str().unwrap()),
    );
    assert!(o.status.success(), "expected 0; stderr: {}", stderr(&o));
    let written = std::fs::read_to_string(&directive).unwrap_or_default();
    assert!(
        written.starts_with("cd '"),
        "expected a cd directive, got: {written:?}"
    );
    assert!(
        written.contains("feature"),
        "directive should target feature: {written:?}"
    );
}

#[test]
fn switch_into_a_broken_workspace_warns_and_still_goes_there() {
    // A workspace with a usable root is a valid destination even when it is not
    // usable as a workspace of this repository. `switch` runs no jj command
    // there, only writes a `cd` directive, and the user has to stand there to
    // repair it.
    let r = Repo::new();
    r.break_feature_link();
    let directive = r.base.tmp().join("directive");
    let o = r.run(
        r.default_ws(),
        &["switch", "feature"],
        Some(directive.to_str().unwrap()),
    );
    let e = stderr(&o);
    assert!(o.status.success(), "expected 0; stderr: {e}");

    let written = std::fs::read_to_string(&directive).unwrap_or_default();
    assert!(
        written.contains("feature"),
        "the cd must still happen: {written:?}"
    );
    assert!(
        e.contains("names a path that does not exist"),
        "the warning must name the cause: {e}"
    );
    assert!(
        e.contains("jj workspace update-stale") || e.contains("jj workspace forget"),
        "and the repair: {e}"
    );
}

#[test]
fn switch_into_a_workspace_with_no_directory_is_refused() {
    // The other half of the table: nothing to cd to, so nothing to warn about.
    // The directory is removed *without* forgetting, so jj's workspace list
    // reports the `<Error…>` sentinel and ji sees `RootUnavailable`.
    let r = Repo::new();
    std::fs::remove_dir_all(&r.feature_ws).unwrap();
    let directive = r.base.tmp().join("directive");
    let o = r.run(
        r.default_ws(),
        &["switch", "feature"],
        Some(directive.to_str().unwrap()),
    );
    let e = stderr(&o);
    assert!(!o.status.success(), "expected non-zero; stderr: {e}");
    assert!(
        e.contains("destination unavailable"),
        "unexpected error: {e}"
    );
    assert!(
        !directive.exists() || std::fs::read_to_string(&directive).unwrap().is_empty(),
        "a refused switch must not emit a cd directive"
    );
}

#[test]
fn create_if_necessary_switches_into_a_broken_workspace_with_the_same_warning() {
    // `create_or_switch` bypasses `commands::switch`, so it needs its own check.
    let r = Repo::new();
    r.break_feature_link();
    let directive = r.base.tmp().join("directive");
    let o = r.run(
        r.default_ws(),
        &["new", "feature", "--create-if-necessary"],
        Some(directive.to_str().unwrap()),
    );
    let e = stderr(&o);
    assert!(o.status.success(), "expected 0; stderr: {e}");
    assert!(
        e.contains("names a path that does not exist"),
        "the same warning must reach this route: {e}"
    );
    let written = std::fs::read_to_string(&directive).unwrap_or_default();
    assert!(
        written.contains("feature"),
        "unexpected directive: {written:?}"
    );
}

#[test]
fn create_if_necessary_refuses_a_workspace_with_no_directory() {
    let r = Repo::new();
    std::fs::remove_dir_all(&r.feature_ws).unwrap();
    let o = r.run(
        r.default_ws(),
        &["new", "feature", "--create-if-necessary"],
        Some(r.base.tmp().join("directive").to_str().unwrap()),
    );
    let e = stderr(&o);
    assert!(!o.status.success(), "expected non-zero; stderr: {e}");
    assert!(
        e.contains("destination unavailable"),
        "unexpected error: {e}"
    );
}

#[test]
fn new_unwrapped_exits_zero_with_hint() {
    let r = Repo::new();
    let o = r.run(
        r.default_ws(),
        &[
            "new",
            "scratch",
            "--path",
            r.base.tmp().join("scratch").to_str().unwrap(),
        ],
        None,
    );
    assert!(
        o.status.success(),
        "new should exit 0; stderr: {}",
        stderr(&o)
    );
    assert!(
        stderr(&o).contains("(ji)::cd"),
        "expected a cd hint: {}",
        stderr(&o)
    );
}

#[test]
fn empty_directive_on_switch_is_unavailable_nonzero() {
    let r = Repo::new();
    let o = r.run(r.default_ws(), &["switch", "feature"], Some(""));
    assert!(
        !o.status.success(),
        "empty JI_DIRECTIVE_FILE must not be a silent success; stderr: {}",
        stderr(&o)
    );
    assert!(stderr(&o).contains("(ji)::cd"));
}

#[test]
fn close_default_is_refused() {
    let r = Repo::new();
    // From the default workspace, source resolves to the cwd (default) → refused.
    let o = r.run(r.default_ws(), &["close", "feature"], None);
    let e = stderr(&o);
    assert!(
        !o.status.success(),
        "closing default must be refused; stderr: {e}"
    );
    assert!(
        e.contains("refusing to close the default workspace"),
        "stderr: {e}"
    );
    // The guard fires before any mutation — nothing is removed.
    assert!(
        r.feature_ws.exists() && r.default_ws().join("README").exists(),
        "the refused close must remove nothing"
    );
}

#[test]
fn closing_the_current_workspace_with_delete_files_exits_quietly() {
    let r = Repo::new();
    let o = r.run(
        &r.feature_ws,
        &["close", "--method", "detach", "--delete-files"],
        None,
    );
    let e = stderr(&o);
    assert!(
        o.status.code() == Some(1),
        "rescue (stranded cwd) must exit non-zero; stderr: {e}"
    );
    assert!(
        e.contains("current directory was removed"),
        "expected rescue escape; stderr: {e}"
    );
    assert!(
        e.contains("run: cd '"),
        "rescue should print a quoted cd target; stderr: {e}"
    );
    assert!(e.contains("(ji)::cd"), "missing rescue line: {e}");
    assert!(
        !e.lines().any(|line| line.starts_with("Error:")),
        "rescue must exit quietly: {e}"
    );
}

#[test]
fn benign_close_keeps_dir_exits_zero_with_hint() {
    let r = Repo::new();
    // Close feature into default without --delete-files: the dir survives → benign.
    let o = r.run(&r.feature_ws, &["close", "default"], None);
    let e = stderr(&o);
    assert!(
        o.status.success(),
        "benign close should exit 0; stderr: {e}"
    );
    assert!(e.contains("(ji)::cd"), "expected a cd hint: {e}");
    assert!(
        r.feature_ws.exists(),
        "the workspace dir should survive a close without --delete-files"
    );
}

#[test]
fn install_with_yes_writes_without_prompt() {
    let r = Repo::new();
    let o = r.run(
        r.default_ws(),
        &["config", "shell", "install", "zsh", "--yes"],
        None,
    );
    assert!(o.status.success(), "stderr: {}", stderr(&o));
    assert!(r.base.env.home().join(".config/ji/init.zsh").exists());
}

#[test]
fn install_non_tty_does_not_hang_or_prompt() {
    let r = Repo::new();
    let o = r.run(r.default_ws(), &["config", "shell", "install", "zsh"], None);
    assert!(
        o.status.success(),
        "install should succeed non-interactively; stderr: {}",
        stderr(&o)
    );
    // It wrote the managed file rather than waiting for input.
    assert!(r.base.env.home().join(".config/ji/init.zsh").exists());
}

#[test]
fn install_single_shell_output_is_stable() {
    // No repository here. This is a dry-run of shell installation, so it needs
    // an isolated HOME and nothing else.
    let env = common::TestEnv::new();
    let home = env.home();
    std::fs::write(home.join(".zshrc"), "").unwrap();

    let o = common::ji_in(&env, home)
        .args(["config", "shell", "install", "zsh", "--dry-run"])
        .stdin(Stdio::null())
        .env("ZDOTDIR", home)
        .env("SHELL", "/bin/zsh")
        .env_remove("JI_DIRECTIVE_FILE")
        .output()
        .expect("run ji");

    assert!(o.status.success(), "stderr: {}", stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("--- "), "stdout: {s}");
    assert!(s.contains("+++ "), "stdout: {s}");
    assert!(s.contains("# >>> ji shell integration >>>"), "stdout: {s}");
}
