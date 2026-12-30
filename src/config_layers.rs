//! Guard for the config layers that machine-read isolation cannot remove.
//!
//! ji's machine reads run with `JJ_CONFIG=` (`jujutsu::isolate`), which drops
//! the user and system layers and their aliases. The repo and workspace layers
//! still load (jj 0.48.0, `cli/src/config.rs:599-607`)
//! (jj 0.48.0, `cli/src/config.rs:675-687`), and no higher layer can
//! remove an alias defined in one (jj 0.48.0, `cli/src/config.rs:1186-1240`). So ji reads
//! those layers' TOML itself, as data rather than through a jj template an
//! alias could redefine, and refuses when one shadows a name ji relies on.
//!
//! Layer files, as jj resolves them: a
//! `config-id` marker in `.jj/repo` (repo) or `workspace-config-id` in `.jj`
//! (workspace) selects `<store>/repos/<id>/config.toml` or
//! `<store>/workspaces/<id>/config.toml`
//! (jj 0.48.0, `cli/src/config.rs:62-63`)
//! (jj 0.48.0, `cli/src/config.rs:458-472`)
//! (jj 0.48.0, `config/src/secure_config.rs:163-197`). jj loads that file even when the
//! entry's `metadata.binpb` is missing (it regenerates the metadata and keeps
//! the file) (jj 0.48.0, `config/src/secure_config.rs:200-209`)
//! (jj 0.48.0, `config/src/secure_config.rs:382-389`). With no marker, jj migrates
//! the legacy `.jj/repo/config.toml` or `.jj/workspace-config.toml`, so those count too
//! (jj 0.48.0, `config/src/secure_config.rs:319-352`)
//! (jj 0.48.0, `config/src/secure_config.rs:394-395`).

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::jujutsu::JjEnv;
use crate::workspace_link::RepoContext;

/// Every non-method identifier ji's production templates use: functions,
/// keywords, `self`, and lambda parameters. Pinned by
/// `jujutsu::tests::every_production_template_and_revset_name_is_guarded`.
pub const TEMPLATE_NAMES: &[&str] = &[
    "attributes",
    "b",
    "bookmarks",
    "c",
    "change_id",
    "commit_id",
    "committer",
    "description",
    "empty",
    "file_type",
    "id",
    "json",
    "local_bookmarks",
    "name",
    "op",
    "parents",
    "path",
    "remote_bookmarks",
    "remote_tags",
    "revset",
    "self",
    "stringify",
    "t",
    "tags",
    "try",
    "w",
    "working_copies",
];

/// Every jj revset function ji's production revsets call. Pinned by the same
/// census as [`TEMPLATE_NAMES`].
pub const REVSET_NAMES: &[&str] = &[
    "all",
    "ancestors",
    "bookmarks",
    "change_id",
    "children",
    "commit_id",
    "description",
    "empty",
    "fork_point",
    "heads",
    "latest",
    "none",
    "parents",
    "present",
    "root",
    "roots",
    "tags",
    "tracked_remote_bookmarks",
    "untracked_remote_bookmarks",
    "visible_heads",
    "working_copies",
];

const ALIAS_TABLES: [(&str, &[&str]); 2] = [
    ("template-aliases", TEMPLATE_NAMES),
    ("revset-aliases", REVSET_NAMES),
];

/// The names `table` declares in `doc`, at the top level and in every
/// `[[--scope]]` entry: the declaration up to any `(`, trimmed.
#[cfg(test)]
pub(crate) fn alias_names(doc: &toml::Table, table: &str) -> Vec<String> {
    declarations(doc, table)
        .into_iter()
        .map(|decl| declared_name(&decl).to_owned())
        .collect()
}

fn declared_name(decl: &str) -> &str {
    decl.split('(').next().unwrap_or(decl).trim()
}

fn declarations(doc: &toml::Table, table: &str) -> Vec<String> {
    let scopes = doc
        .get("--scope")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_table);
    std::iter::once(doc)
        .chain(scopes)
        .filter_map(|t| t.get(table).and_then(toml::Value::as_table))
        .flat_map(|t| t.keys().cloned())
        .collect()
}

/// `(table, declaration, name)` for every alias in `doc` that redefines a
/// name ji relies on, in table then declaration order.
pub(crate) fn shadowing(doc: &toml::Table) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for (table, names) in ALIAS_TABLES {
        let mut decls = declarations(doc, table);
        decls.sort();
        for decl in decls {
            let name = declared_name(&decl);
            if names.contains(&name) {
                found.push((table.to_owned(), decl.clone(), name.to_owned()));
            }
        }
    }
    found
}

/// jj's secure-config store root as jj would compute it in `env`:
/// `$XDG_CONFIG_HOME/jj` when that is set to an absolute path, otherwise
/// `<home>/.config/jj`. jj selects etcetera's XDG strategy
/// (jj 0.48.0, `cli/src/config.rs:372-375`) and appends `jj`
/// (jj 0.48.0, `cli/src/config.rs:290-292`). The strategy ignores relative and empty values.
///
/// Like etcetera's XDG strategy, which jj uses, the home directory is
/// resolved first ([`JjEnv::home_dir`]). Where it cannot be, this is an
/// error rather than "no store": the guards then refuse instead of scanning
/// nothing while jj loads a layer they never saw.
pub fn secure_store_root(env: &JjEnv) -> Result<PathBuf> {
    let Some(home) = env.home_dir() else {
        anyhow::bail!(
            "cannot locate jj's config store to check it for aliases: {}",
            match env {
                JjEnv::Inherited => {
                    "HOME is unset or empty and the system has no home directory for this user"
                }
                JjEnv::Exact { .. } => "the explicit jj environment has no non-empty HOME",
            }
        );
    };
    let xdg = env
        .var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    Ok(xdg.unwrap_or_else(|| home.join(".config")).join("jj"))
}

/// The config file jj loads for one secure layer, if any.
fn layer_file(
    store: &Path,
    dir: &Path,
    marker: &str,
    kind: &str,
    legacy: &str,
) -> Result<Option<PathBuf>> {
    let marker_path = dir.join(marker);
    match std::fs::read_to_string(&marker_path) {
        Ok(id) => {
            // jj refuses anything but 20 hex digits itself.
            if id.len() != 20 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(None);
            }
            Ok(Some(store.join(kind).join(id).join("config.toml")))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(dir.join(legacy))),
        Err(e) => Err(e).with_context(|| format!("reading {}", marker_path.display())),
    }
}

/// Shadowing found in `file`, as error lines; nothing if it does not exist.
fn scan_file(file: &Path, lines: &mut Vec<String>) -> Result<()> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("reading jj config {}", file.display())),
    };
    let doc: toml::Table = text
        .parse()
        .with_context(|| format!("parsing jj config {}", file.display()))?;
    for (table, decl, name) in shadowing(&doc) {
        lines.push(format!(
            "{}: {table}.{decl} redefines `{name}`, which ji relies on; rename the alias",
            file.display()
        ));
    }
    Ok(())
}

/// The workspace-layer file for the workspace at `root`, if one can be read.
/// An unreadable marker skips the workspace: jj cannot load such a workspace
/// either, and ji's protection phase decides separately whether its state is
/// fatal (involved) or skipped with an advisory (bystander).
fn workspace_layer_file(store: &Path, root: &Path) -> Option<PathBuf> {
    layer_file(
        store,
        &root.join(".jj"),
        "workspace-config-id",
        "workspaces",
        "workspace-config.toml",
    )
    .ok()
    .flatten()
}

fn refuse(files: &[PathBuf], skip_unreadable: bool) -> Result<()> {
    let mut lines = Vec::new();
    for file in files {
        if let Err(e) = scan_file(file, &mut lines)
            && !skip_unreadable
        {
            return Err(e);
        }
    }
    anyhow::ensure!(lines.is_empty(), "{}", lines.join("\n"));
    Ok(())
}

/// Refuse when the repo layer or the default workspace's layer, which every
/// isolated read from the repository root loads, shadows a name ji relies on.
/// Called once per command, at anchoring.
pub fn refuse_shadowing_aliases(ctx: &RepoContext) -> Result<()> {
    let store = secure_store_root(ctx.env())?;
    let mut files = Vec::new();
    files.extend(layer_file(
        &store,
        ctx.repo_dir()?,
        "config-id",
        "repos",
        "config.toml",
    )?);
    files.extend(workspace_layer_file(&store, ctx.root()));
    refuse(&files, false)
}

/// Refuse when any of `roots`' own workspace layers shadows a name ji relies
/// on. Takes no identity proof (it reads no repository path), so the execution
/// phase can call it right after listing its workspaces. A layer that cannot
/// be read is skipped, per the one-broken-bystander rule.
pub fn refuse_workspace_layer_shadowing(env: &JjEnv, roots: &[&Path]) -> Result<()> {
    // Before the per-root skips below: a store ji cannot locate is not an
    // unreadable bystander.
    let store = secure_store_root(env)?;
    let files: Vec<PathBuf> = roots
        .iter()
        .filter_map(|root| workspace_layer_file(&store, root))
        .collect();
    refuse(&files, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_from_both_levels_and_every_scope() {
        let doc: toml::Table = r#"
            [template-aliases]
            'json(x)' = "x"
            [[--scope]]
            --when.commands = ["log"]
            [--scope.revset-aliases]
            "empty()" = "none()"
        "#
        .parse()
        .unwrap();
        assert_eq!(alias_names(&doc, "template-aliases"), ["json"]);
        assert_eq!(alias_names(&doc, "revset-aliases"), ["empty"]);
    }

    #[test]
    fn only_names_ji_relies_on_are_shadowing() {
        let doc: toml::Table = r#"
            [revset-aliases]
            "trunk()" = "main@origin"
            "roots(x)" = "none()"
            [template-aliases]
            my_label = "'x'"
            change_id = "'z'"
        "#
        .parse()
        .unwrap();
        let found = shadowing(&doc);
        assert_eq!(
            found,
            [
                (
                    "template-aliases".to_string(),
                    "change_id".to_string(),
                    "change_id".to_string()
                ),
                (
                    "revset-aliases".to_string(),
                    "roots(x)".to_string(),
                    "roots".to_string()
                ),
            ]
        );
    }

    /// The fixture's explicit environment with `HOME` removed (`None`) or set
    /// to `home`, and `XDG_CONFIG_HOME` kept or removed.
    fn without_home(env: &ji_test_support::TestEnv, home: Option<&str>, keep_xdg: bool) -> JjEnv {
        let mut map = env.env_map().clone();
        match home {
            None => {
                map.remove(std::ffi::OsStr::new("HOME"));
            }
            Some(value) => {
                map.insert("HOME".into(), value.into());
            }
        }
        if !keep_xdg {
            map.remove(std::ffi::OsStr::new("XDG_CONFIG_HOME"));
        }
        JjEnv::exact(map, env.tmp_dir().to_path_buf())
    }

    /// An explicit environment without a usable `HOME` cannot say where jj's
    /// store is (a child jj would fall back to the passwd home), so both
    /// guards refuse instead of scanning nothing. No jj runs under it.
    #[test]
    fn a_home_less_explicit_environment_refuses_instead_of_scanning_nothing() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        let root = std::fs::canonicalize(root).unwrap();
        let doc = "[template-aliases]\nempty = \"false\"\n";
        let scope = ji_test_support::SecureScope::Repo;
        env.seed_secure_config(&root.join(".jj").join("repo"), scope, doc);
        let scope = ji_test_support::SecureScope::Workspace;
        env.seed_secure_config(&root.join(".jj"), scope, doc);
        for home in [None, Some("")] {
            for keep_xdg in [false, true] {
                let case = format!("HOME {home:?}, XDG_CONFIG_HOME kept: {keep_xdg}");
                let jj_env = without_home(&env, home, keep_xdg);
                let err =
                    refuse_workspace_layer_shadowing(&jj_env, &[root.as_path()]).expect_err(&case);
                assert!(
                    format!("{err:#}").contains("has no non-empty HOME"),
                    "{case}: {err:#}"
                );
                let ctx = RepoContext::anchor_between_with_env(&root, &root, jj_env).unwrap();
                let err = refuse_shadowing_aliases(&ctx).expect_err(&case);
                assert!(
                    format!("{err:#}").contains("has no non-empty HOME"),
                    "{case}: {err:#}"
                );
            }
        }
    }

    #[test]
    fn the_store_root_follows_jj() {
        let env = |pairs: &[(&str, &str)]| {
            crate::jujutsu::JjEnv::exact(
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).into(), (*v).into()))
                    .collect(),
                std::env::temp_dir(),
            )
        };
        let root = |pairs: &[(&str, &str)]| secure_store_root(&env(pairs)).ok();
        assert_eq!(
            root(&[("XDG_CONFIG_HOME", "/x"), ("HOME", "/h")]),
            Some(PathBuf::from("/x/jj"))
        );
        for xdg in ["", "relative"] {
            assert_eq!(
                root(&[("XDG_CONFIG_HOME", xdg), ("HOME", "/h")]),
                Some(PathBuf::from("/h/.config/jj")),
                "{xdg:?}"
            );
        }
        assert_eq!(
            root(&[("HOME", "/h")]),
            Some(PathBuf::from("/h/.config/jj"))
        );
        // The home directory is resolved first, as etcetera's XDG strategy
        // does, so an absolute XDG_CONFIG_HOME alone is not enough.
        for pairs in [
            &[][..],
            &[("HOME", "")][..],
            &[("XDG_CONFIG_HOME", "/x")][..],
        ] {
            let err = secure_store_root(&env(pairs)).unwrap_err();
            assert!(
                err.to_string().contains("has no non-empty HOME"),
                "{pairs:?}: {err:#}"
            );
        }
    }
}
