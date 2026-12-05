use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

use crate::hooks::{self, TemplateWarning};
use crate::workspace_link::RepoContext;

const CONFIG_TEMPLATE: &str = include_str!("ji.template.toml");

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(rename = "workspace-path", default = "default_workspace_path")]
    pub workspace_path: String,
    /// Override for `{{ repo }}` template variable. Falls back to directory name if unset/empty.
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(rename = "pre-start", default)]
    pub pre_start: BTreeMap<String, String>,
    #[serde(rename = "post-start", default)]
    pub post_start: BTreeMap<String, String>,
    /// File templates: key = relative path, value = template content.
    #[serde(default)]
    pub templates: BTreeMap<String, String>,
    /// Custom jj template for the displayed graph pane (passed to `jj log --template`).
    #[serde(rename = "log-template", default)]
    pub log_template: Option<String>,
    /// Override the author on every revision created by ji via `jj metaedit --author`.
    #[serde(rename = "ji-author", default)]
    pub ji_author: Option<String>,
    /// Restore Finder-relevant xattrs (macOS alias flag, resource fork) after
    /// operations that materialize working-copy files. Gates the xattr writes
    /// only; the fidelity warnings are always emitted.
    #[serde(
        rename = "preserve-finder-xattrs",
        default = "default_preserve_finder_xattrs"
    )]
    pub preserve_finder_xattrs: bool,
    /// Template validation warnings collected at config load time.
    #[serde(skip)]
    pub warnings: Vec<TemplateWarning>,
}

fn default_workspace_path() -> String {
    "../{{ repo }}.{{ bookmark }}".to_string()
}

fn default_preserve_finder_xattrs() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self {
            workspace_path: default_workspace_path(),
            repo: None,
            pre_start: BTreeMap::new(),
            post_start: BTreeMap::new(),
            templates: BTreeMap::new(),
            log_template: None,
            ji_author: None,
            preserve_finder_xattrs: default_preserve_finder_xattrs(),
            warnings: Vec::new(),
        }
    }
}

/// Resolve the `{{ repo }}` variable: use the config override if non-empty,
/// otherwise fall back to the repository directory name.
pub fn resolve_repo_name(config: &Config, repo_root: &Path) -> String {
    if let Some(ref name) = config.repo {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    repo_root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Whether an entry exists at `path`, distinguishing absence from an
/// indeterminate answer.
///
/// `symlink_metadata` says whether *something* is there; it is the only call
/// that can, since `metadata` reports a dangling symlink as `NotFound`. `metadata` then resolves it, as the read
/// will. An entry that exists but does not resolve is an error: it is neither
/// absent nor usable.
///
/// Re-proves the repository before each filesystem call.
fn entry_exists(ctx: &RepoContext, path: &Path) -> Result<bool> {
    ctx.ensure_current()?;
    match std::fs::symlink_metadata(path) {
        // `NotFound` only. `workspace_link::is_absence` also counts
        // `NotADirectory`, because there `ENOTDIR` proves non-attachment, the
        // fail-closed conclusion. Here "absent" means "run with defaults": no
        // configured hooks, so creation proceeds with no approval gate. A
        // `.config` that is a file, or that stops being a directory before the
        // child's lookup, therefore aborts.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("could not determine whether {} exists", path.display()));
        }
        Ok(_) => {}
    }
    ctx.ensure_current()?;
    std::fs::metadata(path)
        .map(|_| true)
        .with_context(|| format!("{} exists but could not be read", path.display()))
}

/// Load `<repo>/.config/ji.toml`, or `Config::default()` when there is none.
///
/// The identity check runs before the existence probe, and the order matters:
/// an absent file and a repository that stopped being ours both present as
/// "nothing to read", and only the first may be answered with defaults. It
/// runs again before the read.
///
/// Only a positively established absence yields defaults. Treating any
/// metadata error as "no config" would fail open: in a hook-configured
/// repository `configured_hooks` would return empty, so `gate_interactive`
/// resolves neither identity nor store and creation proceeds with no approval
/// gate. `fs::metadata` alone is not enough either, because it follows
/// symlinks and reports a dangling `.config/ji.toml` as `NotFound`. See
/// [`entry_exists`]; any error other than "no entry" aborts.
///
/// Attachment decisions avoid `symlink_metadata` because jj follows symlinks
/// and ji must match it. This is a different question ("is there an entry at
/// this name?"), and `symlink_metadata` is the only call that answers it.
pub fn load_config(ctx: &RepoContext) -> Result<Config> {
    ctx.ensure_current()?;
    let config_dir = ctx.root().join(".config");
    let config_path = config_dir.join("ji.toml");
    // The parent is validated the same way, so a dangling or non-directory
    // `.config` aborts rather than reading as "no config".
    if !entry_exists(ctx, &config_dir)? {
        return Ok(Config::default());
    }
    if !entry_exists(ctx, &config_path)? {
        return Ok(Config::default());
    }
    ctx.ensure_current()?;
    let contents = std::fs::read_to_string(&config_path)
        .with_context(|| format!("failed to read {}", config_path.display()))?;
    let mut config: Config = toml::from_str(&contents)?;

    // Validate all template strings for unrecognized or malformed variables.
    let mut warnings = Vec::new();
    warnings.extend(hooks::validate_template(
        &config.workspace_path,
        "workspace-path",
        hooks::PATH_VARS,
    ));
    warnings.extend(hooks::validate_workspace_path_template(
        &config.workspace_path,
    ));
    let sections: &[(&str, &BTreeMap<String, String>)] = &[
        ("pre-start", &config.pre_start),
        ("post-start", &config.post_start),
        ("templates", &config.templates),
    ];
    for (section, map) in sections {
        for (key, value) in *map {
            warnings.extend(hooks::validate_template(
                value,
                &format!("{section}/{key}"),
                hooks::HOOK_VARS,
            ));
        }
    }
    // Template *keys* are paths, not templates: flag ones that would escape.
    warnings.extend(hooks::validate_template_keys(config.templates.keys()));
    config.warnings = warnings;

    Ok(config)
}

/// Write the config template into `<repo>/.config/ji.toml`.
///
/// Re-proved before the directory creation and before the write. `create_new`
/// makes the existence check and the write one operation, so the file cannot
/// appear in between, and it refuses a final-component symlink rather than
/// following it (the same pattern as `hooks::write_templates`).
pub fn create_config(ctx: &RepoContext) -> Result<()> {
    use std::io::Write as _;

    let config_dir = ctx.root().join(".config");
    let config_path = config_dir.join("ji.toml");

    ctx.ensure_current()?;
    std::fs::create_dir_all(&config_dir)
        .with_context(|| format!("failed to create {}", config_dir.display()))?;
    ctx.ensure_current()?;
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&config_path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            anyhow::bail!("{} already exists", config_path.display());
        }
        Err(e) => {
            return Err(e).with_context(|| format!("failed to write {}", config_path.display()));
        }
    };
    file.write_all(CONFIG_TEMPLATE.as_bytes())
        .with_context(|| format!("failed to write {}", config_path.display()))?;

    eprintln!("(ji)::config created {}", config_path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dangling_config_symlink_is_not_an_absent_config() {
        // `metadata` reports a dangling `.config/ji.toml` as `NotFound`; read
        // as absent, it would drop the hooks and with them the approval gate.
        // Only `symlink_metadata` tells the two apart.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();
        std::fs::create_dir_all(repo_root.join(".config")).unwrap();
        std::os::unix::fs::symlink(
            repo_root.join(".config/nowhere.toml"),
            repo_root.join(".config/ji.toml"),
        )
        .unwrap();

        let err = format!("{:#}", load_config(&ctx).unwrap_err());
        assert!(
            err.contains("exists but could not be read"),
            "a dangling config must abort, not silently read as an unconfigured \
             repository: {err}"
        );
    }

    #[test]
    fn a_config_parent_that_is_not_a_directory_aborts() {
        // A dangling or non-directory `.config` aborts. `ENOTDIR` is not an
        // absence here, unlike in `workspace_link::is_absence`; see the
        // comment in `entry_exists`.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        // Positive control: genuinely absent is the one case answered with
        // defaults, so the refusals below are not just "everything aborts".
        assert_eq!(
            load_config(&ctx).unwrap().workspace_path,
            default_workspace_path()
        );

        // Each shape has its own message, and they are asserted separately: a
        // plain file fails at the *child* lookup with `ENOTDIR`, while a
        // dangling symlink exists but does not resolve. An `||` over both
        // fragments would prove nothing, since one contains the other.
        for (why, make, expected) in [
            (
                "a plain file",
                Box::new(|p: &Path| {
                    std::fs::write(p, b"not a directory").unwrap();
                }) as Box<dyn Fn(&Path)>,
                "could not determine whether",
            ),
            (
                "a dangling symlink",
                Box::new(|p: &Path| {
                    std::os::unix::fs::symlink(p.with_file_name("nowhere"), p).unwrap();
                }),
                "exists but could not be read",
            ),
        ] {
            let dot_config = repo_root.join(".config");
            make(&dot_config);
            let err = format!("{:#}", load_config(&ctx).unwrap_err());
            assert!(
                err.contains(expected),
                "`.config` as {why} must abort rather than read as an \
                 unconfigured repository, naming {expected:?}: {err}"
            );
            std::fs::remove_file(&dot_config).unwrap();
        }
    }

    #[test]
    fn creating_a_config_is_one_operation_rather_than_a_check_and_a_write() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        create_config(&ctx).unwrap();
        assert!(repo_root.join(".config/ji.toml").exists());

        let err = format!("{:#}", create_config(&ctx).unwrap_err());
        assert!(err.contains("already exists"), "{err}");

        // `create_new` refuses a final-component symlink rather than following
        // it, which an `exists()` probe followed by a write could not do.
        std::fs::remove_file(repo_root.join(".config/ji.toml")).unwrap();
        let target = repo_root.join(".config/elsewhere.toml");
        std::os::unix::fs::symlink(&target, repo_root.join(".config/ji.toml")).unwrap();
        assert!(create_config(&ctx).is_err());
        assert!(
            !target.exists(),
            "the write must not have followed the symlink to its target"
        );
    }

    #[test]
    fn config_access_refuses_a_repository_that_stopped_being_ours() {
        // Covers `load_config` and `ji init`'s config write. A real context
        // over a real tree, not `RepoContext::for_test`: a guard test that
        // passes because the path does not exist proves nothing.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();

        // Happy path first, so the refusals below cannot be an artefact of an
        // unusable fixture.
        assert_eq!(
            load_config(&ctx).unwrap().workspace_path,
            default_workspace_path()
        );

        std::fs::remove_dir_all(repo_root.join(".jj")).unwrap();
        assert!(
            load_config(&ctx).is_err(),
            "an unprovable repository must not read as an unconfigured one — an \
             absent file and a repository that stopped being ours both present as \
             'nothing to read', and only the first may be answered with defaults"
        );
        assert!(create_config(&ctx).is_err());
        assert!(
            !repo_root.join(".config").exists(),
            "nothing may be written into a repository that stopped being ours"
        );
    }

    /// `cmd_init` is exactly anchoring followed by `create_config(&ctx)`, so
    /// this is `ji init`'s post-anchor config-write surface. Replacing the root
    /// with a real B leaves a writable tree; missing `.jj` cannot explain refusal.
    #[test]
    fn init_config_write_refuses_a_root_replaced_by_another_repository() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo-a");
        let other = env.path().join("repo-b");
        for path in [&root, &other] {
            std::fs::create_dir_all(path).unwrap();
            env.jj(path, &["git", "init", "--no-colocate"]);
        }
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            crate::jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        std::fs::rename(&root, env.path().join("repo-a-retained")).unwrap();
        std::fs::rename(other, &root).unwrap();

        let result = create_config(&ctx);
        for path in [".config", ".config/ji.toml", ".ji", ".ji/subprocess.log"] {
            assert!(!root.join(path).exists(), "created {path} in B's tree");
        }
        let err = result.expect_err("ji init must refuse a replacement repository");
        assert_eq!(
            format!("{err:#}"),
            format!(
                "repository identity changed: the repository directory {} \
                 belongs to a different repository",
                crate::approvals::render_path(
                    &std::fs::canonicalize(root.join(".jj/repo")).unwrap()
                ),
            ),
            "the config write must refuse through ensure_current"
        );
    }

    /// The post-anchor `ji init` phase must re-prove before the file write,
    /// even when directory creation already succeeded in the anchored repo.
    #[test]
    fn init_config_write_re_proves_after_creating_the_directory() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo-a");
        let other = env.path().join("repo-b");
        for path in [&root, &other] {
            std::fs::create_dir_all(path).unwrap();
            env.jj(path, &["git", "init", "--no-colocate"]);
        }
        let mut ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            crate::jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let retained = env.path().join("repo-a-retained");
        let old_root = retained.clone();
        let replaced_root = root.clone();
        ctx.set_phase_hook(move |n| {
            // Proof 0 guards mkdir. Proof 1 runs after mkdir and immediately
            // before opening ji.toml; A's new .config must move aside with A.
            if n == 1 {
                assert!(replaced_root.join(".config").is_dir());
                assert!(!replaced_root.join(".config/ji.toml").exists());
                std::fs::rename(&replaced_root, &old_root).unwrap();
                std::fs::rename(&other, &replaced_root).unwrap();
            }
        });

        let err = create_config(&ctx)
            .expect_err("the second guard must refuse a root replaced after directory creation");
        assert_eq!(ctx.proofs_taken(), 2, "the file write's own proof refuses");
        assert_eq!(
            format!("{err:#}"),
            format!(
                "repository identity changed: the repository directory {} \
                 belongs to a different repository",
                crate::approvals::render_path(
                    &std::fs::canonicalize(root.join(".jj/repo")).unwrap()
                ),
            ),
            "the file write must refuse through ensure_current"
        );
        assert!(
            retained.join(".config").is_dir(),
            "mkdir ran in A before replacement"
        );
        assert!(
            !retained.join(".config/ji.toml").exists(),
            "A received no config file"
        );
        assert!(
            !root.join(".config/ji.toml").exists(),
            "B received no config file"
        );
        assert!(
            !root.join(".config").exists(),
            "B received no config directory"
        );
    }
}
