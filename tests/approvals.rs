//! End-to-end tests for the hook approval gate.
//!
//! These drive the real binary rather than the library, because the properties
//! being tested are about the command's boundary: what has happened to the
//! repository when it refuses, what the exit status is, and whether a hook ran.
//! Every run is non-interactive (no TTY on stdin), which is itself one of the
//! cases under test.

use std::path::{Path, PathBuf};
use std::process::Output;

mod common;

use common::TestRepo as BaseRepo;

/// The approvals fixture: a repository plus a private approvals store, so a
/// test never touches the developer's real one.
struct TestRepo {
    base: BaseRepo,
    store: PathBuf,
}

impl TestRepo {
    /// A jj repo with one commit, plus a private approvals store.
    fn new() -> Self {
        let base = BaseRepo::with_layout(common::LAYOUT_FLAT);
        std::fs::write(base.root().join("base.txt"), "base").unwrap();
        base.jj(&["describe", "-m", "base revision"]);
        let store = base.tmp().join("approvals").join("approvals.toml");
        Self { base, store }
    }

    fn root(&self) -> &Path {
        self.base.root()
    }

    /// Write `.config/ji.toml` with one `[pre-start]` hook.
    fn with_hook(&self, command: &str) -> &Self {
        let config_dir = self.root().join(".config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("ji.toml"),
            format!("[pre-start]\nmark = {command:?}\n"),
        )
        .unwrap();
        self
    }

    /// Run `ji` in the repository, with the private store and no TTY.
    ///
    /// `JI_APPROVALS_PATH` is a permitted per-test overlay on the hermetic
    /// recipe; everything else the binary sees comes from the fixture.
    fn ji(&self, args: &[&str]) -> Output {
        self.base
            .ji()
            .args(args)
            .env("JI_APPROVALS_PATH", &self.store)
            .env_remove("JI_DIRECTIVE_FILE")
            .output()
            .expect("run ji")
    }

    fn workspace_names(&self) -> Vec<String> {
        self.base
            .jj(&[
                "--ignore-working-copy",
                "workspace",
                "list",
                "--template",
                r#"name ++ "\n""#,
            ])
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn op_head(&self) -> String {
        self.base.jj(&[
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-n",
            "1",
            "--template",
            "id",
        ])
    }

    fn marker(&self) -> PathBuf {
        self.base.tmp().join("hook-ran")
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

#[test]
fn an_unapproved_hook_refuses_the_creation_and_touches_nothing() {
    let repo = TestRepo::new();
    let marker = repo.marker();
    repo.with_hook(&format!("touch {}", marker.display()));
    let before = repo.op_head();

    let output = repo.ji(&["new", "feat"]);

    assert!(!output.status.success(), "{}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.contains("not been approved"),
        "the refusal must say why: {err}"
    );
    assert!(
        err.contains("ji config approvals add --configured"),
        "the refusal must say how to proceed: {err}"
    );
    assert!(!marker.exists(), "the hook must not have run");
    assert_eq!(
        repo.workspace_names(),
        vec!["default".to_string()],
        "no workspace may be created"
    );
    assert_eq!(
        repo.op_head(),
        before,
        "the repository must be untouched — approval precedes every mutation"
    );
    assert!(!repo.store.exists(), "a refusal stores nothing");
}

#[test]
fn approving_the_configured_batch_lets_the_hook_run() {
    let repo = TestRepo::new();
    let marker = repo.marker();
    repo.with_hook(&format!("touch {}", marker.display()));

    let approve = repo.ji(&["config", "approvals", "add", "--configured", "--yes"]);
    assert!(approve.status.success(), "{}", stderr(&approve));

    let output = repo.ji(&["new", "feat"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(marker.exists(), "the approved hook must run");
    assert!(
        repo.workspace_names().contains(&"repo.feat".to_string()),
        "the workspace must exist: {:?}",
        repo.workspace_names()
    );
}

#[test]
fn the_cli_retains_a_same_root_forget_and_readd_from_a_failed_hook() {
    use std::os::unix::fs::MetadataExt;

    let repo = TestRepo::new();
    // The binary starts with TestEnv's exact environment; hooks inherit it,
    // including the fixture's HOME, XDG_CONFIG_HOME, JJ_CONFIG and identity.
    // Evidence lives beside the repository so it cannot move the source @.
    repo.with_hook(
        r#"set -eu
evidence="$JI_DEFAULT_WORKSPACE_PATH/../aba-evidence"
stat -f '%d:%i' "$JI_WORKSPACE_PATH" > "$evidence.inode"
jj --ignore-working-copy log --no-graph --revisions @ --template change_id > "$evidence.change"
cd "$JI_WORKSPACE_PATH"
find . -mindepth 1 -maxdepth 1 -exec rm -rf -- {} +
cd "$JI_DEFAULT_WORKSPACE_PATH"
jj --ignore-working-copy workspace forget "$JI_WORKSPACE_NAME"
jj workspace add --revision @- "$JI_WORKSPACE_PATH" --name "$JI_WORKSPACE_NAME"
printf 'replacement data\n' > "$JI_WORKSPACE_PATH/new-owner.txt"
exit 23"#,
    );
    repo.base.jj(&["describe", "--message", "base revision"]);
    let before = repo.base.jj_query(repo.root(), "@", "commit_id");
    let approve = repo.ji(&["config", "approvals", "add", "--configured", "--yes"]);
    assert!(approve.status.success(), "{}", stderr(&approve));

    let output = repo.ji(&["new", "feat"]);
    let err = stderr(&output);
    assert!(!output.status.success(), "a failed hook must fail creation");
    assert!(
        err.contains("pre-start/mark failed with exit status: 23"),
        "the hook must reach its final exit: {err}"
    );
    let dest = repo.base.tmp().join("repo.feat");
    let metadata = std::fs::metadata(&dest).expect("the replacement directory must survive");
    assert_eq!(
        format!("{}:{}", metadata.dev(), metadata.ino()),
        std::fs::read_to_string(repo.base.tmp().join("aba-evidence.inode"))
            .unwrap()
            .trim(),
        "the hook must reuse the original root inode"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("new-owner.txt")).unwrap(),
        "replacement data\n"
    );
    let registry = repo.base.jj(&[
        "--ignore-working-copy",
        "workspace",
        "list",
        "--template",
        r#"if(name == "repo.feat", name ++ "\n" ++ self.root() ++ "\n" ++ self.target().change_id())"#,
    ]);
    let fields: Vec<_> = registry.lines().collect();
    assert_eq!(
        fields.len(),
        3,
        "the replacement must remain registered: {err}"
    );
    assert_eq!(fields[0], "repo.feat");
    assert_eq!(Path::new(fields[1]), dest);
    assert_ne!(
        fields[2],
        std::fs::read_to_string(repo.base.tmp().join("aba-evidence.change"))
            .unwrap()
            .trim(),
        "the hook must replace the registration's change id"
    );
    assert!(
        err.contains(
            "registration: FAILED: could not tell whether workspace 'repo.feat' is registered:"
        ),
        "the residue report must explain why the registration was retained: {err}"
    );
    assert!(err.contains("bookmark: deleted 'feat'"), "{err}");
    assert!(err.contains(&format!("restored to {before}")), "{err}");
    assert!(
        repo.base
            .jj(&[
                "--ignore-working-copy",
                "bookmark",
                "list",
                "--template",
                "name",
            ])
            .is_empty(),
        "bookmark cleanup must still run"
    );
    assert_eq!(
        repo.base.jj_query(repo.root(), "@", "commit_id"),
        before,
        "source cleanup must still run"
    );
}

#[test]
fn editing_an_approved_hook_re_prompts() {
    let repo = TestRepo::new();
    let marker = repo.marker();
    repo.with_hook(&format!("touch {}", marker.display()));
    assert!(
        repo.ji(&["config", "approvals", "add", "--configured", "--yes"])
            .status
            .success()
    );

    // One character is enough: the key is the exact pre-expansion template.
    repo.with_hook(&format!("touch  {}", marker.display()));
    let output = repo.ji(&["new", "feat"]);

    assert!(
        !output.status.success(),
        "an edited hook must be re-approved: {}",
        stdout(&output)
    );
    assert!(!marker.exists(), "the edited hook must not have run");
}

#[test]
fn approvals_list_shows_what_is_approved_and_remove_withdraws_it() {
    let repo = TestRepo::new();
    repo.with_hook("echo hello");
    repo.ji(&["config", "approvals", "add", "--configured", "--yes"]);

    let listed = repo.ji(&["config", "approvals", "list"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let text = stdout(&listed);
    let identity = repo.root().canonicalize().unwrap();
    assert!(
        text.contains(identity.to_str().unwrap()),
        "the identity must be printed: {text}"
    );
    assert!(text.contains("echo hello"), "{text}");

    let removed = repo.ji(&["config", "approvals", "remove", identity.to_str().unwrap()]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(
        !repo.ji(&["new", "feat"]).status.success(),
        "a withdrawn approval must block the next creation"
    );
}

#[test]
fn a_repository_with_no_hooks_needs_no_approval_and_no_store() {
    let repo = TestRepo::new();

    let output = repo.ji(&["new", "feat"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        !repo.store.exists(),
        "identity resolution is lazy — a repository with no hooks never reads or writes the store"
    );
}

#[test]
fn a_malformed_store_fails_closed() {
    let repo = TestRepo::new();
    repo.with_hook("echo hello");
    std::fs::create_dir_all(repo.store.parent().unwrap()).unwrap();
    std::fs::write(&repo.store, "this is not toml {{{").unwrap();

    let output = repo.ji(&["new", "feat"]);

    assert!(!output.status.success(), "{}", stdout(&output));
    let err = stderr(&output);
    assert!(
        err.contains("approvals") && err.contains(repo.store.to_str().unwrap()),
        "the error must name the file to fix: {err}"
    );
    assert_eq!(repo.workspace_names(), vec!["default".to_string()]);
}

#[test]
fn a_group_writable_store_fails_closed() {
    use std::os::unix::fs::PermissionsExt as _;
    let repo = TestRepo::new();
    repo.with_hook("echo hello");
    assert!(
        repo.ji(&["config", "approvals", "add", "--configured", "--yes"])
            .status
            .success()
    );
    std::fs::set_permissions(&repo.store, std::fs::Permissions::from_mode(0o660)).unwrap();

    let output = repo.ji(&["new", "feat"]);

    assert!(!output.status.success(), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("chmod 600"),
        "the remediation must be named: {}",
        stderr(&output)
    );
}

#[test]
fn create_if_necessary_switching_to_an_existing_workspace_needs_no_approval() {
    let repo = TestRepo::new();
    let marker = repo.marker();
    // Create the workspace while the repository has no hooks at all…
    assert!(repo.ji(&["new", "feat"]).status.success());
    // …then add an unapproved hook and ask for the same workspace again.
    repo.with_hook(&format!("touch {}", marker.display()));

    let output = repo.ji(&["new", "feat", "--create-if-necessary"]);

    // The exit status here is about shell integration, not approval: a `cd`
    // that cannot happen because the wrapper is not installed exits non-zero on
    // the switch path. What matters is that approval never entered into it.
    let err = stderr(&output);
    assert!(
        !err.contains("not been approved"),
        "switching to an existing workspace must not require approval: {err}"
    );
    assert!(!marker.exists(), "no hook may run on the switch path");
}
