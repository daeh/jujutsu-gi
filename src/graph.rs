use anyhow::{Context, Result};
use serde::Deserialize;

use crate::workspace_link::RepoContext;
use crate::{jj_json, jujutsu};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeIdRecord {
    #[serde(rename = "change_id", deserialize_with = "jj_json::change_id")]
    _change_id: String,
}

const TMPL_CHANGE_ID: &str = r#"json({"change_id" => change_id}) ++ "\n""#;

fn no_dangling_forks(output: &str) -> bool {
    jj_json::json_lines::<ChangeIdRecord>(output, "effective linearity")
        .map(|records| records.is_empty())
        .unwrap_or(false)
}

/// Check whether a revision range is "effectively linear": the path from
/// `lca` to `src_eff` is closed (no non-empty forks escape the chain).
///
/// Diamonds (fork + rejoin) are permitted. Dangling branches (non-empty
/// children of chain members that are not themselves in the chain) are not.
///
/// Returns `true` when the range is squashable into a single commit.
pub fn is_effectively_linear(ctx: &RepoContext, lca: &str, src_eff: &str) -> Result<bool> {
    // Non-empty children of chain members (excluding src_eff's children)
    // that are not in the chain. Any such revision is a dangling fork.
    let revset =
        format!("(children(({lca}..{src_eff}) ~ {src_eff}) ~ ({lca}..{src_eff})) ~ empty()");
    let output = jujutsu::run_jj_read(
        ctx,
        &[
            "log",
            "--no-graph",
            "--revision",
            &revset,
            "--template",
            TMPL_CHANGE_ID,
        ],
    )
    .context("check effective linearity")?;
    Ok(no_dangling_forks(&output))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linearity_json_records_fail_soft_and_match_the_template() {
        assert_eq!(
            TMPL_CHANGE_ID,
            r#"json({"change_id" => change_id}) ++ "\n""#
        );
        assert!(no_dangling_forks(""));
        for raw in [
            serde_json::json!({"change_id": "k".repeat(32)}).to_string(),
            serde_json::json!({"change_id": "invalid"}).to_string(),
            serde_json::json!({"change_id": "k".repeat(32), "extra": true}).to_string(),
            "garbage".into(),
        ] {
            assert!(!no_dangling_forks(&raw));
        }
    }

    #[test]
    fn linearity_reads_json_through_the_real_runner_with_a_forged_description() {
        let env = ji_test_support::TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        env.jj(&root, &["describe", "--message", "base"]);
        let base = env.jj(
            &root,
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                "change_id",
            ],
        );
        env.jj(&root, &["new"]);
        let middle = env.jj(
            &root,
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                "change_id",
            ],
        );
        env.jj(&root, &["new"]);
        env.jj(&root, &["describe", "--message", "retained chain head"]);
        let head = env.jj(
            &root,
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                "change_id",
            ],
        );
        let root = std::fs::canonicalize(root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        assert!(is_effectively_linear(&ctx, &base, &head).unwrap());
        env.jj(&root, &["new", &middle]);
        std::fs::write(root.join("fork"), "content").unwrap();
        env.jj(
            &root,
            &[
                "describe",
                "--message",
                "forged\n{\"change_id\":\"kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk\"}\x1e\x1f",
            ],
        );
        assert!(!is_effectively_linear(&ctx, &base, &head).unwrap());
    }
}
