//! Binary-level integration tests for dynamic workspace completion.
//!
//! Each test invokes the real `ji` binary through one of `clap_complete`'s shell
//! protocols from an isolated temporary jj repository. This deliberately
//! asserts candidate output in addition to exit status because completion is
//! fail-soft: a lookup regression can otherwise return success with no output.

use std::process::{Command, Output, Stdio};

mod common;
use common::TestRepo;

const EXPECTED_WORKSPACES: [&str; 4] = ["alpha", "beta", "default", "gamma"];

#[derive(Clone, Copy)]
enum Shell {
    Zsh,
    Bash,
    Fish,
}

impl Shell {
    fn name(self) -> &'static str {
        match self {
            Self::Zsh => "zsh",
            Self::Bash => "bash",
            Self::Fish => "fish",
        }
    }

    fn configure(self, command: &mut Command) {
        command.env("COMPLETE", self.name());
        match self {
            Self::Zsh => {
                command
                    .env("_CLAP_COMPLETE_INDEX", "2")
                    .env("_CLAP_IFS", "\n");
            }
            Self::Bash => {
                command
                    .env("_CLAP_COMPLETE_INDEX", "2")
                    .env("_CLAP_COMPLETE_COMP_TYPE", "9")
                    .env("_CLAP_COMPLETE_SPACE", "false")
                    .env("_CLAP_IFS", "\u{b}");
            }
            Self::Fish => {}
        }
    }

    fn candidate_names(self, stdout: &str) -> Vec<&str> {
        let records: Vec<_> = match self {
            Self::Bash => stdout
                .split('\u{b}')
                .filter(|line| !line.is_empty())
                .collect(),
            Self::Zsh | Self::Fish => stdout.lines().filter(|line| !line.is_empty()).collect(),
        };

        records
            .into_iter()
            .map(|record| match self {
                Self::Zsh => {
                    let (name, help) = record.split_once(':').unwrap_or_else(|| {
                        panic!("malformed zsh completion candidate: {record:?}")
                    });
                    assert!(!help.is_empty(), "zsh candidate has no help: {record:?}");
                    name
                }
                Self::Bash => record,
                Self::Fish => {
                    let (name, help) = record.split_once('\t').unwrap_or_else(|| {
                        panic!("malformed fish completion candidate: {record:?}")
                    });
                    assert!(!help.is_empty(), "fish candidate has no help: {record:?}");
                    name
                }
            })
            .collect()
    }
}

/// The completion fixture: a repository with three linked workspaces, which is
/// what `ji switch` completion has to enumerate.
struct CompletionRepo {
    base: TestRepo,
}

impl CompletionRepo {
    fn new() -> Self {
        let base = TestRepo::with_layout(common::LAYOUT_FLAT);
        std::fs::write(base.root().join("README"), "completion fixture\n")
            .expect("write fixture file");
        base.jj(&["describe", "--message", "fixture root"]);

        for name in ["alpha", "beta", "gamma"] {
            let workspace = base.tmp().join(name);
            let workspace = workspace.to_str().expect("workspace path is valid UTF-8");
            let message = format!("{name} fixture");
            base.jj(&[
                "workspace",
                "add",
                workspace,
                "--name",
                name,
                "--revision",
                "@",
                "--message",
                &message,
            ]);
        }

        Self { base }
    }

    fn complete(&self, shell: Shell) -> Output {
        self.complete_from(None, shell)
    }

    /// `complete`, run from `cwd` when given (the fixture root otherwise).
    fn complete_from(&self, cwd: Option<&std::path::Path>, shell: Shell) -> Output {
        let mut command = self.base.ji();
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        // The recipe carries none of these, but clearing them is the property
        // under test: completion must be driven by what `shell.configure` sets,
        // not by whatever the developer's terminal left behind.
        for variable in [
            "COMPLETE",
            "_CLAP_COMPLETE_INDEX",
            "_CLAP_COMPLETE_COMP_TYPE",
            "_CLAP_COMPLETE_SPACE",
            "_CLAP_IFS",
        ] {
            command.env_remove(variable);
        }
        shell.configure(&mut command);
        command
            .args(["--", "ji", "switch", ""])
            .env_remove("JI_DIRECTIVE_FILE")
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|error| panic!("failed to run {} completion: {error}", shell.name()))
    }
}

fn assert_switch_completion(shell: Shell) {
    let repo = CompletionRepo::new();
    let output = repo.complete(shell);
    let stdout = String::from_utf8(output.stdout).expect("completion stdout is UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("completion stderr is UTF-8");
    assert!(
        output.status.success(),
        "{} completion failed:\n{stderr}",
        shell.name()
    );
    assert!(
        stderr.is_empty(),
        "{} completion stderr: {stderr}",
        shell.name()
    );

    let mut actual = shell.candidate_names(&stdout);
    actual.sort_unstable();
    assert_eq!(
        actual,
        EXPECTED_WORKSPACES,
        "{} completion output did not contain the fixture workspaces:\n{stdout}",
        shell.name()
    );
}

#[test]
fn zsh_switch_completion_lists_fixture_workspaces() {
    assert_switch_completion(Shell::Zsh);
}

#[test]
fn bash_switch_completion_lists_fixture_workspaces() {
    assert_switch_completion(Shell::Bash);
}

#[test]
fn fish_switch_completion_lists_fixture_workspaces() {
    assert_switch_completion(Shell::Fish);
}

/// `(name, help)` for each fish candidate, run from `cwd`.
fn fish_candidates_from(repo: &CompletionRepo, cwd: &std::path::Path) -> Vec<(String, String)> {
    let output = repo.complete_from(Some(cwd), Shell::Fish);
    assert!(output.status.success(), "completion failed: {output:?}");
    String::from_utf8(output.stdout)
        .expect("completion stdout is UTF-8")
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, help) = line.split_once('\t').expect("fish candidate has help");
            (name.to_string(), help.to_string())
        })
        .collect()
}

/// jj names the current workspace itself, so a workspace whose directory moved
/// after `jj workspace add` (its recorded root now missing) is still current,
/// and it is not listed as orphaned.
#[test]
fn completion_marks_a_moved_current_workspace() {
    let repo = CompletionRepo::new();
    let moved = repo.base.tmp().join("alpha-moved");
    std::fs::rename(repo.base.tmp().join("alpha"), &moved).expect("move alpha");
    let candidates = fish_candidates_from(&repo, &moved);
    let alpha = candidates
        .iter()
        .find(|(name, _)| name == "alpha")
        .unwrap_or_else(|| panic!("alpha listed: {candidates:?}"));
    assert!(alpha.1.ends_with("[*]"), "{candidates:?}");
    assert!(
        candidates
            .iter()
            .filter(|(name, _)| name != "alpha")
            .all(|(_, help)| !help.contains("[*]")),
        "{candidates:?}"
    );
}

/// Two workspaces on one commit: current is a workspace, not a commit.
#[test]
fn completion_marks_only_the_workspace_it_runs_in() {
    let repo = CompletionRepo::new();
    let beta = repo.base.tmp().join("beta");
    repo.base.jj_at(&beta, &["edit", "alpha@"]);
    let candidates = fish_candidates_from(&repo, &beta);
    let marked: Vec<&str> = candidates
        .iter()
        .filter(|(_, help)| help.ends_with("[*]"))
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(marked, ["beta"], "{candidates:?}");
}
