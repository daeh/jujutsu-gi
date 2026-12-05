//! A pseudo-terminal harness for the `ji` binary.
//!
//! The child gets a real PTY (40×120) and exactly the fixture's environment,
//! with `TERM=xterm-256color`, `SHELL=/bin/sh` and no `COLUMNS`/`LINES`. A
//! reader thread feeds everything it prints into a `vt100::Parser` and
//! answers cursor-position queries (`ESC[6n`), counting them.
//!
//! # Lifecycle
//!
//! 1. The parent drops its slave handle right after spawning, so the reader
//!    sees end of stream once ji and every process it started have exited.
//! 2. "ji exited" is that end of stream, never `try_wait`: the child stays
//!    unreaped until teardown, so its process-group id cannot be reused.
//! 3. Teardown kills the child's process group while the leader is still
//!    unreaped, and only then reaps it. portable-pty starts the child as a
//!    session leader (`setsid`), and ji puts no child in a group of its own,
//!    so the group holds every hook and jj process.
//! 4. It then drops the writer and the master and joins the reader thread,
//!    with a deadline.
//! 5. A case ends with [`PtySession::finish`]: a fresh `q`, end of stream
//!    within the deadline, steps 3-4, and a successful exit status.
//! 6. `Drop` is failure cleanup only: steps 3-4 for a session that did not
//!    finish. A missed reader deadline there fails the test, or is reported
//!    on stderr when the thread is already unwinding.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

use super::TestEnv;

/// How long any wait may take before the case fails with the screen.
pub const DEADLINE: Duration = Duration::from_secs(30);
const ROWS: u16 = 40;
const COLS: u16 = 120;

/// The cursor-position query.
const QUERY: &[u8] = b"\x1b[6n";

/// Finds `ESC[6n` in a byte stream read in arbitrary chunks, so a query split
/// across reads is still answered exactly once.
#[derive(Default)]
pub struct QueryMatcher {
    /// The longest suffix of the bytes seen so far that is a proper prefix
    /// of the query: at most three bytes.
    carry: Vec<u8>,
}

impl QueryMatcher {
    /// How many complete queries `chunk` finishes.
    pub fn feed(&mut self, chunk: &[u8]) -> usize {
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(chunk);
        let mut found = 0;
        let mut at = 0;
        while let Some(i) = data[at..].windows(QUERY.len()).position(|w| w == QUERY) {
            found += 1;
            at += i + QUERY.len();
        }
        let tail = &data[at..];
        let keep = (1..QUERY.len())
            .rev()
            .find(|&n| tail.len() >= n && tail[tail.len() - n..] == QUERY[..n])
            .unwrap_or(0);
        self.carry = tail[tail.len() - keep..].to_vec();
        found
    }
}

/// A child running on a pseudo-terminal, borrowing the fixture whose
/// environment it runs in: the borrow checker ends the session before the
/// fixture's jail is torn down.
pub struct PtySession<'env> {
    _env: PhantomData<&'env TestEnv>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    pid: u32,
    writer: Option<Arc<Mutex<Box<dyn Write + Send>>>>,
    master: Option<Box<dyn MasterPty + Send>>,
    reader: Option<JoinHandle<()>>,
    screen: Arc<Mutex<vt100::Parser>>,
    output: Arc<Mutex<Vec<u8>>>,
    eof: Arc<AtomicBool>,
    queries: Arc<AtomicUsize>,
    finished: bool,
}

/// The binary under test: `JI_PTY_BINARY` when it names an absolute path,
/// else the one cargo built for this test run.
pub fn ji_binary() -> PathBuf {
    match std::env::var_os("JI_PTY_BINARY") {
        Some(path) if Path::new(&path).is_absolute() => PathBuf::from(path),
        Some(path) => panic!("JI_PTY_BINARY must be absolute: {}", path.display()),
        None => PathBuf::from(env!("CARGO_BIN_EXE_ji")),
    }
}

/// The exact environment a session's child receives.
pub fn session_env(env: &TestEnv, overlays: &[(&str, &OsString)]) -> Vec<(OsString, OsString)> {
    let mut vars: std::collections::BTreeMap<OsString, OsString> = env.env_map().clone();
    vars.remove(&OsString::from("COLUMNS"));
    vars.remove(&OsString::from("LINES"));
    vars.insert("TERM".into(), "xterm-256color".into());
    vars.insert("SHELL".into(), "/bin/sh".into());
    for (key, value) in overlays {
        assert!(key.starts_with("JI_"), "only JI_ overlays: {key}");
        vars.insert((*key).into(), (*value).clone());
    }
    vars.into_iter().collect()
}

impl<'env> PtySession<'env> {
    /// Run `program` with `args` in `cwd` on a new pseudo-terminal.
    pub fn spawn(
        env: &'env TestEnv,
        program: &Path,
        args: &[&str],
        cwd: &Path,
        overlays: &[(&str, &OsString)],
    ) -> Self {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pty");
        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        cmd.cwd(cwd);
        cmd.env_clear();
        for (key, value) in session_env(env, overlays) {
            cmd.env(key, value);
        }
        let child = pair.slave.spawn_command(cmd).expect("spawn on the pty");
        // Step 1: only the child holds the slave now.
        drop(pair.slave);
        let pid = child.process_id().expect("the child has a pid");
        let writer = Arc::new(Mutex::new(pair.master.take_writer().expect("pty writer")));
        let mut source = pair.master.try_clone_reader().expect("pty reader");
        let screen = Arc::new(Mutex::new(vt100::Parser::new(
            std::num::NonZero::new(ROWS).unwrap(),
            std::num::NonZero::new(COLS).unwrap(),
            0,
        )));
        let output = Arc::new(Mutex::new(Vec::new()));
        let eof = Arc::new(AtomicBool::new(false));
        let queries = Arc::new(AtomicUsize::new(0));
        let reader = {
            let (writer, screen, output, eof, queries) = (
                writer.clone(),
                screen.clone(),
                output.clone(),
                eof.clone(),
                queries.clone(),
            );
            std::thread::Builder::new()
                .name("pty-reader".to_string())
                .spawn(move || {
                    let mut matcher = QueryMatcher::default();
                    let mut buf = [0u8; 4096];
                    loop {
                        match source.read(&mut buf) {
                            // EIO is how macOS reports a master whose slave is gone.
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let chunk = &buf[..n];
                                screen.lock().unwrap().process(chunk);
                                output.lock().unwrap().extend_from_slice(chunk);
                                for _ in 0..matcher.feed(chunk) {
                                    queries.fetch_add(1, Ordering::SeqCst);
                                    let mut w = writer.lock().unwrap();
                                    let _ = w.write_all(b"\x1b[1;1R");
                                    let _ = w.flush();
                                }
                            }
                        }
                    }
                    eof.store(true, Ordering::SeqCst);
                })
                .expect("spawn the pty reader thread")
        };
        Self {
            _env: PhantomData,
            child,
            pid,
            writer: Some(writer),
            master: Some(pair.master),
            reader: Some(reader),
            screen,
            output,
            eof,
            queries,
            finished: false,
        }
    }

    /// The `ji` binary with no arguments (the TUI), in `cwd`.
    pub fn ji(env: &'env TestEnv, cwd: &Path, overlays: &[(&str, &OsString)]) -> Self {
        Self::spawn(env, &ji_binary(), &[], cwd, overlays)
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The screen as drawn so far.
    pub fn screen(&self) -> String {
        self.screen.lock().unwrap().screen().contents()
    }

    /// Everything the child printed, raw.
    pub fn output(&self) -> Vec<u8> {
        self.output.lock().unwrap().clone()
    }

    /// Cursor-position queries answered so far.
    pub fn queries(&self) -> usize {
        self.queries.load(Ordering::SeqCst)
    }

    /// Send bytes to the child, in one write.
    pub fn send(&self, bytes: &[u8]) {
        let writer = self.writer.as_ref().expect("the session is open");
        let mut w = writer.lock().unwrap();
        w.write_all(bytes).expect("write to the pty");
        w.flush().expect("flush the pty");
    }

    /// Wait until `ready` holds for the screen; panics with the screen after
    /// the deadline.
    pub fn wait_for(&self, what: &str, ready: impl Fn(&str) -> bool) {
        self.wait_for_within(DEADLINE, what, ready);
    }

    /// [`Self::wait_for`] with its own deadline.
    pub fn wait_for_within(&self, timeout: Duration, what: &str, ready: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            let screen = self.screen();
            if ready(&screen) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; the screen:\n{screen}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until the screen shows `text`.
    pub fn wait_text(&self, text: &str) {
        self.wait_for(text, |screen| screen.contains(text));
    }

    /// Wait for end of stream: ji and everything it started have exited.
    pub fn wait_eof(&self) {
        let deadline = Instant::now() + DEADLINE;
        while !self.eof.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "the child did not exit; the screen:\n{}",
                self.screen()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Steps 3-4: kill the group, reap the leader, close our ends, and join
    /// the reader. Returns the exit status and whether the reader joined in
    /// time.
    fn teardown(&mut self) -> (Option<portable_pty::ExitStatus>, bool) {
        let group = rustix::process::Pid::from_raw(self.pid.cast_signed());
        if let Some(group) = group {
            // ESRCH: the group already exited, which is the normal case.
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let status = self.child.wait().ok();
        drop(self.writer.take());
        drop(self.master.take());
        let joined = match self.reader.take() {
            Some(reader) => {
                let deadline = Instant::now() + DEADLINE;
                while !reader.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let finished = reader.is_finished();
                if finished {
                    let _ = reader.join();
                }
                finished
            }
            None => true,
        };
        (status, joined)
    }

    /// End a case: a fresh `q`, end of stream, teardown, and a successful
    /// exit. A ji that drew the right screen and then failed fails the case.
    pub fn finish(mut self) -> portable_pty::ExitStatus {
        self.send(b"q");
        self.wait_eof();
        self.finished = true;
        let (status, joined) = self.teardown();
        assert!(joined, "the reader thread did not finish");
        let status = status.expect("the child was reaped");
        assert!(
            status.success(),
            "ji exited with {status:?}; the screen:\n{}",
            self.screen()
        );
        status
    }
}

impl PtySession<'_> {
    /// End a case in which the child exits by itself: end of stream, then
    /// teardown, returning whatever status it exited with.
    pub fn wait_exit(mut self) -> portable_pty::ExitStatus {
        self.wait_eof();
        self.finished = true;
        let (status, joined) = self.teardown();
        assert!(joined, "the reader thread did not finish");
        status.expect("the child was reaped")
    }
}

impl Drop for PtySession<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let (_, joined) = self.teardown();
        if !joined {
            if std::thread::panicking() {
                eprintln!("pty reader thread did not finish after teardown");
            } else {
                panic!("pty reader thread did not finish after teardown");
            }
        }
    }
}
