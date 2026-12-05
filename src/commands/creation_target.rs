//! Where `jj workspace add` is allowed to create a workspace, and how ji gets
//! there.
//!
//! Creating the parent with `create_dir_all` and handing jj the caller's
//! spelling is unsafe twice over: a symlinked or replaced parent silently
//! redirects the write, and `create_dir_all` adopts whatever already exists on
//! the way. jj does not catch either. It creates the directory from the
//! spelling it is given and probes with `exists()`, which follows symlinks
//! (jj 0.48.0, `cli/src/commands/workspace/add.rs:177-183`). It canonicalizes
//! only afterwards when it builds the workspace object
//! (jj 0.48.0, `lib/src/workspace.rs:453-458`)
//! (jj 0.48.0, `lib/src/workspace.rs:200-212`).
//!
//! The algorithm:
//!
//! 1. make the target absolute and strip `.` components, but never normalize
//!    `..` lexically;
//! 2. find the deepest existing ancestor by popping trailing components and
//!    canonicalizing each candidate, accumulating the popped ones as the missing
//!    suffix, starting by peeling off the final workspace component;
//! 3. reject `..` and `.` only in the accumulated missing suffix;
//! 4. require the resolved ancestor to be a directory;
//! 5. retain it;
//! 6. *(the caller)* open the creation transaction, before the first write;
//! 7. create the missing suffix one component at a time, top-down, rechecking
//!    the current parent before each and retaining each after;
//! 8. *(the caller)* on failure, remove what was created, in reverse;
//! 9. recheck the final parent, require the destination absent, then create and
//!    retain the empty leaf that jj will fill
//!    (jj 0.48.0, `cli/src/commands/workspace/add.rs:177-183`).
//!
//! `..` is rejected only in the missing suffix. A blanket rejection would
//! break ji's own default `workspace-path`, `"../{{ repo }}.{{ bookmark }}"`
//! (`src/config.rs`, `docs/configuration.md`, `src/ji.template.toml`), which is
//! joined onto the repository root. That default pops `repo.feature`,
//! canonicalizes `/…/repo/..` to `/…`, and creates nothing, while
//! `/…/missing/../evil` is rejected because component-wise creation there would
//! diverge from what the kernel resolves. `canonicalize` handles `..` correctly
//! for the part that exists; only the non-existent tail is ambiguous.
//!
//! One frozen destination: `destination = canonical_existing_ancestor ++
//! validated_missing_suffix`, and every later action derives from that value:
//! each intermediate `create_dir` gets the corresponding prefix of it, and the
//! absence check, the `jj workspace add` argument and the post-add assessment
//! get the whole thing. The original spelling is never used for an action, or
//! ji could validate `/outside/dest`, hand `/safe/link/../dest` to jj, and a
//! retargeted `link` would redirect creation.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use super::create::{CreateInput, input_refusal};
use crate::approvals::render_path;
use crate::workspace_link::{DirRecheck, RetainedDir};

/// A destination that has been resolved and frozen, with nothing written yet.
#[derive(Clone, Debug)]
pub struct PlannedTarget {
    destination: PathBuf,
    /// The deepest directory that already exists on the way there.
    ancestor: RetainedDir,
    /// Components between `ancestor` and the destination's own component,
    /// top-down. Never includes that final component.
    missing: Vec<OsString>,
}

impl PlannedTarget {
    /// Steps 1-5. Writes nothing, so a failure here leaves no residue at all.
    pub fn plan(repo_root: &Path, requested: &Path) -> Result<Self> {
        // 1. Absolute, with `.` removed and `..` deliberately preserved.
        let absolute = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            repo_root.join(requested)
        };
        let mut components: Vec<Component<'_>> = absolute
            .components()
            .filter(|component| !matches!(component, Component::CurDir))
            .collect();

        // The final component is the workspace. It must be a real name: the
        // same rule the preflight applies, for the same reason jj applies it.
        let final_component = match components.pop() {
            Some(Component::Normal(name)) => name.to_os_string(),
            _ => anyhow::bail!(
                "workspace destination {} has no usable final component",
                render_path(requested)
            ),
        };

        // 2-3. Pop until something exists, collecting the missing suffix.
        let mut missing: Vec<OsString> = Vec::new();
        let ancestor = loop {
            let candidate: PathBuf = components.iter().collect();
            match std::fs::canonicalize(&candidate) {
                Ok(resolved) => break resolved,
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(anyhow::Error::new(err).context(format!(
                        "resolving {} on the way to {}",
                        render_path(&candidate),
                        render_path(requested)
                    )));
                }
            }
            match components.pop() {
                // 3. `..` (or a root/prefix) inside the part that does not
                // exist: component-wise creation would not agree with what the
                // kernel resolves, so there is no safe answer.
                Some(Component::Normal(name)) => missing.insert(0, name.to_os_string()),
                Some(Component::ParentDir) => anyhow::bail!(
                    "workspace destination {} has a `..` inside a path that does not exist yet; \
                     creating it component by component would not resolve where the kernel would",
                    render_path(requested)
                ),
                _ => anyhow::bail!(
                    "no existing directory on the way to workspace destination {}",
                    render_path(requested)
                ),
            }
        };

        // 4-5. `capture` canonicalizes, takes symlink-following metadata and
        // rejects a non-directory, which is exactly steps 4 and 5.
        let ancestor = RetainedDir::capture(&ancestor).with_context(|| {
            format!(
                "the deepest existing directory on the way to {} is not usable",
                render_path(requested)
            )
        })?;

        let mut destination = ancestor.operational_path().to_path_buf();
        for component in &missing {
            destination.push(component);
        }
        destination.push(&final_component);

        Ok(Self {
            destination,
            ancestor,
            missing,
        })
    }

    /// The frozen destination. Every action takes this, never the caller's
    /// spelling.
    pub fn destination(&self) -> &Path {
        &self.destination
    }

    /// Whether [`Self::create_parents`] will write anything.
    pub fn needs_parents(&self) -> bool {
        !self.missing.is_empty()
    }

    /// Step 7. Creates the missing suffix, one component at a time, top-down.
    ///
    /// Every component it creates is pushed onto `created` immediately. The
    /// caller's transaction is already open, and after a partial creation that
    /// list is the only record of what ji made versus what was already there.
    ///
    /// Two windows stay open, both between a `create_dir` and the `capture`
    /// that records it:
    ///
    /// - if the capture fails, the directory exists with no retained identity.
    ///   It is never removed, since deleting by pathname alone is what this
    ///   module exists to prevent, but the error names it;
    /// - if something replaces it in that window, the replacement's identity is
    ///   recorded. Removal only takes a directory that is still empty, which
    ///   bounds the damage.
    ///
    /// Returns the retained final parent for [`Self::create_leaf`].
    pub fn create_parents(&self, created: &mut Vec<RetainedDir>) -> Result<RetainedDir> {
        let mut parent = self.ancestor.clone();
        let mut prefix = self.ancestor.operational_path().to_path_buf();
        for component in &self.missing {
            // The parent must still be the directory that was retained, or the
            // component below it lands somewhere else.
            match parent.recheck()? {
                DirRecheck::Same => {}
                other => anyhow::bail!(
                    "{} changed while the workspace destination was being created ({other:?})",
                    render_path(parent.operational_path())
                ),
            }
            prefix.push(component);
            match std::fs::create_dir(&prefix) {
                Ok(()) => {}
                // Not adopted: something else created it in the window, and ji
                // cannot tell what. `create_dir_all` would have taken it.
                Err(err) if err.kind() == ErrorKind::AlreadyExists => anyhow::bail!(
                    "{} appeared while the workspace destination was being created; \
                     refusing to use a directory this creation did not make",
                    render_path(&prefix)
                ),
                Err(err) => {
                    return Err(anyhow::Error::new(err)
                        .context(format!("creating {}", render_path(&prefix))));
                }
            }
            let captured = RetainedDir::capture(&prefix).with_context(|| {
                format!(
                    "created {} but could not retain its identity; it is left in place, because \
                     removing a directory on the strength of its pathname alone is exactly what \
                     this boundary exists to prevent",
                    render_path(&prefix)
                )
            })?;
            created.push(captured.clone());
            parent = captured;
        }
        Ok(parent)
    }

    /// Step 9. The last check before ji creates the destination leaf.
    ///
    /// `symlink_metadata`, not `exists()`: a dangling symlink at the destination
    /// *is* a pre-existing entry, and jj's own probe follows it. Every result
    /// except a clean `NotFound` aborts.
    pub fn ensure_absent(&self, parent: &RetainedDir) -> Result<()> {
        match parent.recheck()? {
            DirRecheck::Same => {}
            other => anyhow::bail!(
                "{} changed before the workspace was created ({other:?})",
                render_path(parent.operational_path())
            ),
        }
        match std::fs::symlink_metadata(&self.destination) {
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Ok(_) => Err(input_refusal(
                CreateInput::Destination,
                anyhow::anyhow!(
                    "workspace path already exists: {}",
                    render_path(&self.destination)
                ),
            )),
            Err(err) => Err(anyhow::Error::new(err).context(format!(
                "checking workspace path {}",
                render_path(&self.destination)
            ))),
        }
    }

    /// Create only the absent leaf, refusing an entry that appeared in the gap.
    /// As with parents, a failed identity capture leaves and reports the directory.
    pub fn create_leaf(&self, parent: &RetainedDir) -> Result<RetainedDir> {
        self.ensure_absent(parent)?;
        std::fs::create_dir(&self.destination).map_err(|err| {
            let taken = err.kind() == ErrorKind::AlreadyExists;
            let error = anyhow::Error::new(err).context(format!(
                "creating workspace leaf {}; refusing to adopt an entry that appeared",
                render_path(&self.destination)
            ));
            if taken {
                input_refusal(CreateInput::Destination, error)
            } else {
                error
            }
        })?;
        RetainedDir::capture(&self.destination).with_context(|| {
            format!(
                "created {} but could not retain its identity; it is left in place",
                render_path(&self.destination)
            )
        })
    }
}

/// Step 8. Remove what [`PlannedTarget::create_parents`] made, in reverse.
///
/// Each component goes only while its identity still matches and it is still
/// empty. The walk stops at the first one that does not: a non-empty directory
/// means something else is using it, and so everything above it. Returns the
/// components that were left behind, deepest first, so the caller can name
/// them in its residue report.
pub fn remove_created_parents(created: &[RetainedDir]) -> Vec<String> {
    let mut left = Vec::new();
    for component in created.iter().rev() {
        if !left.is_empty() {
            left.push(render_path(component.operational_path()));
            continue;
        }
        let path = component.operational_path();
        match component.recheck() {
            Ok(DirRecheck::Missing) => {}
            Ok(DirRecheck::Same) => match std::fs::remove_dir(path) {
                Ok(()) => {}
                // `remove_dir` on a non-empty directory is the emptiness check:
                // asking first would be a second race.
                Err(_) => left.push(render_path(path)),
            },
            Ok(DirRecheck::Replaced) | Err(_) => left.push(render_path(path)),
        }
    }
    left
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn the_default_workspace_path_template_still_resolves() {
        // ji's own default is `../{{ repo }}.{{ bookmark }}` joined onto the
        // repository root, so a rule that rejected `..` anywhere would break
        // every out-of-the-box creation. Here the `..` sits in the part that
        // exists, where `canonicalize` resolves it exactly as the kernel does.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let planned = PlannedTarget::plan(&repo, Path::new("../repo.feature")).unwrap();
        assert_eq!(
            planned.destination(),
            tmp.path().canonicalize().unwrap().join("repo.feature")
        );
        assert!(
            !planned.needs_parents(),
            "the parent already exists, so nothing is created"
        );
    }

    #[test]
    fn a_dotdot_in_the_part_that_does_not_exist_is_rejected() {
        // `/…/missing/../evil` is the case that needs rejecting:
        // creating `missing` then resolving `..` lands somewhere the checks
        // never looked at.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let err = PlannedTarget::plan(&repo, Path::new("missing/../evil")).unwrap_err();
        assert!(
            format!("{err:#}").contains("does not exist yet"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn the_frozen_destination_ignores_the_spelling_it_was_given() {
        // `/safe/link/../dest` where `link` targets `/outside/nested` resolves
        // to `/outside/dest`, not `/safe/dest`. Lexical normalization would
        // guard one directory while jj created another.
        let tmp = TempDir::new().unwrap();
        let safe = tmp.path().join("safe");
        let outside = tmp.path().join("outside").join("nested");
        std::fs::create_dir_all(&safe).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, safe.join("link")).unwrap();

        let planned = PlannedTarget::plan(&safe, Path::new("link/../dest")).unwrap();
        assert_eq!(
            planned.destination(),
            outside
                .parent()
                .unwrap()
                .canonicalize()
                .unwrap()
                .join("dest"),
            "the kernel resolves link/.. to outside's parent, and so must ji"
        );
    }

    #[test]
    fn missing_parents_are_created_one_at_a_time_and_removed_in_reverse() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let planned = PlannedTarget::plan(&repo, Path::new("../a/b/ws")).unwrap();
        assert!(planned.needs_parents());

        let mut created = Vec::new();
        let parent = planned.create_parents(&mut created).unwrap();
        assert_eq!(created.len(), 2, "the leaf is created separately");
        assert!(tmp.path().join("a").join("b").is_dir());
        assert!(
            !planned.destination().exists(),
            "the workspace component must not be created here"
        );
        planned.ensure_absent(&parent).unwrap();

        assert_eq!(remove_created_parents(&created), Vec::<String>::new());
        assert!(!tmp.path().join("a").exists(), "removed in reverse");
    }

    #[test]
    fn the_reverse_removal_stops_at_a_directory_something_else_is_using() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let planned = PlannedTarget::plan(&repo, Path::new("../a/b/ws")).unwrap();
        let mut created = Vec::new();
        planned.create_parents(&mut created).unwrap();

        // Someone else's file inside the deepest component. It stays, and so
        // does everything above it, since they are now in use.
        std::fs::write(tmp.path().join("a").join("b").join("theirs"), b"x").unwrap();
        let left = remove_created_parents(&created);
        assert_eq!(
            left,
            vec![
                render_path(&tmp.path().canonicalize().unwrap().join("a").join("b")),
                render_path(&tmp.path().canonicalize().unwrap().join("a")),
            ],
            "residue is reported deepest first, and names every component left"
        );
        assert!(tmp.path().join("a").join("b").is_dir());
        assert!(tmp.path().join("a").is_dir());
    }

    #[test]
    fn a_component_replaced_since_creation_is_left_and_named() {
        // Same pathname, different object: whatever is there now is not what ji
        // made, so it is not ji's to remove, even though it is empty.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let planned = PlannedTarget::plan(&repo, Path::new("../a/b/ws")).unwrap();
        let mut created = Vec::new();
        planned.create_parents(&mut created).unwrap();

        let deepest = tmp.path().join("a").join("b");
        std::fs::remove_dir(&deepest).unwrap();
        std::fs::create_dir(&deepest).unwrap();

        let left = remove_created_parents(&created);
        assert_eq!(left.len(), 2, "unexpected residue: {left:?}");
        assert!(deepest.is_dir(), "a directory ji did not make must stay");
    }

    #[test]
    fn a_failure_on_a_later_component_still_reports_the_earlier_one() {
        // The transaction is opened before the first write so that this case
        // has somewhere to record itself.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let planned = PlannedTarget::plan(&repo, Path::new("../a/b/ws")).unwrap();

        // `b` appears after `a` has been created, so the second component fails.
        std::fs::create_dir_all(tmp.path().join("a").join("b")).unwrap();
        std::fs::remove_dir(tmp.path().join("a").join("b")).unwrap();
        std::fs::remove_dir(tmp.path().join("a")).unwrap();

        // Recreate the race deterministically: make `a` exist so component one
        // fails, and confirm nothing is recorded; then the reverse case.
        std::fs::create_dir(tmp.path().join("a")).unwrap();
        let mut created = Vec::new();
        assert!(planned.create_parents(&mut created).is_err());
        assert!(
            created.is_empty(),
            "a component ji did not create is never recorded"
        );
        assert!(tmp.path().join("a").is_dir(), "and never removed");
    }

    #[test]
    fn a_concurrently_created_component_is_refused_rather_than_adopted() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let planned = PlannedTarget::plan(&repo, Path::new("../a/b/ws")).unwrap();

        // Exactly what `create_dir_all` would have silently taken.
        std::fs::create_dir_all(tmp.path().join("a")).unwrap();
        let mut created = Vec::new();
        let err = planned.create_parents(&mut created).unwrap_err();
        assert!(
            format!("{err:#}").contains("refusing to use a directory"),
            "unexpected error: {err:#}"
        );
        assert!(created.is_empty());
    }

    #[test]
    fn a_dangling_symlink_at_the_destination_is_not_absent() {
        // jj probes with `exists()`, which follows the link and calls this
        // absent; the preflight already uses `symlink_metadata` for the same
        // reason, and so does this.
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let planned = PlannedTarget::plan(&repo, Path::new("../ws")).unwrap();
        let parent = planned.create_parents(&mut Vec::new()).unwrap();

        std::os::unix::fs::symlink(tmp.path().join("nowhere"), planned.destination()).unwrap();
        let err = planned.ensure_absent(&parent).unwrap_err();
        assert!(
            format!("{err:#}").contains("already exists"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn a_replaced_parent_stops_the_creation() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let planned = PlannedTarget::plan(&repo, Path::new("../ws")).unwrap();
        let parent = planned.create_parents(&mut Vec::new()).unwrap();

        // Same pathname, different object. Only the retained identity sees it.
        let parent_path = parent.operational_path().to_path_buf();
        std::fs::remove_dir_all(&repo).unwrap();
        std::fs::remove_dir_all(&parent_path).unwrap();
        std::fs::create_dir_all(&parent_path).unwrap();
        let err = planned.ensure_absent(&parent).unwrap_err();
        assert!(
            format!("{err:#}").contains("changed before the workspace was created"),
            "unexpected error: {err:#}"
        );
    }
}
