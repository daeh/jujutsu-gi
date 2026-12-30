//! ji's own files under `<workspace>/.ji`.
//!
//! [`StateDir`] is the only way ji reads or writes there. It holds an open
//! directory and names everything relative to it, so a symlink at `.ji`, or one
//! put there later, cannot send a write somewhere else.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, RenameFlags, Stat, fstat, mkdirat, openat, renameat,
    renameat_with, statat, unlinkat,
};
use rustix::io::Errno;

use crate::approvals::render_path;
use crate::jj_utils::JiDir;
use crate::workspace_link::is_identity_refusal;

/// What std gives a new directory and a new file, before the umask.
const DIR_MODE: Mode = Mode::from_raw_mode(0o777);
const FILE_MODE: Mode = Mode::from_raw_mode(0o666);

pub(crate) const IGNORE_FILE: &str = ".gitignore";
pub(crate) const IGNORE_ALL: &[u8] = b"/*\n";

/// An open directory at or below a proven workspace's `.ji`.
///
/// Borrows its target, so every operation can re-prove the workspace first: the
/// descriptor fixes which directory is written, not whether it is still inside
/// this repository.
pub(crate) struct StateDir<'a> {
    target: &'a JiDir<'a>,
    fd: OwnedFd,
    /// Where the directory was when it was opened. For messages only.
    path: PathBuf,
}

impl<'a> StateDir<'a> {
    /// Open `.ji`, creating it and its ignore file if absent.
    ///
    /// The ignore file keeps ji's state out of version control. An empty one is
    /// what an interrupted write leaves, so ji appends its content there if it
    /// can. A file with any content is the user's and is left alone.
    pub(crate) fn open(target: &'a JiDir<'a>) -> Result<Self> {
        let ignore = OsStr::new(IGNORE_FILE);
        let root = target.open_root()?;
        let dir = Self::create_child(target, &root, target.root(), OsStr::new(".ji"))?;
        if !dir.create_new(ignore, IGNORE_ALL)?
            && let Err(e) = dir.fill_if_empty(ignore, IGNORE_ALL)
            && is_identity_refusal(&e)
        {
            return Err(e);
        }
        Ok(dir)
    }

    /// Open `.ji` without creating anything. `None` if it is absent.
    pub(crate) fn open_existing(target: &'a JiDir<'a>) -> Result<Option<Self>> {
        let root = target.open_root()?;
        Self::open_child(target, &root, target.root(), OsStr::new(".ji"))
    }

    /// Open one child directory, creating it if absent.
    pub(crate) fn subdir(&self, name: &OsStr) -> Result<Self> {
        self.child(name)?;
        Self::create_child(self.target, &self.fd, &self.path, name)
    }

    fn create_child(
        target: &'a JiDir<'a>,
        parent: impl AsFd,
        parent_path: &Path,
        name: &OsStr,
    ) -> Result<Self> {
        let shown = render_path(&parent_path.join(name));
        target.prove()?;
        match mkdirat(&parent, name, DIR_MODE) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(e).with_context(|| format!("failed to create {shown}")),
        }
        Self::open_child(target, parent, parent_path, name)?
            .with_context(|| format!("{shown} was removed before it could be opened"))
    }

    fn open_child(
        target: &'a JiDir<'a>,
        parent: impl AsFd,
        parent_path: &Path,
        name: &OsStr,
    ) -> Result<Option<Self>> {
        let path = parent_path.join(name);
        target.prove()?;
        let fd = match openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW_ANY | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => anyhow::bail!(
                "{} is a symbolic link; replace it with a directory",
                render_path(&path)
            ),
            Err(Errno::NOTDIR) => anyhow::bail!("{} is not a directory", render_path(&path)),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to open {}", render_path(&path)));
            }
        };
        let dir = Self { target, fd, path };
        dir.refuse_checkout()?;
        Ok(Some(dir))
    }

    /// Refuse a directory that is itself a checkout. A workspace can be created
    /// anywhere, and an ignore file or a diff written into one would hide or
    /// overwrite its unsaved work.
    fn refuse_checkout(&self) -> Result<()> {
        for marker in [".jj", ".git"] {
            anyhow::ensure!(
                self.entry(OsStr::new(marker))?.is_none(),
                "{} is a separate checkout, because it holds {marker}; ji keeps its own files \
                 there, so move the checkout elsewhere",
                render_path(&self.path)
            );
        }
        Ok(())
    }

    /// The entry's own metadata, not that of a link's target. `None` if absent.
    fn entry(&self, name: &OsStr) -> Result<Option<Stat>> {
        self.target.prove()?;
        match statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::NOENT) => Ok(None),
            Err(e) => {
                Err(e).with_context(|| format!("failed to read {}", render_path(&self.join(name))))
            }
        }
    }

    /// Append `bytes` to a regular file that is empty. Does nothing if the file
    /// is absent, has content, or is not a regular file.
    ///
    /// Never replaces the file, so content that someone else saves meanwhile is
    /// kept. Two callers at once can each append.
    pub(crate) fn fill_if_empty(&self, name: &OsStr, bytes: &[u8]) -> Result<()> {
        let path = self.child(name)?;
        // Looked at first, so a file with content is never opened for writing.
        if !self.entry(name)?.is_some_and(|stat| is_empty_file(&stat)) {
            return Ok(());
        }
        self.target.prove()?;
        let fd = openat(
            &self.fd,
            name,
            OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::NOFOLLOW_ANY
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::empty(),
        );
        let file = regular_file(fd, &path)?;
        let failed = || format!("failed to write {}", render_path(&path));
        self.target.prove()?;
        if is_empty_file(&fstat(&file).with_context(failed)?) {
            write_bytes(file, bytes).with_context(failed)?;
        }
        Ok(())
    }

    /// Create a file holding `bytes`. `false` if the name is already taken,
    /// whatever is there.
    ///
    /// The file appears complete or not at all: it is written under a temporary
    /// name and renamed only if `name` is still free. A volume without that
    /// rename gets the file written in place, which another process can see
    /// unfinished.
    pub(crate) fn create_new(&self, name: &OsStr, bytes: &[u8]) -> Result<bool> {
        let path = self.child(name)?;
        if self.entry(name)?.is_some() {
            return Ok(false);
        }
        let temporary = self.write_temporary(bytes)?;
        self.target.prove()?;
        let renamed = rename_new(&self.fd, OsStr::new(&temporary), name);
        if renamed.is_err() {
            self.discard(OsStr::new(&temporary));
        }
        match renamed {
            Ok(()) => Ok(true),
            Err(Errno::EXIST) => Ok(false),
            // The volume, or the system, has no exclusive rename.
            Err(Errno::NOTSUP | Errno::OPNOTSUPP | Errno::INVAL | Errno::NOSYS) => {
                self.create_in_place(name, bytes)
            }
            Err(e) => Err(e).with_context(|| format!("failed to create {}", render_path(&path))),
        }
    }

    /// The file's content. `None` if absent; an error for anything but a
    /// regular file.
    pub(crate) fn read(&self, name: &OsStr) -> Result<Option<Vec<u8>>> {
        let path = self.child(name)?;
        self.target.prove()?;
        let fd = match openat(
            &self.fd,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW_ANY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Err(Errno::NOENT) => return Ok(None),
            opened => opened,
        };
        let mut bytes = Vec::new();
        regular_file(fd, &path)?
            .read_to_end(&mut bytes)
            .with_context(|| format!("failed to read {}", render_path(&path)))?;
        Ok(Some(bytes))
    }

    /// Open a file for appending, creating it if absent.
    pub(crate) fn append(&self, name: &OsStr) -> Result<File> {
        let path = self.child(name)?;
        self.target.prove()?;
        let fd = openat(
            &self.fd,
            name,
            OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::CREATE
                | OFlags::NOFOLLOW_ANY
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            FILE_MODE,
        );
        regular_file(fd, &path)
    }

    /// Give a file new content in one step, through a uniquely named temporary
    /// file and a rename.
    ///
    /// Refuses if `name` exists and is not a regular file. A link put there after
    /// that check is replaced, never followed.
    pub(crate) fn replace(&self, name: &OsStr, bytes: &[u8]) -> Result<()> {
        let path = self.child(name)?;
        if let Some(stat) = self.entry(name)? {
            require_regular(&stat, &path)?;
        }
        let temporary = self.write_temporary(bytes)?;
        self.target.prove()?;
        if let Err(e) = renameat(&self.fd, &temporary, &self.fd, name) {
            self.discard(OsStr::new(&temporary));
            return Err(e).with_context(|| format!("failed to replace {}", render_path(&path)));
        }
        Ok(())
    }

    /// Where the directory was when it was opened.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Write `bytes` to a new, uniquely named file and return its name.
    ///
    /// The name is short whatever it stands in for, so a target at the file
    /// system's length limit still works. A process killed before the rename,
    /// or an identity refusal, leaves the file behind: nothing reads it, and the
    /// ignore file covers it.
    fn write_temporary(&self, bytes: &[u8]) -> Result<String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!(".{}-{serial}.tmp", std::process::id());
            // Taken only by a leftover from an earlier process with this ID.
            if self.create_in_place(OsStr::new(&name), bytes)? {
                return Ok(name);
            }
        }
    }

    /// Create `name` and then write it, so others can see it incomplete. Removes
    /// it if the write fails. `false` if the name is taken.
    fn create_in_place(&self, name: &OsStr, bytes: &[u8]) -> Result<bool> {
        let Some(file) = self.create_exclusive(name)? else {
            return Ok(false);
        };
        self.target.prove()?;
        if let Err(e) = write_bytes(file, bytes) {
            self.discard(name);
            return Err(e)
                .with_context(|| format!("failed to write {}", render_path(&self.join(name))));
        }
        Ok(true)
    }

    /// Remove a file this call created, unless the directory may no longer be
    /// ji's to change. Best-effort: the caller already has an outcome to report.
    fn discard(&self, name: &OsStr) {
        if self.target.prove().is_ok() {
            let _ = unlinkat(&self.fd, name, AtFlags::empty());
        }
    }

    /// `None` if the name is taken, a link included.
    fn create_exclusive(&self, name: &OsStr) -> Result<Option<File>> {
        self.target.prove()?;
        match openat(
            &self.fd,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW_ANY | OFlags::CLOEXEC,
            FILE_MODE,
        ) {
            Ok(fd) => Ok(Some(File::from(fd))),
            Err(Errno::EXIST) => Ok(None),
            Err(e) => Err(e)
                .with_context(|| format!("failed to create {}", render_path(&self.join(name)))),
        }
    }

    fn join(&self, name: impl AsRef<Path>) -> PathBuf {
        self.path.join(name)
    }

    /// The child's path, once `name` is known to be one normal component.
    fn child(&self, name: &OsStr) -> Result<PathBuf> {
        // Compared whole, because `components` drops a trailing slash.
        let normal = matches!(
            Path::new(name).components().next(),
            Some(Component::Normal(first)) if first == name
        );
        anyhow::ensure!(
            normal,
            "not a name of one path component in {}: {}",
            render_path(&self.path),
            render_path(Path::new(name))
        );
        Ok(self.join(name))
    }
}

/// Rename within `dir`, failing with `EXIST` if `to` is taken.
fn rename_new(dir: &OwnedFd, from: &OsStr, to: &OsStr) -> rustix::io::Result<()> {
    #[cfg(test)]
    tests::rename_fault()?;
    renameat_with(dir, from, dir, to, RenameFlags::NOREPLACE)
}

fn write_bytes(mut file: File, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(test)]
    tests::write_fault(&mut file, bytes)?;
    file.write_all(bytes)
}

/// The opened file, or why `path` could not be opened as a regular one.
fn regular_file(opened: rustix::io::Result<OwnedFd>, path: &Path) -> Result<File> {
    let failed = || format!("failed to open {}", render_path(path));
    let fd = match opened {
        Ok(fd) => fd,
        Err(Errno::LOOP) => return Err(not_regular(FileType::Symlink, path)),
        Err(e) => return Err(e).with_context(failed),
    };
    require_regular(&fstat(&fd).with_context(failed)?, path)?;
    Ok(File::from(fd))
}

fn is_empty_file(stat: &Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_size == 0
}

fn require_regular(stat: &Stat, path: &Path) -> Result<()> {
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => Ok(()),
        found => Err(not_regular(found, path)),
    }
}

fn not_regular(found: FileType, path: &Path) -> anyhow::Error {
    let path = render_path(path);
    if found == FileType::Symlink {
        anyhow::anyhow!("{path} is a symbolic link; replace it with a regular file")
    } else {
        anyhow::anyhow!("{path} is not a regular file")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_link::RepoContext;
    use crate::workspace_link::test_support::{RefusalMode, repo_tree};
    use std::cell::Cell;
    use std::os::unix::fs::symlink;
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::Duration;

    thread_local! {
        static FAIL_WRITES: Cell<bool> = const { Cell::new(false) };
        static NO_EXCLUSIVE_RENAME: Cell<bool> = const { Cell::new(false) };
        static SAVE_BEFORE_WRITE: Cell<Option<PathBuf>> = const { Cell::new(None) };
    }

    /// What a user saves while ji is at work.
    const USERS: &str = "mine\n";

    /// Runs just before ji writes. Can stand in for a user saving a file at that
    /// moment, or for a full disk: half the bytes arrive, then the write fails.
    pub(super) fn write_fault(file: &mut File, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(path) = SAVE_BEFORE_WRITE.take() {
            std::fs::write(path, USERS)?;
        }
        if FAIL_WRITES.get() {
            file.write_all(&bytes[..bytes.len() / 2])?;
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        Ok(())
    }

    /// Stands in for a volume without exclusive rename.
    pub(super) fn rename_fault() -> rustix::io::Result<()> {
        if NO_EXCLUSIVE_RENAME.get() {
            return Err(Errno::NOTSUP);
        }
        Ok(())
    }

    fn name(name: &str) -> &OsStr {
        OsStr::new(name)
    }

    fn fixture() -> (tempfile::TempDir, RepoContext, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo, _) = repo_tree(tmp.path(), 0);
        let ctx = RepoContext::anchor_between(&repo, &repo).unwrap();
        let ji = repo.join(".ji");
        (tmp, ctx, ji)
    }

    /// An empty directory outside the workspace, for a link to name.
    fn outside(tmp: &tempfile::TempDir) -> PathBuf {
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        outside
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// The rendered error. `StateDir` has no `Debug`, so `unwrap_err` is unavailable.
    #[track_caller]
    fn refusal<T>(result: Result<T>) -> String {
        format!("{:#}", result.err().expect("expected a refusal"))
    }

    #[test]
    fn open_creates_an_ignored_directory_and_accepts_an_existing_one() {
        let (_tmp, ctx, ji) = fixture();
        let target = JiDir::Repo(&ctx);
        assert!(StateDir::open_existing(&target).unwrap().is_none());
        assert!(!ji.exists(), "open_existing must create nothing");

        assert_eq!(StateDir::open(&target).unwrap().path(), ji);
        assert_eq!(std::fs::read(ji.join(".gitignore")).unwrap(), b"/*\n");

        std::fs::write(ji.join(".gitignore"), "mine\n").unwrap();
        StateDir::open(&target).unwrap();
        assert!(StateDir::open_existing(&target).unwrap().is_some());
        assert_eq!(std::fs::read(ji.join(".gitignore")).unwrap(), b"mine\n");
    }

    /// An older ji could be interrupted between creating the ignore file and
    /// writing it, which left the directory unignored.
    #[test]
    fn open_repairs_an_empty_ignore_file_but_not_through_a_link() {
        let (tmp, ctx, ji) = fixture();
        let target = JiDir::Repo(&ctx);
        let ignore = ji.join(".gitignore");
        std::fs::create_dir(&ji).unwrap();
        std::fs::write(&ignore, "").unwrap();
        StateDir::open(&target).unwrap();
        assert_eq!(std::fs::read(&ignore).unwrap(), b"/*\n");
        assert_eq!(entries(&ji), [".gitignore"]);

        let empty = outside(&tmp).join("empty");
        std::fs::write(&empty, "").unwrap();
        std::fs::remove_file(&ignore).unwrap();
        symlink(&empty, &ignore).unwrap();
        StateDir::open(&target).unwrap();
        assert_eq!(std::fs::read(&empty).unwrap(), b"");
        assert_eq!(std::fs::read_link(&ignore).unwrap(), empty);
    }

    /// A save can land at any point of the repair, by writing the file in place
    /// or by renaming another over it.
    #[test]
    fn repairing_an_empty_ignore_file_never_discards_what_a_user_saves() {
        let empty_ignore = |ji: &Path| {
            std::fs::create_dir(ji).unwrap();
            let ignore = ji.join(".gitignore");
            std::fs::write(&ignore, "").unwrap();
            ignore
        };
        for by_rename in [false, true] {
            for at in 0.. {
                let (tmp, mut ctx, ji) = fixture();
                let ignore = empty_ignore(&ji);
                let (saved, draft) = (ignore.clone(), tmp.path().join("draft"));
                ctx.set_phase_hook(move |n| {
                    if n == at && by_rename {
                        std::fs::write(&draft, USERS).unwrap();
                        std::fs::rename(&draft, &saved).unwrap();
                    } else if n == at {
                        std::fs::write(&saved, USERS).unwrap();
                    }
                });
                StateDir::open(&JiDir::Repo(&ctx)).unwrap();
                if ctx.proofs_taken() <= at {
                    assert!(at >= 8, "too few proofs to race: {at}");
                    break;
                }
                let left = std::fs::read_to_string(&ignore).unwrap();
                assert!(left.starts_with(USERS), "proof {at}: {left:?}");
            }
        }

        // Between the last look at the file and the write, where no proof runs.
        let (_tmp, ctx, ji) = fixture();
        let ignore = empty_ignore(&ji);
        SAVE_BEFORE_WRITE.set(Some(ignore.clone()));
        StateDir::open(&JiDir::Repo(&ctx)).unwrap();
        assert!(SAVE_BEFORE_WRITE.take().is_none(), "the repair wrote");
        let left = std::fs::read_to_string(&ignore).unwrap();
        assert!(left.starts_with(USERS), "{left:?}");
    }

    #[test]
    fn an_empty_ignore_file_that_cannot_be_repaired_does_not_stop_open() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_tmp, ctx, ji) = fixture();
        let ignore = ji.join(".gitignore");
        std::fs::create_dir(&ji).unwrap();
        std::fs::write(&ignore, "").unwrap();
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(&ignore, 0o444);
        mode(&ji, 0o555);
        let opened = StateDir::open(&JiDir::Repo(&ctx)).map(drop);
        mode(&ji, 0o755);
        opened.unwrap();
        assert_eq!(std::fs::read(&ignore).unwrap(), b"");
    }

    /// Runs a complete second `create_new` before each proof of the first, the
    /// one just before publication included.
    #[test]
    fn a_second_creator_never_sees_partial_content_and_only_one_wins() {
        for unsupported in [false, true] {
            let mut at = 0;
            loop {
                let (_tmp, mut ctx, ji) = fixture();
                std::fs::create_dir(&ji).unwrap();
                let rival = RepoContext::anchor_between(ctx.root(), ctx.root()).unwrap();
                let seen = Arc::new(Mutex::new(None));
                let report = seen.clone();
                ctx.set_phase_hook(move |n| {
                    if n == at {
                        let target = JiDir::Repo(&rival);
                        let dir = StateDir::open_existing(&target).unwrap().unwrap();
                        let before = dir.read(name("f")).unwrap();
                        let won = dir.create_new(name("f"), b"rival").unwrap();
                        let after = dir.read(name("f")).unwrap();
                        *report.lock().unwrap() = Some((before, won, after));
                    }
                });
                let target = JiDir::Repo(&ctx);
                let dir = StateDir::open_existing(&target).unwrap().unwrap();
                NO_EXCLUSIVE_RENAME.set(unsupported);
                let won = dir.create_new(name("f"), b"mine").unwrap();
                NO_EXCLUSIVE_RENAME.set(false);
                let Some((before, rival_won, after)) = seen.lock().unwrap().take() else {
                    assert!(at >= 8, "too few proofs to race: {at}");
                    break;
                };
                // Without exclusive rename, the in-place write is visible.
                if !unsupported {
                    assert_eq!(before, None, "proof {at}");
                    assert!(rival_won && !won, "proof {at}: exactly one creates it");
                    assert_eq!(after.unwrap(), b"rival", "proof {at}");
                }
                assert!(rival_won != won, "proof {at}: exactly one creates it");
                let content = std::fs::read(ji.join("f")).unwrap();
                assert_eq!(content, if won { &b"mine"[..] } else { b"rival" });
                assert_eq!(entries(&ji), ["f"], "proof {at}");
                at += 1;
            }
        }
    }

    #[test]
    fn concurrent_creators_all_end_with_the_full_content() {
        const THREADS: usize = 8;
        let bytes = vec![b'x'; 256 * 1024];
        for round in 0..20 {
            let (_tmp, ctx, ji) = fixture();
            let start = Barrier::new(THREADS);
            let winners = std::thread::scope(|scope| {
                let creators: Vec<_> = (0..THREADS)
                    .map(|_| {
                        scope.spawn(|| {
                            let target = JiDir::Repo(&ctx);
                            start.wait();
                            let dir = StateDir::open(&target).unwrap();
                            let ignore = dir.read(name(".gitignore")).unwrap().unwrap();
                            assert_eq!(ignore, b"/*\n", "round {round}");
                            let won = dir.create_new(name("f"), &bytes).unwrap();
                            let read = dir.read(name("f")).unwrap().unwrap();
                            assert!(read == bytes, "round {round}: read {} bytes", read.len());
                            won
                        })
                    })
                    .collect();
                creators
                    .into_iter()
                    .map(|creator| creator.join().unwrap())
                    .filter(|won| *won)
                    .count()
            });
            assert_eq!(winners, 1, "round {round}");
            assert_eq!(entries(&ji), [".gitignore", "f"], "round {round}");
        }
    }

    #[test]
    fn a_failed_write_leaves_no_file_behind() {
        for unsupported in [false, true] {
            let (_tmp, ctx, ji) = fixture();
            let target = JiDir::Repo(&ctx);
            let dir = StateDir::open(&target).unwrap();
            dir.create_new(name("old"), b"old").unwrap();
            NO_EXCLUSIVE_RENAME.set(unsupported);
            FAIL_WRITES.set(true);
            let created = dir.create_new(name("new"), b"content");
            let replaced = dir.replace(name("old"), b"content");
            FAIL_WRITES.set(false);
            NO_EXCLUSIVE_RENAME.set(false);
            created.unwrap_err();
            replaced.unwrap_err();
            assert_eq!(entries(&ji), [".gitignore", "old"]);
            assert_eq!(std::fs::read(ji.join("old")).unwrap(), b"old");
            assert!(dir.create_new(name("new"), b"content").unwrap());
        }
    }

    #[test]
    fn files_and_subdirectories_round_trip() {
        let (_tmp, ctx, ji) = fixture();
        let target = JiDir::Repo(&ctx);
        let dir = StateDir::open(&target).unwrap();

        assert_eq!(dir.read(name("a")).unwrap(), None);
        assert!(dir.create_new(name("a"), b"one").unwrap());
        assert!(!dir.create_new(name("a"), b"two").unwrap());
        assert_eq!(dir.read(name("a")).unwrap().unwrap(), b"one");
        dir.replace(name("a"), b"three").unwrap();
        assert_eq!(dir.read(name("a")).unwrap().unwrap(), b"three");
        dir.append(name("a")).unwrap().write_all(b"+").unwrap();
        assert_eq!(dir.read(name("a")).unwrap().unwrap(), b"three+");

        dir.fill_if_empty(name("a"), b"filled").unwrap();
        assert_eq!(dir.read(name("a")).unwrap().unwrap(), b"three+");
        dir.replace(name("a"), b"").unwrap();
        dir.fill_if_empty(name("a"), b"filled").unwrap();
        assert_eq!(dir.read(name("a")).unwrap().unwrap(), b"filled");
        dir.fill_if_empty(name("absent"), b"filled").unwrap();
        assert_eq!(dir.read(name("absent")).unwrap(), None);

        let sub = dir.subdir(name("sub")).unwrap();
        assert_eq!(sub.path(), ji.join("sub"));
        sub.replace(name("b"), b"new").unwrap();
        assert_eq!(std::fs::read(ji.join("sub/b")).unwrap(), b"new");
        assert_eq!(entries(&ji), [".gitignore", "a", "sub"]);
        assert_eq!(entries(&ji.join("sub")), ["b"]);
    }

    /// The temporary file's name does not grow with the target's.
    #[test]
    fn replace_accepts_the_longest_file_name() {
        let (_tmp, ctx, _ji) = fixture();
        let target = JiDir::Repo(&ctx);
        let dir = StateDir::open(&target).unwrap();
        let long = "n".repeat(255);
        dir.replace(name(&long), b"x").unwrap();
        assert_eq!(dir.read(name(&long)).unwrap().unwrap(), b"x");
    }

    #[test]
    fn open_refuses_a_symlinked_ji_dir_and_writes_nothing_through_it() {
        let (tmp, ctx, ji) = fixture();
        let outside = outside(&tmp);
        symlink(&outside, &ji).unwrap();
        let target = JiDir::Repo(&ctx);
        for error in [
            refusal(StateDir::open(&target)),
            refusal(StateDir::open_existing(&target)),
        ] {
            assert!(
                error.contains(ji.to_str().unwrap())
                    && error.contains("symbolic link")
                    && error.contains("replace it with a directory"),
                "{error}"
            );
        }
        assert_eq!(entries(&outside), Vec::<String>::new());
    }

    #[test]
    fn a_file_in_place_of_a_directory_is_named_in_the_error() {
        let (_tmp, ctx, ji) = fixture();
        std::fs::write(&ji, "a file").unwrap();
        let error = refusal(StateDir::open(&JiDir::Repo(&ctx)));
        assert!(
            error.contains(ji.to_str().unwrap()) && error.contains("not a directory"),
            "{error}"
        );
        assert_eq!(std::fs::read(&ji).unwrap(), b"a file");
    }

    #[test]
    fn open_and_subdir_refuse_a_checkout_and_leave_it_unchanged() {
        for marker in [".jj", ".git"] {
            for marker_is_file in [false, true] {
                let (_tmp, ctx, ji) = fixture();
                let target = JiDir::Repo(&ctx);
                let checkout = |dir: &Path| {
                    std::fs::create_dir_all(dir).unwrap();
                    if marker_is_file {
                        std::fs::write(dir.join(marker), "gitdir: elsewhere\n").unwrap();
                    } else {
                        std::fs::create_dir(dir.join(marker)).unwrap();
                    }
                };

                let parent = StateDir::open(&target).unwrap();
                let child = ji.join("workspaces");
                checkout(&child);
                let error = refusal(parent.subdir(name("workspaces")));
                assert!(
                    error.contains(child.to_str().unwrap()) && error.contains(marker),
                    "{error}"
                );
                assert_eq!(entries(&child), [marker]);

                std::fs::remove_dir_all(&ji).unwrap();
                checkout(&ji);
                for error in [
                    refusal(StateDir::open(&target)),
                    refusal(StateDir::open_existing(&target)),
                ] {
                    assert!(
                        error.contains(ji.to_str().unwrap()) && error.contains(marker),
                        "{error}"
                    );
                }
                assert_eq!(entries(&ji), [marker]);
            }
        }
    }

    #[test]
    fn writes_do_not_follow_a_symlink_swapped_in_after_open() {
        let (tmp, ctx, ji) = fixture();
        let outside = outside(&tmp);
        let target = JiDir::Repo(&ctx);
        let dir = StateDir::open(&target).unwrap();
        let moved = tmp.path().join("moved");
        std::fs::rename(&ji, &moved).unwrap();
        symlink(&outside, &ji).unwrap();

        dir.create_new(name("created"), b"x").unwrap();
        dir.append(name("appended"))
            .unwrap()
            .write_all(b"x")
            .unwrap();
        dir.replace(name("replaced"), b"x").unwrap();
        dir.subdir(name("sub"))
            .unwrap()
            .replace(name("nested"), b"x")
            .unwrap();

        assert_eq!(entries(&outside), Vec::<String>::new());
        assert_eq!(
            entries(&moved),
            [".gitignore", "appended", "created", "replaced", "sub"]
        );
    }

    #[test]
    fn subdir_refuses_a_symlink() {
        let (tmp, ctx, ji) = fixture();
        let outside = outside(&tmp);
        let target = JiDir::Repo(&ctx);
        let dir = StateDir::open(&target).unwrap();
        symlink(&outside, ji.join("diffs")).unwrap();
        let error = refusal(dir.subdir(name("diffs")));
        assert!(error.contains("replace it with a directory"), "{error}");
        assert_eq!(entries(&outside), Vec::<String>::new());
    }

    #[test]
    fn read_append_and_replace_refuse_a_symlinked_file() {
        let (tmp, ctx, ji) = fixture();
        let secret = outside(&tmp).join("secret");
        std::fs::write(&secret, "secret").unwrap();
        let target = JiDir::Repo(&ctx);
        let dir = StateDir::open(&target).unwrap();
        let link = ji.join("link");
        symlink(&secret, &link).unwrap();

        for error in [
            refusal(dir.read(name("link"))),
            refusal(dir.append(name("link"))),
            refusal(dir.replace(name("link"), b"overwritten")),
        ] {
            assert!(
                error.contains(link.to_str().unwrap()) && error.contains("symbolic link"),
                "{error}"
            );
        }
        assert!(!dir.create_new(name("link"), b"overwritten").unwrap());
        assert_eq!(std::fs::read(&secret).unwrap(), b"secret");
        assert_eq!(std::fs::read_link(&link).unwrap(), secret);
        assert_eq!(entries(&ji), [".gitignore", "link"]);
    }

    #[test]
    fn read_append_and_replace_refuse_a_directory() {
        let (_tmp, ctx, ji) = fixture();
        let target = JiDir::Repo(&ctx);
        let dir = StateDir::open(&target).unwrap();
        std::fs::create_dir(ji.join("d")).unwrap();
        for error in [
            refusal(dir.read(name("d"))),
            refusal(dir.append(name("d"))),
            refusal(dir.replace(name("d"), b"x")),
        ] {
            assert!(error.contains(ji.join("d").to_str().unwrap()), "{error}");
        }
        assert_eq!(entries(&ji), [".gitignore", "d"]);
    }

    /// A plain open of a FIFO blocks until something opens its other end.
    #[test]
    fn read_append_and_replace_refuse_a_fifo_without_blocking() {
        let env = ji_test_support::TestEnv::new();
        let (repo, _) = repo_tree(env.path(), 0);
        let ctx = RepoContext::anchor_between(&repo, &repo).unwrap();
        let fifo = repo.join(".ji/fifo");
        std::fs::create_dir(repo.join(".ji")).unwrap();
        let made = env
            .audited_utility(Path::new("/usr/bin/mkfifo"), &repo, &[fifo.as_os_str()])
            .status()
            .unwrap();
        assert!(made.success());

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let target = JiDir::Repo(&ctx);
            let dir = StateDir::open(&target).unwrap();
            let _ = tx.send([
                refusal(dir.read(name("fifo"))),
                refusal(dir.append(name("fifo"))),
                refusal(dir.replace(name("fifo"), b"x")),
            ]);
        });
        let errors = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("opening the FIFO must not block");
        for error in errors {
            assert!(error.contains(fifo.to_str().unwrap()), "{error}");
        }
    }

    #[test]
    fn a_name_must_be_one_normal_component() {
        let (tmp, ctx, ji) = fixture();
        let target = JiDir::Repo(&ctx);
        let dir = StateDir::open(&target).unwrap();
        std::fs::create_dir(ji.join("sub")).unwrap();
        let absolute = tmp.path().join("absolute");
        for bad in [
            "",
            ".",
            "..",
            "../escape",
            "sub/file",
            "sub/",
            "./file",
            absolute.to_str().unwrap(),
        ] {
            for error in [
                refusal(dir.subdir(name(bad))),
                refusal(dir.create_new(name(bad), b"x")),
                refusal(dir.read(name(bad))),
                refusal(dir.append(name(bad))),
                refusal(dir.replace(name(bad), b"x")),
                refusal(dir.fill_if_empty(name(bad), b"x")),
            ] {
                assert!(error.contains("one path component"), "{bad:?}: {error}");
            }
        }
        assert_eq!(entries(&ji), [".gitignore", "sub"]);
        assert_eq!(entries(&ji.join("sub")), Vec::<String>::new());
        assert_eq!(entries(tmp.path()), ["repo"]);
    }

    /// Every entry of a directory with its content. Temporary files share one
    /// name here, and a directory's content is `/`.
    fn contents(dir: &Path) -> Vec<(String, String)> {
        entries(dir)
            .into_iter()
            .map(|entry| {
                let path = dir.join(&entry);
                let content = if path.is_dir() {
                    "/".to_string()
                } else {
                    std::fs::read_to_string(&path).unwrap()
                };
                let temporary = path.extension().is_some_and(|e| e == "tmp");
                (if temporary { "TMP".into() } else { entry }, content)
            })
            .collect()
    }

    fn owned(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(name, content)| ((*name).to_string(), (*content).to_string()))
            .collect()
    }

    /// Run `act` once per proof it takes, breaking the workspace at that proof.
    /// Returns the contents of `.ji` as each refusal left them, `None` if absent.
    ///
    /// Every proof must refuse, and no further proof may run after it. An action
    /// that took one proof for two steps would leave the second step's effect in
    /// the contents for the first.
    fn after_each_refusal(
        prepare: impl Fn(&Path),
        act: impl Fn(&JiDir<'_>) -> Result<()>,
    ) -> Vec<Option<Vec<(String, String)>>> {
        let run = |broken: Option<usize>| {
            let (_tmp, mut ctx, ji) = fixture();
            prepare(&ji);
            let root = ctx.root().to_path_buf();
            ctx.set_phase_hook(move |n| {
                if Some(n) == broken {
                    RefusalMode::AttachmentIssue.apply(&root);
                }
            });
            let result = act(&JiDir::Repo(&ctx));
            let left = ji.exists().then(|| contents(&ji));
            (result, ctx.proofs_taken(), left)
        };
        let (intact, proofs, _) = run(None);
        intact.expect("the intact workspace works");
        (0..proofs)
            .map(|n| {
                let (result, taken, left) = run(Some(n));
                let error = result.expect_err("a broken workspace must refuse");
                assert!(is_identity_refusal(&error), "proof {n}: {error:#}");
                assert_eq!(taken, n + 1, "proof {n}: another step ran after it");
                left
            })
            .collect()
    }

    #[test]
    fn a_refusal_while_opening_stops_before_the_next_step() {
        assert_eq!(
            after_each_refusal(|_| {}, |target| StateDir::open(target).map(drop)),
            [
                None,                            // open the workspace root
                None,                            // create `.ji`
                Some(owned(&[])),                // open it
                Some(owned(&[])),                // look for `.jj`
                Some(owned(&[])),                // look for `.git`
                Some(owned(&[])),                // look for the ignore file
                Some(owned(&[])),                // create the temporary file
                Some(owned(&[("TMP", "")])),     // write it
                Some(owned(&[("TMP", "/*\n")])), // publish it
            ]
        );
    }

    #[test]
    fn a_refusal_while_repairing_the_ignore_file_writes_nothing_more() {
        let after = after_each_refusal(
            |ji| {
                std::fs::create_dir(ji).unwrap();
                std::fs::write(ji.join(".gitignore"), "").unwrap();
            },
            |target| StateDir::open(target).map(drop),
        );
        // Five proofs open `.ji`. The rest look for the ignore file, look at its
        // size, open it, and write it.
        assert_eq!(after, vec![Some(owned(&[(".gitignore", "")])); 9]);
    }

    /// Four proofs open `.ji`. The rest look at the target, create the temporary
    /// file, write it, and rename it.
    #[test]
    fn a_refusal_while_replacing_keeps_the_old_file() {
        let after = after_each_refusal(
            |ji| {
                std::fs::create_dir(ji).unwrap();
                std::fs::write(ji.join("f"), "old").unwrap();
            },
            |target| {
                StateDir::open_existing(target)?
                    .expect("prepared")
                    .replace(name("f"), b"new")
            },
        );
        let old = || Some(owned(&[("f", "old")]));
        assert_eq!(
            after,
            [
                old(),
                old(),
                old(),
                old(),
                old(),
                old(),
                Some(owned(&[("TMP", ""), ("f", "old")])),
                Some(owned(&[("TMP", "new"), ("f", "old")])),
            ]
        );
    }

    #[test]
    fn a_refusal_in_subdir_or_append_creates_nothing_more() {
        let prepare = |ji: &Path| std::fs::create_dir(ji).unwrap();
        let subdir = after_each_refusal(prepare, |target| {
            StateDir::open_existing(target)?
                .expect("prepared")
                .subdir(name("sub"))
                .map(drop)
        });
        assert_eq!(subdir.len(), 8);
        assert_eq!(subdir[4], Some(owned(&[])), "refused before creating it");
        assert_eq!(subdir[5], Some(owned(&[("sub", "/")])));

        let append = after_each_refusal(prepare, |target| {
            StateDir::open_existing(target)?
                .expect("prepared")
                .append(name("log"))
                .map(drop)
        });
        assert_eq!(append.len(), 5);
        assert_eq!(append[4], Some(owned(&[])), "refused before creating it");
    }
}
