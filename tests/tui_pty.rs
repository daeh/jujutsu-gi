//! End to end on a pseudo-terminal: the real binary, the real terminal
//! handling, keys sent as bytes, and the screen read back through vt100.

mod common;

use std::ffi::OsString;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::time::Duration;

use common::TestRepo;
use common::pty::{PtySession, QueryMatcher, session_env};

// ---------------------------------------------------------------------------
// Harness self-tests

#[test]
fn the_matcher_answers_a_query_split_at_every_point_exactly_once() {
    let stream = b"ab\x1b[6ncd\x1b[6n";
    for split in 0..=stream.len() {
        let mut matcher = QueryMatcher::default();
        let found = matcher.feed(&stream[..split]) + matcher.feed(&stream[split..]);
        assert_eq!(found, 2, "split at {split}");
    }
    let mut matcher = QueryMatcher::default();
    let found: usize = stream.iter().map(|b| matcher.feed(&[*b])).sum();
    assert_eq!(found, 2, "byte by byte");
    let mut matcher = QueryMatcher::default();
    assert_eq!(matcher.feed(b"\x1b[6\x1b[6n"), 1, "a false start");
}

#[test]
fn the_child_environment_is_exactly_the_session_recipe() {
    let repo = TestRepo::new();
    let session = PtySession::spawn(&repo.env, Path::new("/usr/bin/env"), &[], repo.root(), &[]);
    session.wait_eof();
    let printed = String::from_utf8_lossy(&session.output()).replace("\r\n", "\n");
    let mut seen: Vec<(String, String)> = printed
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    seen.sort();
    let expected: Vec<(String, String)> = session_env(&repo.env, &[])
        .into_iter()
        .map(|(k, v)| (k.into_string().unwrap(), v.into_string().unwrap()))
        .collect();
    assert_eq!(seen, expected);
    drop(session);
}

#[test]
fn a_wait_that_times_out_panics_with_the_screen_and_cleans_up() {
    let repo = TestRepo::new();
    let mut pid = 0;
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let session = PtySession::spawn(
            &repo.env,
            Path::new("/bin/sh"),
            &["-c", "printf zzshown; sleep 60 & sleep 60"],
            repo.root(),
            &[],
        );
        pid = session.pid();
        session.wait_text("zzshown");
        session.wait_for_within(Duration::from_millis(300), "never", |_| false);
    }));
    let message = result.expect_err("the wait panics");
    let text = message
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        text.contains("zzshown"),
        "the panic shows the screen: {text}"
    );
    let group = rustix::process::Pid::from_raw(pid.cast_signed()).unwrap();
    assert_eq!(
        rustix::process::test_kill_process_group(group),
        Err(rustix::io::Errno::SRCH),
        "the whole group is gone"
    );
}

#[test]
fn finish_fails_a_child_that_exits_non_zero() {
    let repo = TestRepo::new();
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let session = PtySession::spawn(
            &repo.env,
            Path::new("/bin/sh"),
            &["-c", "printf zzready; read x; exit 3"],
            repo.root(),
            &[],
        );
        session.wait_text("zzready");
        session.finish();
    }));
    assert!(result.is_err(), "a non-zero exit fails the case");
}

#[test]
fn a_query_written_in_two_writes_is_answered_once() {
    let repo = TestRepo::new();
    let session = PtySession::spawn(
        &repo.env,
        Path::new("/bin/sh"),
        &[
            "-c",
            "stty raw -echo; printf '\\033['; sleep 0.2; printf '6n'; \
             dd bs=1 count=6 2>/dev/null | od -c | head -1; printf zzdone",
        ],
        repo.root(),
        &[],
    );
    session.wait_text("zzdone");
    assert_eq!(session.queries(), 1);
    assert!(session.screen().contains('R'), "{}", session.screen());
    drop(session);
}

// ---------------------------------------------------------------------------
// Cases

/// A repository whose checked-in config puts workspaces under the fixture
/// root, plus `extra` config lines.
fn repo_with_config(extra: &str) -> TestRepo {
    let repo = TestRepo::new();
    let dir = repo.root().join(".config");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("ji.toml"),
        format!(
            "workspace-path = \"{}/{{{{ bookmark }}}}\"\n{extra}",
            repo.tmp().display()
        ),
    )
    .unwrap();
    repo.env.jj(repo.root(), &["describe", "--message", "base"]);
    repo
}

fn registered(repo: &TestRepo) -> String {
    repo.env.jj(
        repo.root(),
        &[
            "--ignore-working-copy",
            "workspace",
            "list",
            "--template",
            "name ++ \"\\n\"",
        ],
    )
}

const NO_OVERLAYS: &[(&str, &OsString)] = &[];

/// Case 1: Create with no hooks.
#[test]
fn create_with_no_hooks() {
    let repo = repo_with_config("");
    let session = PtySession::ji(&repo.env, repo.root(), NO_OVERLAYS);
    session.wait_text("Workspaces");
    session.send(b"n");
    session.wait_text("bookmark");
    session.send(b"feat\r");
    session.wait_for("the new row", |screen| {
        screen
            .lines()
            .any(|line| line.contains("feat") && line.contains('│'))
            && !screen.contains("Creating workspace")
    });
    session.finish();
    assert!(
        registered(&repo).lines().any(|l| l == "feat"),
        "{}",
        registered(&repo)
    );
}

/// The approval store's text, if it exists.
fn store(repo: &TestRepo) -> String {
    std::fs::read_to_string(repo.env.home().join(".config/ji/approvals.toml")).unwrap_or_default()
}

/// A hook that leaves a marker in the new workspace.
const MARKER_HOOK: &str = "[pre-start]\nmarker = \"touch hook-ran\"\n";

/// Cases 2 and 3: an unapproved hook; the modal shows, and `Enter` or `y`
/// approves. The workspace, the store entry and the hook's marker all exist.
#[test]
fn an_unapproved_hook_is_approved_from_the_modal() {
    for approve in [&b"\r"[..], b"y"] {
        let repo = repo_with_config(MARKER_HOOK);
        let session = PtySession::ji(&repo.env, repo.root(), NO_OVERLAYS);
        session.wait_text("Workspaces");
        session.send(b"n");
        session.wait_text("bookmark");
        session.send(b"feat\r");
        session.wait_text("touch hook-ran");
        session.send(approve);
        session.wait_for("the new row", |screen| {
            screen
                .lines()
                .any(|line| line.contains("feat") && line.contains('│'))
                && !screen.contains("touch hook-ran")
        });
        session.finish();
        assert!(registered(&repo).lines().any(|l| l == "feat"));
        assert!(store(&repo).contains("touch hook-ran"), "{}", store(&repo));
        assert!(repo.tmp().join("feat/hook-ran").exists(), "the hook ran");
    }
}

/// Case 4: declining creates nothing and says so.
#[test]
fn a_declined_hook_creates_nothing() {
    let repo = repo_with_config(MARKER_HOOK);
    let session = PtySession::ji(&repo.env, repo.root(), NO_OVERLAYS);
    session.wait_text("Workspaces");
    session.send(b"n");
    session.wait_text("bookmark");
    session.send(b"feat\r");
    session.wait_text("touch hook-ran");
    session.send(b"\x1b");
    session.wait_text("hook commands were not approved");
    // Declining returns to the form; a second Esc leaves it for the list.
    // Waiting for the list keeps that Esc apart from `finish()`'s `q`: sent
    // together, `\x1bq` decodes as Alt+q, which the form would type.
    session.wait_text("Create Workspace");
    session.send(b"\x1b");
    session.wait_for("the list", |screen| !screen.contains("Create Workspace"));
    session.finish();
    assert!(!registered(&repo).lines().any(|l| l == "feat"));
    assert!(!store(&repo).contains("touch hook-ran"));
}

/// A secondary workspace `obs` with a described change of its own.
fn add_obs(repo: &TestRepo) -> std::path::PathBuf {
    let obs = repo.tmp().join("obs");
    repo.env.jj(
        repo.root(),
        &[
            "workspace",
            "add",
            "--revision",
            "@-",
            "--name",
            "obs",
            obs.to_str().unwrap(),
        ],
    );
    std::fs::write(obs.join("obs.txt"), "obs work\n").unwrap();
    repo.env.jj(&obs, &["describe", "--message", "obs work"]);
    obs
}

/// Case 5: a Close confirmed together with `yy`, in one write. The doubled
/// `y` cannot answer the remove-files prompt; a fresh `n` keeps the files.
#[test]
fn a_doubled_y_cannot_answer_the_remove_files_prompt() {
    let repo = repo_with_config("");
    let obs = add_obs(&repo);
    let session = PtySession::ji(&repo.env, repo.root(), NO_OVERLAYS);
    session.wait_text("obs");
    session.send(b"j");
    session.send(b"x");
    session.wait_text("Close");
    session.send(b"\ryy");
    session.wait_text("Remove files?");
    assert!(obs.exists(), "the queued `y`s did not answer");
    session.send(b"n");
    session.wait_for("the list", |screen| {
        !screen.contains("Remove files?") && !screen.contains("╭ Working")
    });
    session.finish();
    assert!(obs.exists(), "a fresh `n` kept the files");
    assert!(!registered(&repo).lines().any(|l| l == "obs"), "closed");
}

/// Case 6: keys typed while a barrier hook runs are dropped, `q` included;
/// after the release ji is still running and a fresh key works.
#[test]
fn keys_typed_during_a_running_hook_are_dropped() {
    // The hook runs in the new workspace, a sibling of the release file.
    let repo = repo_with_config(
        "[pre-start]\nbarrier = \"i=0; while [ ! -e ../release ] && [ $i -lt 1500 ]; do sleep 0.02; i=$((i+1)); done\"\n",
    );
    let release = repo.tmp().join("release");
    let hook_text = "while [ ! -e";
    let session = PtySession::ji(&repo.env, repo.root(), NO_OVERLAYS);
    session.wait_text("Workspaces");
    session.send(b"n");
    session.wait_text("bookmark");
    session.send(b"feat\r");
    session.wait_text(hook_text);
    session.send(b"\r");
    session.wait_text("Creating workspace");
    session.send(b"qn");
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&release, b"").unwrap();
    session.wait_for("the new row", |screen| {
        screen
            .lines()
            .any(|line| line.contains("feat") && line.contains('│'))
            && !screen.contains("Creating workspace")
    });
    session.send(b"?");
    session.wait_text(" Navigation");
    session.send(b"?");
    session.finish();
    assert!(registered(&repo).lines().any(|l| l == "feat"));
}

/// Give `default` and `obs` different `f`s, snapshotted, before ji starts:
/// what remains for [`make_default_stale`] is a single operation, so ji's
/// own polling probes find nothing to snapshot while it runs.
fn prepare_default_stale(repo: &TestRepo, obs: &Path) {
    std::fs::write(repo.root().join("f"), "v1\n").unwrap();
    repo.env.jj(repo.root(), &["status"]);
    std::fs::write(obs.join("f"), "v2\n").unwrap();
    repo.env.jj(obs, &["status"]);
}

/// Make `default` stale from `obs` by restoring `obs`'s tree into
/// `default@`. Confirmed independently: jj refuses in `default`.
fn make_default_stale(repo: &TestRepo, obs: &Path) {
    repo.env
        .jj(obs, &["restore", "--from", "@", "--into", "default@", "f"]);
    let probe = repo.env.jj_output(repo.root(), &["status"]);
    assert!(
        String::from_utf8_lossy(&probe.stderr).contains("stale"),
        "default is stale: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
}

/// Wait for `line` in the subprocess log past `offset`.
fn wait_log(log: &Path, offset: usize, line: &str) {
    let deadline = std::time::Instant::now() + common::pty::DEADLINE;
    loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if text.get(offset..).is_some_and(|tail| tail.contains(line)) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no `{line}` in the log after byte {offset}:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Case 8: staleness seen while a filled Create form is open defers to it:
/// typing still reaches the form, and the alert waits for the next decision.
/// `Esc` shows it; in a second run `Enter` shows it and creates nothing.
#[test]
fn stale_default_defers_to_an_open_create_form() {
    for decide in [&b"\x1b"[..], b"\r"] {
        let repo = repo_with_config("");
        let obs = add_obs(&repo);
        prepare_default_stale(&repo, &obs);
        let log = repo.tmp().join("ji.log");
        let log_value: OsString = log.clone().into();
        let session = PtySession::ji(&repo.env, repo.root(), &[("JI_LOG", &log_value)]);
        session.wait_text("obs");
        session.send(b"n");
        session.wait_text("bookmark");
        session.send(b"feat");
        session.wait_text("feat");
        let offset = std::fs::read_to_string(&log).unwrap_or_default().len();
        make_default_stale(&repo, &obs);
        wait_log(&log, offset, "observe default=stale");
        session.send(b"x");
        session.wait_text("featx");
        assert!(!session.screen().contains("Working Copy Stale"), "deferred");
        let before_decision = std::fs::read_to_string(&log).unwrap().len();
        session.send(decide);
        session.wait_text("Working Copy Stale");
        let after = std::fs::read_to_string(&log).unwrap();
        assert!(
            !after[before_decision..].contains("workspace add"),
            "nothing was created: {after}"
        );
        // The alert's own exits quit; `finish`'s `q` is one of them.
        session.finish();
        assert!(!registered(&repo).lines().any(|l| l.starts_with("feat")));
    }
}

/// Case 7: Split hands the terminal to jj. jj opens the diff editor and then
/// the description editor (ji passes no message): the diff editor reads one
/// line from the terminal, the description editor keeps jj's text. `ok\nq`
/// answers the editor; ji redraws, the leftover `q` is dropped, and a fresh
/// key works. Re-entry asks no cursor-position query.
#[test]
fn split_hands_the_terminal_over_and_drops_the_leftover_key() {
    let repo = repo_with_config("");
    repo.env.add_config(
        "[ui]\n\
         diff-editor = [\"/bin/sh\", \"-c\", \"read line < /dev/tty\", \"sh\", \"$left\", \"$right\"]\n\
         editor = \"true\"\n",
    );
    std::fs::write(repo.root().join("a.txt"), "a\n").unwrap();
    std::fs::write(repo.root().join("b.txt"), "b\n").unwrap();
    repo.env.jj(repo.root(), &["status"]);
    let count = |repo: &TestRepo| {
        repo.env
            .jj(
                repo.root(),
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    "::@ ~ root()",
                    "--template",
                    "\"x\"",
                ],
            )
            .len()
    };
    let before = count(&repo);
    let session = PtySession::ji(&repo.env, repo.root(), NO_OVERLAYS);
    session.wait_text("Workspaces");
    session.send(b"v");
    session.wait_text("Split");
    session.send(b"\r");
    session.wait_for("the editor", |screen| !screen.contains("Workspaces"));
    let queries = session.queries();
    session.send(b"ok\nq");
    session.wait_text("Workspaces");
    std::thread::sleep(Duration::from_millis(300));
    session.send(b"?");
    session.wait_text(" Navigation");
    session.send(b"?");
    assert_eq!(session.queries(), queries, "re-entry asked no cursor query");
    session.finish();
    assert_eq!(count(&repo), before + 1, "the split made one more revision");
}

/// A hook that never finishes: the first Ctrl-C says how to abandon it, the
/// second restores the terminal, says what was abandoned, and interrupts
/// ji's process group, the hook included, within moments.
#[test]
fn ctrl_c_twice_abandons_a_hook_that_never_finishes() {
    let repo = repo_with_config(
        "[pre-start]\nstuck = \"echo $$ > ../hook.pid; i=0; while [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done\"\n",
    );
    // Under a shell that outlives ji, as at a real terminal: were ji the
    // session leader, its exit alone would hang the hook up.
    let ji = common::pty::ji_binary();
    let session = PtySession::spawn(
        &repo.env,
        Path::new("/bin/sh"),
        &[
            "-c",
            "\"$0\"; echo zzafter $?; sleep 10",
            ji.to_str().unwrap(),
        ],
        repo.root(),
        NO_OVERLAYS,
    );
    session.wait_text("Workspaces");
    session.send(b"n");
    session.wait_text("bookmark");
    session.send(b"feat\r");
    session.wait_text("while [ $i -lt 600 ]");
    session.send(b"\r");
    session.wait_text("Creating workspace");
    let pid_file = repo.tmp().join("hook.pid");
    session.wait_for("the hook's pid", |_| {
        std::fs::read_to_string(&pid_file).is_ok_and(|s| s.trim().parse::<i32>().is_ok())
    });
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    session.send(b"\x03");
    session.wait_text("press Ctrl-C again to abandon Creating workspace");
    session.send(b"\x03");
    let hook = rustix::process::Pid::from_raw(pid).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while rustix::process::test_kill_process(hook).is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "the hook is still running; the screen:\n{}",
            session.screen()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    session.wait_eof();
    let output = session.output();
    let status = session.wait_exit();
    assert!(!status.success(), "interrupted: {status:?}");
    let text = String::from_utf8_lossy(&output);
    assert!(
        text.contains("ji: abandoned Creating workspace"),
        "the abandon is reported: {text}"
    );
    let left = text.rfind("\x1b[?1049l");
    let report = text.rfind("ji: abandoned");
    assert!(
        matches!((left, report), (Some(l), Some(r)) if l < r),
        "the alternate screen is left before the report"
    );
}
