//! Opt-in subprocess call logging.
//!
//! `JI_LOG=1` logs to the current workspace's `.ji/subprocess.log`;
//! `JI_LOG=<path>` logs to that file. There is no log rotation; delete the
//! file manually.
//!
//! Two-phase, because the two modes need different things. `LOG` is a
//! `OnceLock` and permits exactly one initialization, so the variable is parsed
//! once into a [`LogIntent`] and acted on at whichever moment that intent can be
//! satisfied:
//!
//! - `ExplicitPath` is independent of any repository, so it opens at process
//!   start ([`configure`]).
//! - `RepoRelative` names a directory inside the current workspace, and writing
//!   there means proving that workspace is still this repository's. That proof
//!   needs an anchored `RepoContext`, so it waits until `commands::anchor`
//!   supplies one ([`init_repo_relative`]).
//!
//! Repository discovery is unlogged in both modes (`LogPolicy` in
//! `jujutsu.rs`), so the two capture the same call set. A command that never
//! anchors (`ji config shell …`) logs nothing under `JI_LOG=1`; it also makes no
//! jj call, so there is nothing to lose.

use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

use crate::jj_utils::{self, JiDir};
use crate::workspace_link::RepoContext;

/// Holds the open log file, or `None` if logging is disabled or init failed.
static LOG: OnceLock<Option<Mutex<BufWriter<std::fs::File>>>> = OnceLock::new();

/// The parsed `JI_LOG` value. Read once; both phases consult it.
static INTENT: OnceLock<LogIntent> = OnceLock::new();

/// What `JI_LOG` asks for.
///
/// Private, along with [`intent`] and [`LogIntent::parse`]: the tests are in
/// this module, the binary needs only [`configure`], and repository code needs
/// only [`init_repo_relative`].
#[derive(Clone, Debug, PartialEq, Eq)]
enum LogIntent {
    Disabled,
    /// A path that needs no repository, so it can open immediately.
    ExplicitPath(PathBuf),
    /// `<current workspace>/.ji/subprocess.log`, which needs an anchored
    /// context before anything may be written.
    RepoRelative,
}

impl LogIntent {
    /// Pure, so the mapping is testable without touching the process
    /// environment: `cargo test` runs tests in parallel threads of one process,
    /// where mutating `JI_LOG` would race every other test.
    fn parse(value: Option<String>) -> Self {
        match value {
            Some(v) if v == "1" => Self::RepoRelative,
            Some(v) if !v.is_empty() => Self::ExplicitPath(PathBuf::from(v)),
            _ => Self::Disabled,
        }
    }
}

/// The parsed intent, read from the environment on first use.
fn intent() -> &'static LogIntent {
    INTENT.get_or_init(|| LogIntent::parse(std::env::var("JI_LOG").ok()))
}

/// Phase one: open the log now if it needs no repository.
///
/// Call once, at process start. `Disabled` and `RepoRelative` leave `LOG` unset,
/// so [`log_subprocess`] is a no-op until phase two runs, or forever for an
/// entry point that never anchors.
pub fn configure() {
    if let LogIntent::ExplicitPath(path) = intent() {
        open(path.clone());
    }
}

/// Phase two: open `<current workspace>/.ji/subprocess.log`.
///
/// The second of the two identity proofs lives in [`init_repo_relative_with`],
/// not in [`prepare_repo_relative`]: that is where the opener runs, and a proof
/// made anywhere else says nothing about the open.
///
/// `pub(crate)`: `commands::anchor` is the only caller and it is in this crate.
/// [`configure`] must stay fully public because the binary is a separate crate.
pub(crate) fn init_repo_relative(ctx: &RepoContext) -> Result<()> {
    init_repo_relative_with(intent(), ctx, open)
}

/// The post-anchor phase, with explicit intent and opener so tests need neither
/// process-global lock. The final proof stays beside the actual opener call.
fn init_repo_relative_with(
    intent: &LogIntent,
    ctx: &RepoContext,
    open: impl FnOnce(PathBuf),
) -> Result<()> {
    let Some(path) = prepare_repo_relative(intent, ctx)? else {
        return Ok(());
    };
    ctx.ensure_current_workspace()
        .context("proving the current workspace before opening the JI_LOG=1 file")?;
    open(path);
    Ok(())
}

/// Everything phase two does before the open, and nothing global.
///
/// Split out so a test can drive the real path with an explicit intent: the two
/// `OnceLock`s would otherwise make an in-process test bind the whole test
/// binary. It therefore touches neither lock; an unprepared log leaves `LOG`
/// unset, which already makes [`log_subprocess`] a no-op.
///
/// Identity failure propagates; ordinary I/O does not. "This directory is not
/// this repository's" is a fact about the repository, not about logging, so it
/// must not be swallowed here. An uncreatable log directory warns and carries
/// on unlogged.
fn prepare_repo_relative(intent: &LogIntent, ctx: &RepoContext) -> Result<Option<PathBuf>> {
    if *intent != LogIntent::RepoRelative {
        return Ok(None);
    }
    // The first of the two identity proofs rides `ensure_ji_dir`, which proves
    // the directory before each of its own filesystem steps.
    match jj_utils::ensure_ji_dir(JiDir::CurrentWorkspace(ctx)) {
        Ok(ji_dir) => Ok(Some(ji_dir.join("subprocess.log"))),
        Err(e) if crate::workspace_link::is_identity_refusal(&e) => {
            Err(e).context("preparing the JI_LOG=1 directory")
        }
        Err(e) => {
            eprintln!("(ji)::log: failed to create .ji directory: {e:#}");
            Ok(None)
        }
    }
}

fn open(path: PathBuf) {
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(file) => {
            let _ = LOG.set(Some(Mutex::new(BufWriter::new(file))));
        }
        Err(e) => {
            eprintln!("(ji)::log: cannot open {}: {e}", path.display());
            let _ = LOG.set(None);
        }
    }
}

/// Log a jj subprocess call. No-op if logging is not enabled.
pub fn log_subprocess(label: &str, duration: Duration) {
    let Some(Some(mtx)) = LOG.get() else {
        return;
    };
    let ts = humantime::format_rfc3339_millis(SystemTime::now());
    let ms = duration.as_millis();
    let line = format!("{ts}  {ms:>6}ms  jj {label}\n");
    if let Ok(mut w) = mtx.lock() {
        let _ = w.write_all(line.as_bytes());
        let _ = w.flush();
    }
}

/// Log an observation the session recorded, such as `default=stale`. No-op
/// if logging is not enabled. Lets an end-to-end test wait for the moment
/// ji noticed something instead of sleeping.
pub fn log_observation(what: &str) {
    let Some(Some(mtx)) = LOG.get() else {
        return;
    };
    let ts = humantime::format_rfc3339_millis(SystemTime::now());
    let line = format!("{ts}  observe {what}\n");
    if let Ok(mut w) = mtx.lock() {
        let _ = w.write_all(line.as_bytes());
        let _ = w.flush();
    }
}

/// Log a hook subprocess call. No-op if logging is not enabled.
pub fn log_hook(hook_label: &str, cmd: &str, duration: Duration) {
    let Some(Some(mtx)) = LOG.get() else {
        return;
    };
    let ts = humantime::format_rfc3339_millis(SystemTime::now());
    let ms = duration.as_millis();
    let line = format!("{ts}  {ms:>6}ms  hook:{hook_label}  {cmd}\n");
    if let Ok(mut w) = mtx.lock() {
        let _ = w.write_all(line.as_bytes());
        let _ = w.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_logger_refusal(proof: usize) {
        use crate::workspace_link::test_support::{RefusalMode, repo_tree};

        let mut classified = Vec::new();
        for mode in RefusalMode::ALL {
            let tmp = tempfile::TempDir::new().unwrap();
            let (repo, linked) = repo_tree(tmp.path(), 1);
            let mut ctx = RepoContext::anchor_between(&linked[0], &repo).unwrap();
            let current = linked[0].clone();
            ctx.set_phase_hook(move |n| {
                if n == proof {
                    mode.apply(&current);
                }
            });
            let mut opened = false;
            let error = init_repo_relative_with(&LogIntent::RepoRelative, &ctx, |_| {
                opened = true;
            })
            .unwrap_err();
            assert!(!opened, "{mode:?}: the opener must not run");
            assert_eq!(ctx.proofs_taken(), proof + 1, "{mode:?}");
            assert!(!linked[0].join(".ji/subprocess.log").exists());
            if proof == 0 || matches!(mode, RefusalMode::Replacement) {
                assert!(!linked[0].join(".ji").exists());
            } else {
                assert!(linked[0].join(".ji/.gitignore").is_file());
            }
            classified.push((
                format!("{mode:?}"),
                crate::workspace_link::is_identity_refusal(&error),
            ));
        }
        assert!(classified.iter().all(|(_, typed)| *typed), "{classified:?}");
    }

    #[test]
    fn identity_classification_logger_preparation() {
        assert_logger_refusal(0);
    }

    #[test]
    fn identity_classification_logger_open() {
        assert_logger_refusal(3);
    }

    fn logger_fixture() -> (ji_test_support::TestEnv, RepoContext, PathBuf) {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo-a");
        let other = env.path().join("repo-b");
        for path in [&root, &other] {
            std::fs::create_dir_all(path).unwrap();
            env.jj(path, &["git", "init", "--no-colocate"]);
        }
        let current = env.path().join("current");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "current",
                current.to_str().unwrap(),
            ],
        );
        let ctx = RepoContext::anchor_between_with_env(
            &std::fs::canonicalize(current).unwrap(),
            &std::fs::canonicalize(root).unwrap(),
            crate::jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        (env, ctx, other)
    }

    #[test]
    fn logger_init_refuses_a_replaced_root_before_preparation() {
        let (env, mut ctx, other) = logger_fixture();
        std::fs::rename(ctx.root(), env.path().join("repo-a-retained")).unwrap();
        std::fs::rename(other, ctx.root()).unwrap();
        ctx.set_phase_hook(|_| {});
        let mut opened = None;
        let result = init_repo_relative_with(&LogIntent::RepoRelative, &ctx, |path| {
            opened = Some(path);
        });

        assert!(
            opened.is_none(),
            "a refused logger must never invoke its opener"
        );
        for root in [ctx.root(), ctx.current_workspace_root()] {
            for path in [".ji", ".ji/subprocess.log", ".config/ji.toml"] {
                assert!(!root.join(path).exists(), "created {path} in B's tree");
            }
        }
        let err = result.expect_err("the root now resolves to real repository B");
        assert!(crate::workspace_link::is_identity_refusal(&err), "{err:#}");
        assert_eq!(ctx.proofs_taken(), 1, "the directory's first proof refuses");
    }

    #[test]
    fn logger_init_re_proves_the_current_workspace_before_opening() {
        let (env, mut ctx, other) = logger_fixture();
        let current = ctx.current_workspace_root().to_path_buf();
        let retained = env.path().join("current-retained");
        let old_current = retained.clone();
        ctx.set_phase_hook(move |n| {
            // With no .ji, preparation proves before mkdir, the .gitignore
            // exclusive create, and its write: indices 0, 1, 2. Index 3 is the opener's
            // own guard. Moving A aside also moves its prepared .ji, leaving
            // the real B tree at the current pathname entirely untouched.
            if n == 3 {
                assert!(current.join(".ji/.gitignore").is_file());
                std::fs::rename(&current, &old_current).unwrap();
                std::fs::rename(&other, &current).unwrap();
            }
        });
        let mut opened = None;
        let result = init_repo_relative_with(&LogIntent::RepoRelative, &ctx, |path| {
            opened = Some(path);
        });

        assert!(opened.is_none(), "the final guard must prevent the open");
        assert!(
            retained.join(".ji/.gitignore").is_file(),
            "preparation ran on A"
        );
        for path in [".ji", ".ji/subprocess.log", ".config/ji.toml"] {
            assert!(
                !ctx.current_workspace_root().join(path).exists(),
                "created {path} in B"
            );
        }
        assert_eq!(ctx.proofs_taken(), 4, "the opener's own proof must refuse");
        let err = result.expect_err("the current workspace was replaced after preparation");
        assert_eq!(
            format!("{err:#}"),
            format!(
                "proving the current workspace before opening the JI_LOG=1 file: \
                 the current workspace at {} is no longer usable as a workspace of this \
                 repository: the repository directory {} belongs to a different repository",
                crate::approvals::render_path(ctx.current_workspace_root()),
                crate::approvals::render_path(&ctx.current_workspace_root().join(".jj/repo")),
            ),
            "the opener's own current-workspace guard must refuse"
        );
    }

    #[test]
    fn logger_init_opens_in_the_intact_current_workspace() {
        let (_env, ctx, _other) = logger_fixture();
        let mut opened = None;
        init_repo_relative_with(&LogIntent::RepoRelative, &ctx, |path| {
            opened = Some(path);
        })
        .unwrap();
        assert_eq!(
            opened,
            Some(ctx.current_workspace_root().join(".ji/subprocess.log"))
        );
        assert!(
            !ctx.root().join(".ji").exists(),
            "logging belongs to the current workspace"
        );
    }

    #[test]
    fn an_unset_or_empty_ji_log_disables_logging() {
        assert_eq!(LogIntent::parse(None), LogIntent::Disabled);
        assert_eq!(LogIntent::parse(Some(String::new())), LogIntent::Disabled);
    }

    #[test]
    fn the_literal_one_selects_repo_relative_logging() {
        assert_eq!(
            LogIntent::parse(Some("1".to_string())),
            LogIntent::RepoRelative
        );
    }

    #[test]
    fn any_other_value_is_an_explicit_path() {
        assert_eq!(
            LogIntent::parse(Some("/tmp/ji.log".to_string())),
            LogIntent::ExplicitPath(PathBuf::from("/tmp/ji.log"))
        );
        // Only the exact string "1" means repo-relative, so a file literally
        // named `1` needs `./1`.
        assert_eq!(
            LogIntent::parse(Some("./1".to_string())),
            LogIntent::ExplicitPath(PathBuf::from("./1"))
        );
    }

    #[test]
    fn repo_relative_preparation_separates_identity_from_ordinary_io() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        // Anchored *from* the linked workspace: JI_LOG=1 targets the current
        // workspace, not the default one, so that is the directory to break.
        let mut ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        // Happy path first, so the failures below cannot be an artefact of an
        // unusable fixture.
        assert_eq!(
            prepare_repo_relative(&LogIntent::RepoRelative, &ctx).unwrap(),
            Some(linked[0].join(".ji").join("subprocess.log"))
        );
        // Other intents prepare nothing at all.
        assert_eq!(
            prepare_repo_relative(&LogIntent::Disabled, &ctx).unwrap(),
            None
        );

        // Best-effort half: ordinary directory I/O. A regular file where
        // `.ji` belongs fails `create_dir_all` with the identity intact.
        let ji = linked[0].join(".ji");
        std::fs::remove_dir_all(&ji).unwrap();
        std::fs::write(&ji, b"not a directory").unwrap();
        ctx.set_phase_hook(|_| {});
        assert_eq!(
            prepare_repo_relative(&LogIntent::RepoRelative, &ctx).unwrap(),
            None,
            "an ordinary log-directory failure warns and carries on unlogged"
        );
        assert_eq!(
            ctx.proofs_taken(),
            1,
            "the creation followed a successful proof"
        );
        std::fs::remove_file(&ji).unwrap();

        // Fail-loud half: repository identity.
        std::fs::write(linked[0].join(".jj").join("repo"), b"/nonexistent/repo").unwrap();
        assert!(
            prepare_repo_relative(&LogIntent::RepoRelative, &ctx).is_err(),
            "repository-identity failure propagates; only an ordinary log \
             failure is best-effort"
        );
    }
}
