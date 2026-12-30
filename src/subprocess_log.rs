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

use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use time::UtcDateTime;

use crate::jj_utils::JiDir;
use crate::state_dir::StateDir;
use crate::workspace_link::{RepoContext, is_identity_refusal};

/// The `JI_LOG=1` log's file name in `<current workspace>/.ji`.
const FILE_NAME: &str = "subprocess.log";

/// Holds the open log file, or `None` if logging is disabled or init failed.
static LOG: OnceLock<Option<Mutex<BufWriter<File>>>> = OnceLock::new();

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
/// Identity failure propagates; ordinary I/O does not. "This directory is not
/// this repository's" is a fact about the repository, not about logging, so it
/// must not be swallowed here. A `.ji` or a log file that cannot be opened, or
/// that [`StateDir`] refuses, warns and carries on unlogged.
///
/// `pub(crate)`: `commands::anchor` is the only caller and it is in this crate.
/// [`configure`] must stay fully public because the binary is a separate crate.
pub(crate) fn init_repo_relative(ctx: &RepoContext) -> Result<()> {
    init_repo_relative_with(intent(), ctx, install)
}

/// The post-anchor phase, with explicit intent and installer so tests need
/// neither process-global lock. [`StateDir`] proves the workspace before each
/// filesystem step, the opening of the log file included.
fn init_repo_relative_with(
    intent: &LogIntent,
    ctx: &RepoContext,
    install: impl FnOnce(File),
) -> Result<()> {
    if *intent != LogIntent::RepoRelative {
        return Ok(());
    }
    let target = JiDir::CurrentWorkspace(ctx);
    let opened = StateDir::open(&target)
        .context("preparing the JI_LOG=1 directory")
        .and_then(|dir| {
            dir.append(OsStr::new(FILE_NAME))
                .context("cannot open the JI_LOG=1 file")
        });
    match opened {
        Ok(file) => install(file),
        Err(e) if is_identity_refusal(&e) => return Err(e),
        Err(e) => eprintln!("(ji)::log: {e:#}"),
    }
    Ok(())
}

fn open(path: PathBuf) {
    match File::options().create(true).append(true).open(&path) {
        Ok(file) => install(file),
        Err(e) => {
            eprintln!("(ji)::log: cannot open {}: {e}", path.display());
            let _ = LOG.set(None);
        }
    }
}

fn install(file: File) {
    let _ = LOG.set(Some(Mutex::new(BufWriter::new(file))));
}

/// RFC 3339 in UTC with exactly three fractional digits, even on whole seconds.
fn log_timestamp(utc: UtcDateTime) -> impl fmt::Display {
    let date = utc.date();
    let (hour, minute, second, millis) = utc.as_hms_milli();
    fmt::from_fn(move |f| write!(f, "{date}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"))
}

/// Log a jj subprocess call. No-op if logging is not enabled.
pub fn log_subprocess(label: &str, duration: Duration) {
    log_command("jj", label, duration);
}

/// Log a Git call ji makes itself. No-op if logging is not enabled.
pub fn log_git(label: &str, duration: Duration) {
    log_command("git", label, duration);
}

fn log_command(program: &str, label: &str, duration: Duration) {
    let Some(Some(mtx)) = LOG.get() else {
        return;
    };
    let ts = log_timestamp(UtcDateTime::now());
    let ms = duration.as_millis();
    let line = format!("{ts}  {ms:>6}ms  {program} {label}\n");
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
    let ts = log_timestamp(UtcDateTime::now());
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
    let ts = log_timestamp(UtcDateTime::now());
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

    #[test]
    fn log_timestamp_pads_and_truncates_to_milliseconds() {
        let at = UtcDateTime::UNIX_EPOCH + Duration::new(3_723, 7_999_999);
        assert_eq!(log_timestamp(at).to_string(), "1970-01-01T01:02:03.007Z");
    }

    #[test]
    fn log_timestamp_rolls_over_at_utc_midnight() {
        let midnight = UtcDateTime::UNIX_EPOCH + Duration::from_hours(24);
        let before = midnight - Duration::from_nanos(1);
        assert_eq!(
            log_timestamp(before).to_string(),
            "1970-01-01T23:59:59.999Z"
        );
        assert_eq!(
            log_timestamp(midnight).to_string(),
            "1970-01-02T00:00:00.000Z"
        );
    }

    /// With no `.ji`, `StateDir::open` proves before opening the workspace root,
    /// creating `.ji`, opening it, looking for `.jj`, `.git`, and the ignore file,
    /// and creating, writing, and publishing the ignore file: indices 0 to 8. This
    /// one precedes the log's open.
    const LOG_OPEN_PROOF: usize = 9;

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
            let mut installed = false;
            let error = init_repo_relative_with(&LogIntent::RepoRelative, &ctx, |_| {
                installed = true;
            })
            .unwrap_err();
            assert!(!installed, "{mode:?}: no log may be installed");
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
        assert_logger_refusal(LOG_OPEN_PROOF);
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
        let mut installed = false;
        let result = init_repo_relative_with(&LogIntent::RepoRelative, &ctx, |_| {
            installed = true;
        });

        assert!(!installed, "a refused logger must install nothing");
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
            // Moving A aside also moves its prepared .ji, leaving the real B
            // tree at the current pathname entirely untouched.
            if n == LOG_OPEN_PROOF {
                assert!(current.join(".ji/.gitignore").is_file());
                std::fs::rename(&current, &old_current).unwrap();
                std::fs::rename(&other, &current).unwrap();
            }
        });
        let mut installed = false;
        let result = init_repo_relative_with(&LogIntent::RepoRelative, &ctx, |_| {
            installed = true;
        });

        assert!(!installed, "the final guard must prevent the open");
        assert!(
            retained.join(".ji/.gitignore").is_file(),
            "preparation ran on A"
        );
        assert!(
            !retained.join(".ji/subprocess.log").exists(),
            "the log must not be created in A either, once A has moved"
        );
        for path in [".ji", ".ji/subprocess.log", ".config/ji.toml"] {
            assert!(
                !ctx.current_workspace_root().join(path).exists(),
                "created {path} in B"
            );
        }
        assert_eq!(
            ctx.proofs_taken(),
            LOG_OPEN_PROOF + 1,
            "the open's own proof must refuse"
        );
        let err = result.expect_err("the current workspace was replaced after preparation");
        assert_eq!(
            format!("{err:#}"),
            format!(
                "cannot open the JI_LOG=1 file: the directory is no longer this repository's: \
                 the current workspace at {} is no longer usable as a workspace of this \
                 repository: the repository directory {} belongs to a different repository",
                crate::approvals::render_path(ctx.current_workspace_root()),
                crate::approvals::render_path(&ctx.current_workspace_root().join(".jj/repo")),
            ),
            "the open's own current-workspace guard must refuse"
        );
    }

    #[test]
    fn logger_init_opens_in_the_intact_current_workspace() {
        let (_env, ctx, _other) = logger_fixture();
        let log = ctx.current_workspace_root().join(".ji/subprocess.log");
        for expected in ["line\n", "line\nline\n"] {
            init_repo_relative_with(&LogIntent::RepoRelative, &ctx, |mut file| {
                file.write_all(b"line\n").unwrap();
            })
            .unwrap();
            assert_eq!(std::fs::read_to_string(&log).unwrap(), expected);
        }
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
    fn repo_relative_logging_separates_identity_from_ordinary_io() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        // Anchored *from* the linked workspace: JI_LOG=1 targets the current
        // workspace, not the default one, so that is the directory to break.
        let mut ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        let ji = linked[0].join(".ji");
        let installs = |ctx: &RepoContext, intent: &LogIntent| {
            let mut installed = false;
            init_repo_relative_with(intent, ctx, |_| installed = true).map(|()| installed)
        };

        // Other intents touch nothing.
        for intent in [
            LogIntent::Disabled,
            LogIntent::ExplicitPath(tmp.path().join("explicit.log")),
        ] {
            assert!(!installs(&ctx, &intent).unwrap(), "{intent:?}");
            assert!(!ji.exists(), "{intent:?}");
        }
        // Happy path, so the failures below cannot be an artefact of an
        // unusable fixture.
        assert!(installs(&ctx, &LogIntent::RepoRelative).unwrap());

        // Best-effort half: ordinary I/O, with the identity intact. A regular
        // file where `.ji` belongs, then a directory where the log belongs.
        std::fs::remove_dir_all(&ji).unwrap();
        std::fs::write(&ji, b"not a directory").unwrap();
        ctx.set_phase_hook(|_| {});
        assert!(
            !installs(&ctx, &LogIntent::RepoRelative).unwrap(),
            "an ordinary log-directory failure warns and carries on unlogged"
        );
        assert_eq!(
            ctx.proofs_taken(),
            3,
            "proofs before opening the root, creating `.ji`, and opening it"
        );
        std::fs::remove_file(&ji).unwrap();
        std::fs::create_dir_all(ji.join(FILE_NAME)).unwrap();
        assert!(
            !installs(&ctx, &LogIntent::RepoRelative).unwrap(),
            "an ordinary log-file failure warns and carries on unlogged"
        );

        // A root that can be searched but not opened is still this
        // repository's: every proof passes.
        let mode = |mode| {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&linked[0], std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o311);
        let unreadable = installs(&ctx, &LogIntent::RepoRelative);
        mode(0o755);
        assert!(
            !unreadable.unwrap(),
            "a root that cannot be opened warns and carries on unlogged"
        );

        // Fail-loud half: repository identity.
        std::fs::write(linked[0].join(".jj").join("repo"), b"/nonexistent/repo").unwrap();
        assert!(
            installs(&ctx, &LogIntent::RepoRelative).is_err(),
            "repository-identity failure propagates; only an ordinary log \
             failure is best-effort"
        );
    }
}
