//! Deleting a workspace's files without deleting another workspace or the
//! repository itself.

use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use crate::approvals::{render_line, render_path};
use crate::jujutsu;
use crate::workspace_link::{
    AssessedWorkspace, DirIdentity, GuardedRemoval, RepoContext, RetainedDir, common_git_dir,
    ensure_forget_safe, git_target_parent, removal_verdict, remove_retained_dir, repair_advice,
};

/// Workspaces at or inside `dir`, other than `closing`.
/// The name is `None` for one found on disk that no registration points to.
///
/// The disk and the registry are both read, because each misses some. jj
/// records where a workspace was created, so only the disk shows one that was
/// moved, has no recorded path, or was closed with its files kept. Only the
/// registry shows one whose `.jj` is gone, and `dir` itself.
///
/// Walking a large directory can take several seconds. Reading the registry
/// afterward catches workspaces registered in directories the walk has
/// already visited.
///
/// A recorded path that is absent or cannot be read is skipped: if it leads
/// inside `dir`, the walk meets the same obstacle and fails.
pub fn contained_workspaces(
    ctx: &RepoContext,
    dir: &RetainedDir,
    closing: Option<&str>,
) -> Result<Vec<(Option<String>, PathBuf)>> {
    contained_while(ctx, dir, closing, |_| {})
}

/// [`contained_workspaces`], calling `visit` on each directory right before
/// the walk reads it, so that a test can change the tree meanwhile.
fn contained_while(
    ctx: &RepoContext,
    dir: &RetainedDir,
    closing: Option<&str>,
    visit: impl FnMut(&Path),
) -> Result<Vec<(Option<String>, PathBuf)>> {
    let mut on_disk = Vec::new();
    for path in workspaces_on_disk(ctx, dir.operational_path(), visit)? {
        // One that is gone by now may have moved to where the walk had been.
        let identity = DirIdentity::of(&path)?;
        on_disk.push((path, identity));
    }
    let mut found = Vec::new();
    for entry in jujutsu::list_workspace_entries(ctx)? {
        if entry.path.as_os_str().is_empty() || closing == Some(entry.name.as_str()) {
            continue;
        }
        let Ok(identity) = DirIdentity::of(&entry.path) else {
            continue;
        };
        if is_at_or_inside(dir, &identity).unwrap_or(false) {
            on_disk.retain(|(_, known)| !known.same_object(&identity));
            found.push((Some(entry.name), entry.path));
        }
    }
    found.extend(on_disk.into_iter().map(|(path, _)| (None, path)));
    Ok(found)
}

/// Whether `inner` is `dir`, or has it among its ancestors.
fn is_at_or_inside(dir: &RetainedDir, inner: &DirIdentity) -> Result<bool> {
    // A lower directory may have moved. A higher ancestor can still prove
    // containment. If none does, repository checks need the error.
    let mut result = Ok(false);
    for ancestor in inner.path().ancestors() {
        match dir.same_object_at(ancestor) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(e) => result = Err(e),
        }
    }
    result
}

/// Whether deleting `dir` would delete this repository: the directory every
/// workspace links to, or the Git repository that holds its commits, which can
/// be anywhere. A Git worktree's directory keeps the commits in a common one.
fn contains_repository(ctx: &RepoContext, dir: &RetainedDir) -> Result<bool> {
    let repo = ctx.repo_dir()?;
    if is_at_or_inside(dir, &DirIdentity::of(repo)?)?
        || is_at_or_inside(dir, &git_target_parent(repo)?)?
    {
        return Ok(true);
    }
    let git_dir = jujutsu::git_dir(ctx)?;
    let common = common_git_dir(&git_dir)?;
    Ok(is_at_or_inside(dir, &DirIdentity::of(&git_dir)?)?
        || is_at_or_inside(dir, &DirIdentity::of(&common)?)?)
}

/// Every directory below `dir`, but not `dir` itself, that holds a workspace.
///
/// Nothing is skipped, ignored and `.git` directories included, because the
/// delete skips nothing. Symlinks are not followed, because the delete removes
/// only the link. Any directory that cannot be read fails the walk, except one
/// that is gone by the time it is read, as build output often is.
fn workspaces_on_disk(
    ctx: &RepoContext,
    dir: &Path,
    mut visit: impl FnMut(&Path),
) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        visit(&current);
        let gone = |err: &io::Error| err.kind() == ErrorKind::NotFound && current != dir;
        let reading = || format!("reading {}", render_path(&current));
        let entries = match fs::read_dir(&current) {
            Err(err) if gone(&err) => continue,
            entries => entries.with_context(reading)?,
        };
        for entry in entries {
            let entry = match entry {
                Err(err) if gone(&err) => break,
                entry => entry.with_context(reading)?,
            };
            let path = entry.path();
            let is_dir = match entry.file_type() {
                Err(err) if err.kind() == ErrorKind::NotFound => false,
                kind => kind
                    .with_context(|| format!("reading {}", render_path(&path)))?
                    .is_dir(),
            };
            if entry.file_name().eq_ignore_ascii_case(".jj")
                && current != dir
                && !(is_dir && holds_another_repository(ctx, &path)?)
            {
                found.push(current.clone());
            }
            if is_dir {
                pending.push(path);
            }
        }
    }
    Ok(found)
}

/// Whether the real directory `jj_dir` holds a repository of its own, other
/// than this one.
///
/// A checkout that links to its repository instead is never proof of that: a
/// workspace of this repository, once moved, can link to a different one.
fn holds_another_repository(ctx: &RepoContext, jj_dir: &Path) -> Result<bool> {
    let repo = jj_dir.join("repo");
    match fs::symlink_metadata(&repo) {
        Ok(metadata) if metadata.is_dir() => Ok(!ctx.is_repo_dir(&DirIdentity::of(&repo)?)),
        Ok(_) => Ok(false),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("reading {}", render_path(&repo))),
    }
}

/// `found` as a phrase, for the user to find and close each one.
fn describe(found: &[(Option<String>, PathBuf)]) -> String {
    found
        .iter()
        .map(|(name, path)| {
            let path = render_path(path);
            name.as_ref().map_or_else(
                || {
                    format!(
                        "a workspace not registered here at {path} (it may belong to another \
                         repository; move it, or remove it if unused)"
                    )
                },
                |name| format!("{} at {path}", render_line(name)),
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Refuse to close `source` and delete its files, if that would delete another
/// workspace or the repository. For before the close;
/// [`remove_workspace_files`] looks again.
pub(crate) fn ensure_deletable(ctx: &RepoContext, source: &AssessedWorkspace) -> Result<()> {
    let dir = source.retained();
    let name = render_line(source.name());
    let refusing = format!("refusing to delete {}", render_path(source.root()));
    if let Err(verdict) = removal_verdict(&dir) {
        match verdict {
            GuardedRemoval::Refused(why) => bail!("{refusing}: {why}"),
            GuardedRemoval::NothingToRemove => bail!("{refusing}: the directory is gone"),
            GuardedRemoval::Removed => unreachable!("the check does not delete anything"),
        }
    }
    // The marker retained for deletion could have been exchanged since entry.
    super::verify_workspace_name(ctx, source).with_context(|| refusing.clone())?;
    // Suggest keeping the files only if it's safe to forget the workspace.
    ensure_forget_safe(
        ctx,
        source.name(),
        jujutsu::ForgetRoot::Resolved(source.root()),
    )
    .with_context(|| refusing.clone())?;
    let instead = format!("Close {name} without deleting its files");

    let holds_repository = contains_repository(ctx, &dir).with_context(|| {
        format!("{refusing}: could not check whether it contains this repository. {instead}")
    })?;
    if holds_repository {
        bail!("{refusing}: it contains this repository. {instead}.");
    }
    let found = contained_workspaces(ctx, &dir, Some(source.name())).with_context(|| {
        format!(
            "{refusing}: could not check it for other workspaces. {instead}, or fix the problem \
             and retry"
        )
    })?;
    if !found.is_empty() {
        let mut closable = false;
        let mut repairs = Vec::new();
        for (nested, path) in &found {
            let Some(nested) = nested
                .as_deref()
                .filter(|n| *n != jujutsu::ANCHOR_WORKSPACE)
            else {
                continue;
            };
            if let Err(e) = ensure_forget_safe(ctx, nested, jujutsu::ForgetRoot::Resolved(path)) {
                repairs.push(format!("{e:#}"));
                continue;
            }
            match ctx.assess_workspace(nested, jujutsu::WorkspaceRoot::Resolved(path)) {
                Ok(Ok(_)) => closable = true,
                Ok(Err(issue)) => repairs.push(format!(
                    "{}: {issue}. {}",
                    render_line(nested),
                    repair_advice(nested, &issue)
                )),
                Err(e) => repairs.push(format!("Could not check {}: {e:#}", render_line(nested))),
            }
        }
        let advice = if !repairs.is_empty() {
            format!("{} {instead}.", repairs.join(" "))
        } else if closable {
            format!("Close those first, or close {name} without deleting its files.")
        } else {
            format!("{instead}.")
        };
        bail!(
            "{refusing}: it contains other workspaces: {}. {advice}",
            describe(&found),
        );
    }
    Ok(())
}

/// Check for other workspaces before recursively deleting `dir`.
///
/// By now the workspace has closed. Someone may have restored it or created
/// another workspace at or inside `dir`, especially if ji waited for the
/// user to confirm deletion.
///
/// Plain jj commands can still race with deletion. The checks can miss a
/// workspace created or restored after ji reads the registry. They can also
/// miss one in a directory the walk already visited if registration is
/// still in progress when ji reads the registry.
pub fn remove_workspace_files(ctx: &RepoContext, dir: &RetainedDir) -> GuardedRemoval {
    if let Err(verdict) = removal_verdict(dir) {
        return verdict;
    }
    let refused = match contains_repository(ctx, dir) {
        Ok(true) => "it contains this repository, so its files were kept".to_string(),
        Ok(false) => match contained_workspaces(ctx, dir, None) {
            Ok(found) if found.is_empty() => return remove_retained_dir(dir),
            Ok(found) => format!(
                "it is in use by these workspaces, so its files were kept: {}. Once they are \
                 closed or moved, remove the directory by hand",
                describe(&found)
            ),
            Err(e) => format!(
                "could not check it for other workspaces, so its files were kept: {e:#}. Remove \
                 the directory by hand once it contains none"
            ),
        },
        Err(e) => format!(
            "could not check whether it contains this repository, so its files were kept: {e:#}. \
             Remove the directory by hand only after checking that it contains neither this \
             repository nor any other workspace"
        ),
    };
    GuardedRemoval::Refused(refused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ji_test_support::TestEnv;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    /// Anchored at the workspace named `default`.
    fn context(env: &TestEnv, root: &Path) -> RepoContext {
        let jj_env = jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf());
        RepoContext::anchor_between_with_env(root, root, jj_env).unwrap()
    }

    fn repo_at(env: &TestEnv, root: &Path) -> RepoContext {
        fs::create_dir_all(root).unwrap();
        env.jj(root, &["git", "init", "--no-colocate"]);
        context(env, root)
    }

    /// A workspace at `path`, named after its last component.
    fn add(env: &TestEnv, ctx: &RepoContext, path: &Path) -> PathBuf {
        let path_arg = path.to_str().unwrap();
        env.jj(
            ctx.root(),
            &["workspace", "add", "--revision", "@-", path_arg],
        );
        path.to_path_buf()
    }

    /// A repository, and a workspace `parent` beside it.
    fn fixture() -> (TestEnv, RepoContext, PathBuf) {
        let env = TestEnv::new();
        let ctx = repo_at(&env, &env.path().join("repo"));
        let parent = add(&env, &ctx, &env.path().join("parent"));
        (env, ctx, parent)
    }

    fn forget(env: &TestEnv, ctx: &RepoContext, name: &str) {
        env.jj(ctx.root(), &["workspace", "forget", name]);
    }

    fn retained(dir: &Path) -> RetainedDir {
        RetainedDir::capture(dir).unwrap()
    }

    /// What a close of `parent` finds in `dir`.
    fn contained(ctx: &RepoContext, dir: &Path) -> Vec<(Option<String>, PathBuf)> {
        contained_workspaces(ctx, &retained(dir), Some("parent")).unwrap()
    }

    fn named(name: &str, path: &Path) -> (Option<String>, PathBuf) {
        (Some(name.to_string()), path.to_path_buf())
    }

    #[track_caller]
    fn assert_refused(removal: &GuardedRemoval, expected: &str) {
        let GuardedRemoval::Refused(why) = removal else {
            panic!("not refused: {removal:?}");
        };
        assert!(why.contains(expected), "{why}");
    }

    /// A directory without permissions, given back on drop so the fixture can
    /// be deleted.
    struct Unreadable(PathBuf);

    impl Unreadable {
        fn new(dir: &Path) -> Self {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o000)).unwrap();
            Self(dir.to_path_buf())
        }
    }

    impl Drop for Unreadable {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    #[test]
    fn a_workspace_reached_through_a_symlinked_spelling_is_still_inside() {
        let env = TestEnv::new();
        let ctx = repo_at(&env, &env.path().join("repo"));
        let recorded = env.path().join("real/parent");
        fs::create_dir(env.path().join("real")).unwrap();
        add(&env, &ctx, &recorded);
        let kid = add(&env, &ctx, &recorded.join("kid"));
        let moved = env.path().join("moved");
        fs::rename(env.path().join("real"), &moved).unwrap();
        symlink(&moved, env.path().join("real")).unwrap();

        for dir in [moved.join("parent"), recorded] {
            assert_eq!(contained(&ctx, &dir), [named("kid", &kid)]);
        }
        // Without its `.jj`, only the recorded path leads to it.
        fs::remove_dir_all(kid.join(".jj")).unwrap();
        assert_eq!(contained(&ctx, &moved.join("parent")), [named("kid", &kid)]);
    }

    #[test]
    fn containment_checks_higher_ancestors_after_a_directory_disappears() {
        let (env, ctx, parent) = fixture();
        let sub = parent.join("sub");
        fs::create_dir(&sub).unwrap();
        let kid = add(&env, &ctx, &sub.join("kid"));
        let identity = DirIdentity::of(&kid).unwrap();
        fs::rename(sub, parent.join("moved")).unwrap();
        assert!(is_at_or_inside(&retained(&parent), &identity).unwrap());
        assert!(is_at_or_inside(&retained(ctx.root()), &identity).is_err());
    }

    #[test]
    fn a_sibling_sharing_a_name_prefix_is_not_inside() {
        let (env, ctx, parent) = fixture();
        add(&env, &ctx, &env.path().join("parent-2"));
        assert_eq!(contained(&ctx, &parent), []);
    }

    #[test]
    fn an_unreadable_directory_inside_blocks_and_one_elsewhere_does_not() {
        let (env, ctx, parent) = fixture();
        let elsewhere = env.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        add(&env, &ctx, &elsewhere.join("other"));
        let _elsewhere = Unreadable::new(&elsewhere);
        assert_eq!(contained(&ctx, &parent), []);

        let sealed = parent.join("sealed");
        fs::create_dir(&sealed).unwrap();
        let _sealed = Unreadable::new(&sealed);
        let error = contained_workspaces(&ctx, &retained(&parent), Some("parent")).unwrap_err();
        assert!(
            format!("{error:#}").contains(&render_path(&sealed)),
            "{error:#}"
        );
        forget(&env, &ctx, "parent");
        assert_refused(
            &remove_workspace_files(&ctx, &retained(&parent)),
            "could not check it for other workspaces",
        );
        assert!(parent.join(".jj").is_dir());
    }

    #[test]
    fn a_registered_directory_with_a_broken_link_still_blocks() {
        let (env, ctx, parent) = fixture();
        let kid = add(&env, &ctx, &parent.join("kid"));
        let jj_dir = kid.join(".jj");

        fs::write(jj_dir.join("repo"), "../../nowhere/.jj/repo").unwrap();
        assert_eq!(contained(&ctx, &parent), [named("kid", &kid)], "dangling");
        fs::remove_file(jj_dir.join("repo")).unwrap();
        assert_eq!(contained(&ctx, &parent), [named("kid", &kid)], "no pointer");
        let text = refusal_to_close(&ctx, "parent", &parent);
        assert!(!text.contains("Close those first"), "{text}");
        assert!(text.contains("Recreate the pointer"), "{text}");
        fs::remove_dir_all(&jj_dir).unwrap();
        assert_eq!(contained(&ctx, &parent), [named("kid", &kid)], "no .jj");
        let text = refusal_to_close(&ctx, "parent", &parent);
        assert!(!text.contains("Close those first"), "{text}");
        assert!(
            text.contains("Restore the directory from a backup"),
            "{text}"
        );
        fs::write(&jj_dir, "not a directory").unwrap();
        assert_eq!(contained(&ctx, &parent), [named("kid", &kid)], "a file");
    }

    #[test]
    fn another_repositorys_primary_checkout_inside_does_not_block() {
        let (env, ctx, parent) = fixture();
        let vendored = parent.join("vendor/other");
        let other = repo_at(&env, &vendored);
        assert_eq!(contained(&ctx, &parent), []);

        // Its workspaces link to it, and are not told apart from this one's.
        let linked = add(&env, &other, &parent.join("vendor/linked"));
        assert_eq!(contained(&ctx, &parent), [(None, linked)]);
    }

    /// The walk goes on below an exempt checkout and below a workspace.
    #[test]
    fn a_workspace_below_another_checkout_still_blocks() {
        let (env, ctx, parent) = fixture();
        repo_at(&env, &parent.join("vendor"));
        let kid = add(&env, &ctx, &parent.join("vendor/kid"));
        let grandkid = add(&env, &ctx, &kid.join("grandkid"));
        forget(&env, &ctx, "kid");
        forget(&env, &ctx, "grandkid");
        assert_eq!(contained(&ctx, &parent), [(None, kid), (None, grandkid)]);
    }

    #[test]
    fn a_moved_workspace_whose_link_now_resolves_to_another_repository_still_blocks() {
        let env = TestEnv::new();
        let a = repo_at(&env, &env.path().join("A"));
        let b = repo_at(&env, &env.path().join("B"));
        let parent = add(&env, &a, &b.root().join("parent"));
        fs::create_dir(a.root().join("x")).unwrap();
        let kid = add(&env, &a, &a.root().join("x/kid"));
        let moved = parent.join("kid");
        fs::rename(&kid, &moved).unwrap();
        fs::write(moved.join("unsaved.txt"), "unsaved\n").unwrap();
        assert!(
            b.assess_workspace("kid", jujutsu::WorkspaceRoot::Resolved(&moved))
                .unwrap()
                .is_ok(),
            "setup: it now links to B"
        );

        assert_eq!(contained(&a, &parent), [(None, moved.clone())]);
        forget(&env, &a, "parent");
        assert_refused(
            &remove_workspace_files(&a, &retained(&parent)),
            &render_path(&moved),
        );
        assert!(moved.join("unsaved.txt").is_file());
    }

    #[test]
    fn a_workspace_with_a_symlinked_jj_entry_still_blocks() {
        let (env, ctx, parent) = fixture();
        let kid = add(&env, &ctx, &parent.join("kid"));
        // Unregistered, so only the walk can find it.
        forget(&env, &ctx, "kid");
        let aside = kid.join("jj-elsewhere");
        fs::rename(kid.join(".jj"), &aside).unwrap();
        symlink(&aside, kid.join(".jj")).unwrap();
        assert_eq!(contained(&ctx, &parent), [(None, kid)]);
    }

    #[test]
    fn a_symlink_to_a_workspace_elsewhere_is_not_followed() {
        let (env, ctx, parent) = fixture();
        let other = add(&env, &ctx, &env.path().join("other"));
        symlink(&other, parent.join("link")).unwrap();
        assert_eq!(contained(&ctx, &parent), []);

        forget(&env, &ctx, "parent");
        assert_eq!(
            remove_workspace_files(&ctx, &retained(&parent)),
            GuardedRemoval::Removed
        );
        assert!(!parent.exists() && other.join(".jj").is_dir());
    }

    #[test]
    fn removal_refuses_a_directory_that_is_registered_again() {
        let (env, ctx, parent) = fixture();
        let dir = retained(&parent);
        forget(&env, &ctx, "parent");
        env.jj(ctx.root(), &["undo"]);
        assert_refused(
            &remove_workspace_files(&ctx, &dir),
            &format!("parent at {}", parent.display()),
        );
        assert!(parent.join(".jj").is_dir());
    }

    #[test]
    fn removal_refuses_a_workspace_created_after_the_close() {
        let (env, ctx, parent) = fixture();
        let dir = retained(&parent);
        fs::write(parent.join("notes.txt"), "notes\n").unwrap();
        forget(&env, &ctx, "parent");
        let kid = add(&env, &ctx, &parent.join("kid"));
        assert_refused(
            &remove_workspace_files(&ctx, &dir),
            &format!("kid at {}", kid.display()),
        );
        assert!(parent.join("notes.txt").is_file() && kid.join(".jj").is_dir());
    }

    #[test]
    fn removal_reports_a_missing_or_replaced_directory_without_scanning_it() {
        let (env, ctx, parent) = fixture();
        let dir = retained(&parent);
        forget(&env, &ctx, "parent");
        fs::rename(&parent, env.path().join("aside")).unwrap();
        assert_eq!(
            remove_workspace_files(&ctx, &dir),
            GuardedRemoval::NothingToRemove
        );
        fs::create_dir(&parent).unwrap();
        assert_refused(&remove_workspace_files(&ctx, &dir), "it was replaced");
        assert!(parent.is_dir());
    }

    /// The original checkout holds the repository, and it can be closed once a
    /// linked workspace is the one named `default`.
    #[test]
    fn removal_refuses_the_directory_that_holds_the_repository() {
        let env = TestEnv::new();
        let root = env.path().join("outer/repo");
        repo_at(&env, &root);
        env.jj(&root, &["workspace", "rename", "main"]);
        let linked = env.path().join("linked");
        let add_default = [
            "workspace",
            "add",
            "--name",
            "default",
            linked.to_str().unwrap(),
        ];
        env.jj(&root, &add_default);
        let ctx = context(&env, &linked);
        forget(&env, &ctx, "main");

        for dir in [root.clone(), env.path().join("outer")] {
            assert_refused(
                &remove_workspace_files(&ctx, &retained(&dir)),
                "it contains this repository",
            );
            assert!(root.join(".jj/repo/store").is_dir(), "{}", dir.display());
        }
    }

    fn git(env: &TestEnv, cwd: &Path, args: &[&str]) {
        let git = Path::new("/usr/bin/git");
        let out = env.audited_utility(git, cwd, args).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn removal_protects_the_git_target_even_when_the_git_data_is_elsewhere() {
        for link in [false, true] {
            let (_env, ctx, parent) = fixture();
            let backend = jujutsu::git_dir(&ctx).unwrap();
            let entry = parent.join(".git");
            let target = ctx.repo_dir().unwrap().join("store/git_target");
            if link {
                symlink(&backend, &entry).unwrap();
                fs::write(target, "../../../../parent/.git").unwrap();
            } else {
                fs::write(&entry, format!("gitdir: {}\n", backend.display())).unwrap();
                fs::write(target, entry.as_os_str().as_encoded_bytes()).unwrap();
            }
            assert_eq!(
                jujutsu::git_dir(&ctx).unwrap().canonicalize().unwrap(),
                backend.canonicalize().unwrap()
            );
            assert!(
                contains_repository(&ctx, &retained(&parent)).unwrap(),
                "symlink: {link}"
            );
            let text = refusal_to_close(&ctx, "parent", &parent);
            assert!(!text.contains("jj workspace forget"), "{text}");
            if !link {
                assert!(text.contains("opened through this directory"), "{text}");
            }
        }
    }

    #[test]
    fn removal_keeps_files_and_gives_a_next_step_if_git_target_is_missing() {
        let (env, ctx, parent) = fixture();
        forget(&env, &ctx, "parent");
        fs::remove_file(ctx.repo_dir().unwrap().join("store/git_target")).unwrap();
        let verdict = remove_workspace_files(&ctx, &retained(&parent));
        assert_refused(
            &verdict,
            "could not check whether it contains this repository",
        );
        assert_refused(&verdict, "by hand");
        assert!(parent.is_dir());
    }

    /// The commits are in the Git directory jj was given, or in the common
    /// directory that one names. Either can be anywhere.
    #[test]
    fn removal_refuses_a_directory_that_holds_the_git_repository() {
        for (case, backend_inside, common_inside) in [
            ("a repository", None, true),
            ("a worktree's directory", Some(true), false),
            ("a worktree's common directory", Some(false), true),
        ] {
            let env = TestEnv::new();
            let place = |inside: bool, name: &str| {
                env.path()
                    .join(if inside { "parent" } else { "." })
                    .join(name)
            };
            let first = env.path().join("first.git");
            git(
                &env,
                env.path(),
                &["init", "--bare", first.to_str().unwrap()],
            );
            let root = env.path().join("repo");
            fs::create_dir(&root).unwrap();
            env.jj(
                &root,
                &["git", "init", "--git-repo", first.to_str().unwrap()],
            );
            let ctx = context(&env, &root);
            let parent = add(&env, &ctx, &env.path().join("parent"));
            forget(&env, &ctx, "parent");

            let common = place(common_inside, "common.git");
            fs::rename(&first, &common).unwrap();
            let backend = backend_inside.map_or_else(
                || common.clone(),
                |inside| {
                    let backend = place(inside, "worktree.git");
                    fs::create_dir(&backend).unwrap();
                    fs::copy(common.join("HEAD"), backend.join("HEAD")).unwrap();
                    fs::write(backend.join("commondir"), common.to_str().unwrap()).unwrap();
                    let gitlink = env.path().join("feat/.git");
                    fs::write(backend.join("gitdir"), gitlink.to_str().unwrap()).unwrap();
                    backend
                },
            );
            let target = root.join(".jj/repo/store/git_target");
            fs::write(target, backend.to_str().unwrap()).unwrap();
            assert_eq!(
                jujutsu::git_dir(&ctx).unwrap().canonicalize().unwrap(),
                backend.canonicalize().unwrap(),
                "{case}: setup"
            );

            assert_refused(
                &remove_workspace_files(&ctx, &retained(&parent)),
                "it contains this repository",
            );
            // Every workspace links to `root`, wherever the Git repository is.
            assert!(contains_repository(&ctx, &retained(&root)).unwrap());
            assert!(common.join("objects").is_dir(), "{case}");
            assert!(backend.join("HEAD").is_file(), "{case}");
        }
    }

    /// `parent`'s contents, with `meanwhile` run once, right before the walk
    /// reads `at`.
    fn contained_with(
        ctx: &RepoContext,
        parent: &Path,
        at: &Path,
        meanwhile: impl FnOnce(),
    ) -> Result<Vec<(Option<String>, PathBuf)>> {
        let mut meanwhile = Some(meanwhile);
        let result = contained_while(ctx, &retained(parent), Some("parent"), |visited| {
            if visited == at
                && let Some(run) = meanwhile.take()
            {
                run();
            }
        });
        assert!(
            meanwhile.is_none(),
            "the walk never reached {}",
            at.display()
        );
        result
    }

    #[test]
    fn a_workspace_created_during_the_walk_is_found() {
        let (env, ctx, parent) = fixture();
        let sub = parent.join("sub");
        fs::create_dir(&sub).unwrap();
        let kid = parent.join("kid");
        // `parent` has been listed by the time `sub` is read.
        let found = contained_with(&ctx, &parent, &sub, || {
            add(&env, &ctx, &kid);
        });
        assert_eq!(found.unwrap(), [named("kid", &kid)]);
    }

    /// Build output comes and goes. Skip a vanished directory unless the
    /// walk already found a workspace there, which may only have moved.
    #[test]
    fn a_directory_that_vanishes_during_the_walk_is_skipped() {
        let (_env, ctx, parent) = fixture();
        let output = parent.join("build/output");
        fs::create_dir_all(&output).unwrap();
        let found = contained_with(&ctx, &parent, &output, || {
            fs::remove_dir(&output).unwrap();
        });
        assert_eq!(found.unwrap(), []);
    }

    /// It may only have moved to where the walk has already been.
    #[test]
    fn a_workspace_that_vanishes_during_the_walk_blocks() {
        let (env, ctx, parent) = fixture();
        let kid = add(&env, &ctx, &parent.join("kid"));
        forget(&env, &ctx, "kid");
        let error = contained_with(&ctx, &parent, &kid.join(".jj"), || {
            fs::rename(&kid, parent.join("moved")).unwrap();
        })
        .unwrap_err();
        assert!(
            format!("{error:#}").contains(&render_path(&kid)),
            "{error:#}"
        );
    }

    #[test]
    fn the_directory_itself_vanishing_during_the_walk_is_an_error() {
        let (env, ctx, parent) = fixture();
        let error = contained_with(&ctx, &parent, &parent, || {
            fs::rename(&parent, env.path().join("aside")).unwrap();
        })
        .unwrap_err();
        assert!(
            format!("{error:#}").contains(&render_path(&parent)),
            "{error:#}"
        );
    }

    fn refusal_to_close(ctx: &RepoContext, name: &str, dir: &Path) -> String {
        let source = ctx
            .assess_workspace(name, jujutsu::WorkspaceRoot::Resolved(dir))
            .unwrap()
            .unwrap();
        format!("{:#}", ensure_deletable(ctx, &source).unwrap_err())
    }

    /// "Close those first" is advice only if ji can close one of them.
    #[test]
    fn a_refused_close_advises_only_what_is_possible() {
        const CLOSE_THOSE: &str = "Close those first";
        const WITHOUT: &str = "lose parent without deleting its files";

        let (env, ctx, parent) = fixture();
        let kid = add(&env, &ctx, &parent.join("kid"));
        let text = refusal_to_close(&ctx, "parent", &parent);
        assert!(
            text.contains(CLOSE_THOSE) && text.contains(WITHOUT),
            "{text}"
        );

        forget(&env, &ctx, "kid");
        let text = refusal_to_close(&ctx, "parent", &parent);
        assert!(
            !text.contains(CLOSE_THOSE) && text.contains(WITHOUT),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "a workspace not registered here at {} (it may belong to another repository; \
                 move it, or remove it if unused)",
                kid.display()
            )),
            "{text}"
        );

        // Nothing closes the workspace named `default`.
        env.jj(ctx.root(), &["workspace", "rename", "main"]);
        let linked = parent.join("linked");
        let add_default = [
            "workspace",
            "add",
            "--name",
            "default",
            linked.to_str().unwrap(),
        ];
        env.jj(ctx.root(), &add_default);
        let text = refusal_to_close(&context(&env, &linked), "parent", &parent);
        assert!(
            text.contains(&format!("default at {}", linked.display())),
            "{text}"
        );
        assert!(
            !text.contains(CLOSE_THOSE) && text.contains(WITHOUT),
            "{text}"
        );
    }

    #[test]
    fn deletion_rechecks_the_name_after_the_entry_snapshot() {
        let (env, ctx, parent) = fixture();
        let other = add(&env, &ctx, &env.path().join("other"));
        crate::commands::snapshot_workspaces(
            &ctx,
            &[("parent", jujutsu::WorkspaceRoot::Resolved(&parent))],
        )
        .unwrap();
        fs::rename(parent.join(".jj"), env.path().join("old-marker")).unwrap();
        fs::rename(other.join(".jj"), parent.join(".jj")).unwrap();
        let text = refusal_to_close(&ctx, "parent", &parent);
        assert!(text.contains("it is workspace other, not parent"), "{text}");
    }

    /// The directory of a forgotten workspace, put where `parent`'s was.
    #[test]
    fn a_close_refuses_a_directory_jj_has_no_name_for() {
        let (env, ctx, parent) = fixture();
        let other = add(&env, &ctx, &env.path().join("other"));
        forget(&env, &ctx, "other");
        fs::rename(&parent, env.path().join("aside")).unwrap();
        fs::rename(&other, &parent).unwrap();
        let err = crate::commands::snapshot_workspaces(
            &ctx,
            &[("parent", jujutsu::WorkspaceRoot::Resolved(&parent))],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("could not tell which workspace"),
            "{err:#}"
        );
    }

    #[test]
    fn a_refused_removal_says_what_to_do_next() {
        let (env, ctx, parent) = fixture();
        let kid = add(&env, &ctx, &parent.join("kid"));
        forget(&env, &ctx, "parent");
        let sealed = parent.join("sealed");
        fs::create_dir(&sealed).unwrap();
        for unreadable in [false, true] {
            let _sealed = unreadable.then(|| Unreadable::new(&sealed));
            let GuardedRemoval::Refused(why) = remove_workspace_files(&ctx, &retained(&parent))
            else {
                panic!("not refused, unreadable: {unreadable}");
            };
            assert_eq!(!why.contains(&render_path(&kid)), unreadable, "{why}");
            assert!(
                why.contains("files were kept") && why.contains("by hand"),
                "{why}"
            );
        }
    }

    /// Deleting through the link would remove only the link.
    #[test]
    fn removal_keeps_a_workspace_whose_recorded_path_is_a_symlink_to_it() {
        let (env, ctx, parent) = fixture();
        let moved = env.path().join("moved");
        fs::rename(&parent, &moved).unwrap();
        symlink(&moved, &parent).unwrap();
        forget(&env, &ctx, "parent");
        assert_refused(
            &remove_workspace_files(&ctx, &retained(&parent)),
            &format!("the files were kept at {}", moved.display()),
        );
        assert!(parent.is_symlink() && moved.join(".jj").is_dir());
    }
}
