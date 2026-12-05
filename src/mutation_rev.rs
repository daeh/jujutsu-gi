//! Exact operands for jj mutations.
//!
//! Mutations run under the user's full config (identity, signing,
//! `immutable_heads()`), so the user's revset aliases apply to their revset
//! arguments. A [`MutationRev`] is therefore function-free: a full change id,
//! a full commit id, or a workspace head symbol `"<name>"@`, none of which a
//! revset alias can redefine. A computed revset (`roots(…)`) is resolved to
//! change ids first by [`resolve_changes`], an isolated read.
//!
//! What remains is symbol lookup: jj resolves a bare id after tags and
//! bookmarks, so a ref *named* like an id would capture it.
//! [`refuse_id_shaped_refs`] refuses an operation while such a ref exists.
//! Residual: a user revset alias named exactly like a full id.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashSet;

use crate::jj_json;
use crate::jujutsu;
use crate::workspace_link::RepoContext;

/// One exact operand. Which kind a call site uses is its own decision: a
/// change id follows rewrites (a live mutation snapshots first, which rewrites
/// `@`), a commit id does not.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MutationRev(String);

impl MutationRev {
    /// A full change id: 32 characters of `k`–`z`.
    pub fn change(id: &str) -> Result<Self> {
        anyhow::ensure!(jujutsu::is_change_id(id), "not a full change id: {id:?}");
        Ok(Self(id.to_owned()))
    }

    /// A full commit id: 40 or 64 lowercase hex digits.
    pub fn commit(id: &str) -> Result<Self> {
        jujutsu::parse_preserved_commit_id(id)
            .with_context(|| format!("not a full commit id: {id:?}"))?;
        Ok(Self(id.to_owned()))
    }

    /// A workspace's working-copy commit, `"<name>"@`.
    pub fn workspace_head(name: &str) -> Self {
        Self(format!(r#""{}"@"#, jujutsu::escape_revset_string(name)))
    }

    /// The revset text to pass to jj.
    pub fn as_arg(&self) -> &str {
        &self.0
    }
}

/// `revs` as one revset, `a | b | …`. The union operator is not aliasable.
pub fn union(revs: &[MutationRev]) -> String {
    revs.iter()
        .map(MutationRev::as_arg)
        .collect::<Vec<_>>()
        .join(" | ")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolvedRecord {
    #[serde(deserialize_with = "jj_json::change_id")]
    change_id: String,
    divergent: bool,
}

const TMPL_RESOLVED: &str =
    r#"json({"change_id" => self.change_id(), "divergent" => self.divergent()}) ++ "\n""#;

/// The change ids of the revisions `revset` selects, newest first, by an
/// isolated read. A divergent change id among them is an error: a bare id
/// would not resolve, and choosing one of its commits is a guess.
pub fn resolve_changes(ctx: &RepoContext, revset: &str) -> Result<Vec<MutationRev>> {
    let out = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            revset,
            "--template",
            TMPL_RESOLVED,
        ],
    )?;
    // No context of its own: callers attribute a failure to their step.
    let mut seen = HashSet::new();
    let mut revs = Vec::new();
    for record in jj_json::json_lines::<ResolvedRecord>(&out, "resolved revisions")? {
        anyhow::ensure!(
            !record.divergent && seen.insert(record.change_id.clone()),
            "change {} is divergent; resolve the divergence before running this operation",
            record.change_id
        );
        revs.push(MutationRev::change(&record.change_id)?);
    }
    Ok(revs)
}

/// Every name a bare full change or commit id could be captured by.
const TMPL_REF_NAMES: &str = r#"json({"bookmarks" => self.local_bookmarks().map(|b| b.name()), "tags" => self.tags().map(|t| t.name())}) ++ "\n""#;

const ID_SHAPED: &str = r#"regex:"^([k-z]{32}|[0-9a-f]{40}|[0-9a-f]{64})$""#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefNamesRecord {
    bookmarks: Vec<String>,
    tags: Vec<String>,
}

/// Refuse while any local bookmark or tag is named like a full id, which
/// would capture a [`MutationRev`] (jj resolves tags, then bookmarks, then ids).
pub fn refuse_id_shaped_refs(ctx: &RepoContext) -> Result<()> {
    let revset = format!("bookmarks({ID_SHAPED}) | tags({ID_SHAPED})");
    let out = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &revset,
            "--template",
            TMPL_REF_NAMES,
        ],
    )
    .context("checking for refs named like revision ids")?;
    let mut names: Vec<String> = Vec::new();
    for record in jj_json::json_lines::<RefNamesRecord>(&out, "id-shaped refs")? {
        names.extend(
            record
                .bookmarks
                .into_iter()
                .chain(record.tags)
                .filter(|name| {
                    jujutsu::is_change_id(name) || jujutsu::parse_preserved_commit_id(name).is_ok()
                }),
        );
    }
    anyhow::ensure!(
        names.is_empty(),
        "refusing to mutate while a bookmark or tag is named like a revision id ({}); \
         rename it, since jj would resolve that id to the ref instead",
        names.join(", ")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jujutsu::JjEnv;

    /// The two templates and the records they decode into, pinned together
    /// (the template census in `jujutsu.rs` counts this file's argv sites).
    #[test]
    fn mutation_rev_templates_match_their_records() {
        assert_eq!(
            TMPL_RESOLVED,
            r#"json({"change_id" => self.change_id(), "divergent" => self.divergent()}) ++ "\n""#
        );
        assert_eq!(
            TMPL_REF_NAMES,
            r#"json({"bookmarks" => self.local_bookmarks().map(|b| b.name()), "tags" => self.tags().map(|t| t.name())}) ++ "\n""#
        );
        let id = "k".repeat(32);
        let ok = serde_json::json!({"change_id": id, "divergent": false}).to_string();
        assert!(jj_json::json_line::<ResolvedRecord>(&ok, "t").is_ok());
        let extra = serde_json::json!({"change_id": id, "divergent": false, "x": 1}).to_string();
        assert!(jj_json::json_line::<ResolvedRecord>(&extra, "t").is_err());
        let refs = serde_json::json!({"bookmarks": ["a"], "tags": []}).to_string();
        assert!(jj_json::json_line::<RefNamesRecord>(&refs, "t").is_ok());
    }

    #[test]
    fn mutation_revs_reject_anything_but_exact_operands() {
        assert!(MutationRev::change(&"k".repeat(32)).is_ok());
        for bad in [
            "roots(x)".to_string(),
            "kkk".to_string(),
            "a".repeat(40),
            "main".to_string(),
            String::new(),
            "K".repeat(32),
        ] {
            assert!(MutationRev::change(&bad).is_err(), "{bad}");
        }
        assert!(MutationRev::commit(&"a".repeat(40)).is_ok());
        assert!(MutationRev::commit(&"a".repeat(64)).is_ok());
        for bad in [
            "A".repeat(40),
            "a".repeat(39),
            "g".repeat(40),
            "k".repeat(32),
        ] {
            assert!(MutationRev::commit(&bad).is_err(), "{bad}");
        }
        assert_eq!(MutationRev::workspace_head("a b").as_arg(), r#""a b"@"#);
        assert_eq!(MutationRev::workspace_head("q\"x").as_arg(), r#""q\"x"@"#);
    }

    /// A divergent change id among the results is refused, never resolved to
    /// one of its commits.
    #[test]
    fn a_divergent_operand_is_refused_not_chosen() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        let id = env
            .jj(
                &root,
                &[
                    "log",
                    "--no-graph",
                    "--revision",
                    "@",
                    "--template",
                    "change_id",
                ],
            )
            .trim()
            .to_string();
        let before = env
            .jj(
                &root,
                &[
                    "op",
                    "log",
                    "--no-graph",
                    "--limit",
                    "1",
                    "--template",
                    "id",
                ],
            )
            .trim()
            .to_string();
        env.jj(&root, &["describe", &id, "--message", "one"]);
        env.jj(
            &root,
            &[
                &format!("--at-operation={before}"),
                "describe",
                &id,
                "--message",
                "two",
            ],
        );
        let root = std::fs::canonicalize(&root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let err = resolve_changes(&ctx, &format!("change_id({id})"))
            .expect_err("a divergent change id must be refused");
        assert!(format!("{err:#}").contains("divergent"), "{err:#}");
    }
}
