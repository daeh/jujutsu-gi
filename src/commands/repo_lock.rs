//! One mutating ji operation at a time in a repository.
//!
//! Between planning, changing revisions, and deleting files, ji relies on
//! workspace registrations and heads left by earlier jj processes. Hold the
//! lock across those steps, releasing it for hooks that may invoke ji.
//!
//! The lock is advisory and covers ji only. It is taken on the repository
//! directory itself, so no file is made for it, and the kernel releases it when
//! the process ends, however it ends. jj takes no lock there: its own are files
//! further down (jj 0.48.0, `simple-stores/src/simple_op_heads_store.rs:168`)
//! (jj 0.48.0, `lib/src/simple_workspace_store.rs:121`).

use std::fs::{File, TryLockError};
use std::io;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::io::Errno;

use crate::workspace_link::RepoContext;

/// How long the CLI waits before reporting lock contention.
const PATIENCE: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// An exclusive lock on the repository directory, released when dropped.
#[derive(Debug)]
pub struct RepoLock {
    repo_dir: File,
    /// Print nothing about waiting: the TUI owns the terminal.
    quiet: bool,
    #[cfg(test)]
    waiting: Option<std::sync::mpsc::Sender<()>>,
}

impl RepoLock {
    /// Wait for the lock and take it.
    pub fn acquire(ctx: &RepoContext, quiet: bool) -> Result<Self> {
        let lock = Self {
            repo_dir: File::from(ctx.open_repo_dir()?),
            quiet,
            #[cfg(test)]
            waiting: ctx.repo_wait.get().cloned(),
        };
        lock.take()?;
        Ok(lock)
    }

    /// Wait for the lock on the checked descriptor.
    ///
    /// On a volume that has no such locks this does nothing, and operations run
    /// side by side.
    fn take(&self) -> Result<()> {
        let announce_at = Instant::now() + PATIENCE;
        let taken = loop {
            match self.try_lock() {
                Ok(()) => break Ok(()),
                Err(TryLockError::WouldBlock) if Instant::now() < announce_at => {
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err(TryLockError::WouldBlock) => {
                    #[cfg(test)]
                    if let Some(waiting) = &self.waiting {
                        let _ = waiting.send(());
                    }
                    if !self.quiet {
                        eprintln!(
                            "(ji)::waiting for another ji process to finish in this repository"
                        );
                    }
                    break self.wait();
                }
                Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(TryLockError::Error(e)) => break Err(e),
            }
        };
        match taken {
            Err(e) if !is_unsupported(&e) => Err(e).context("locking the repository"),
            _ => Ok(()),
        }
    }

    fn try_lock(&self) -> Result<(), TryLockError> {
        #[cfg(test)]
        if let Some(errno) = TRY_ERROR.take() {
            return Err(TryLockError::Error(errno.into()));
        }
        self.repo_dir.try_lock()
    }

    /// Block until the lock is free. A signal that ji handles does not end the
    /// wait.
    fn wait(&self) -> io::Result<()> {
        loop {
            match self.repo_dir.lock() {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                done => return done,
            }
        }
    }
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        // Unlock explicitly in case a child being spawned on another thread
        // still has a copy. Even if unlocking fails, the descriptor closes
        // here, before hooks can start another creation.
        #[cfg(test)]
        if FAIL_UNLOCK.take() {
            return;
        }
        let _ = self.repo_dir.unlock();
    }
}

/// Whether the volume has no such locks, as opposed to this one failing.
fn is_unsupported(e: &io::Error) -> bool {
    matches!(
        Errno::from_io_error(e),
        Some(Errno::NOTSUP | Errno::OPNOTSUPP | Errno::NOSYS)
    )
}

// Fail one system call on the test thread, leaving the descriptor intact.
#[cfg(test)]
thread_local! {
    pub(super) static TRY_ERROR: std::cell::Cell<Option<Errno>> = const { std::cell::Cell::new(None) };
    static FAIL_UNLOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(env: &ji_test_support::TestEnv) -> RepoContext {
        let (root, _) = crate::workspace_link::test_support::repo_tree(env.path(), 0);
        RepoContext::anchor_between_with_env(
            &root,
            &root,
            crate::jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap()
    }

    #[test]
    fn an_interrupted_try_is_retried() {
        let env = ji_test_support::TestEnv::new();
        let ctx = context(&env);
        TRY_ERROR.set(Some(Errno::INTR));
        let _guard = RepoLock::acquire(&ctx, true).unwrap();
        assert!(matches!(
            File::from(ctx.open_repo_dir().unwrap()).try_lock(),
            Err(TryLockError::WouldBlock)
        ));
    }

    #[test]
    fn a_failed_unlock_does_not_leave_hooks_locked_out() {
        let env = ji_test_support::TestEnv::new();
        let ctx = context(&env);
        let lock = RepoLock::acquire(&ctx, true).unwrap();
        FAIL_UNLOCK.set(true);
        drop(lock);
        File::from(ctx.open_repo_dir().unwrap())
            .try_lock()
            .expect("the hook can take the lock");
    }

    #[test]
    fn only_a_missing_lock_facility_is_unsupported() {
        for errno in [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS] {
            assert!(is_unsupported(&errno.into()), "{errno}");
        }
        for errno in [Errno::BADF, Errno::IO, Errno::INTR, Errno::WOULDBLOCK] {
            assert!(!is_unsupported(&errno.into()), "{errno}");
        }
    }
}
