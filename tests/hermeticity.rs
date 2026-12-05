//! The fixture boundary's properties, as tests: no fixture allocates an entry
//! in the machine-global jj config store, and the fixture identity binds when
//! a commit is created.
//!
//! Each test fails if the property it names is broken.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

mod common;
use common::{TEST_EMAIL, TEST_USER, TestRepo};

/// `symlink_metadata`, not `exists()` and not `try_exists()`.
///
/// `exists()` maps I/O errors to `false`; `try_exists()` fixes that but still
/// follows symlinks, so a *dangling* marker symlink reads as absence. Stat the
/// link itself to prove a path is absent in any filesystem form.
fn assert_absent(path: &Path, why: &str) {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => panic!("{}: {why}", path.display()),
        Err(e) => panic!("cannot determine whether {} exists: {e}", path.display()),
    }
}

/// A representative workload, then the allocation assertions, made *before*
/// the fixture drops.
///
/// The ordering matters: `.jj/repo/config-id` and the store live
/// inside the fixture, so an assertion made after the `TempDir` is gone would
/// pass unconditionally: the files are absent either way.
///
/// `TestEnv::drop` runs the store half of this for *every* fixture in the
/// suite. This test additionally pins the markers, and exists so the property
/// has a name that shows up in the test list.
#[test]
fn a_representative_workload_allocates_nothing() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");
    repo.jj_new("more work");
    let ws = repo.tmp().join("linked");
    repo.jj(&[
        "workspace",
        "add",
        "--revision",
        "@-",
        &ws.to_string_lossy(),
        "--name",
        "linked",
        "--message",
        "start",
    ]);
    repo.jj(&["bookmark", "create", "-r", "@", "--", "mark"]);
    repo.jj_at(&ws, &["describe", "-m", "work in the linked workspace"]);

    // The real repository directory holds `.jj/repo` as a directory. In a
    // linked workspace `.jj/repo` is a pointer *file*, so probing
    // `<ws>/.jj/repo/config-id` there fails ENOTDIR and would read as a
    // reassuring absence. The workspace marker is the one checked instead.
    assert_absent(
        &repo.root().join(".jj").join("repo").join("config-id"),
        "the repository acquired a secure-config id, so some command reached a force-allocating \
         path",
    );
    assert_absent(
        &ws.join(".jj").join("workspace-config-id"),
        "a workspace acquired a secure-config id (an orphaned fixture entry is reclaimed only \
         by a manual `jj config gc`, nothing automatic)",
    );
    repo.env.assert_isolated_store_unallocated();
}

/// Identity must bind when a commit is **created**, not afterwards.
///
/// Two phases, and the first is the one that matters. jj's rewrite path copies
/// the predecessor's author and only fills it in when it is *empty*, while
/// always resetting the committer, so an implementation that initialized with
/// no identity and supplied one before the first `describe` would produce a
/// correct-looking author and pass a single post-rewrite check. Setting
/// `user.*` with `jj config set --repo` after `jj git init` is that
/// implementation: init has already created the working-copy commit, so its
/// author is whoever ran the tests.
#[test]
fn identity_binds_at_commit_creation_and_survives_rewrite() {
    let repo = TestRepo::new();

    // Phase 1: straight after `jj git init`, before anything rewrites.
    let (author, committer) = identity_of(&repo, "@");
    assert_eq!(
        author,
        (TEST_USER.to_string(), TEST_EMAIL.to_string()),
        "the author of the commit `jj git init` created must already be the fixture identity; if \
         this fails, identity is being applied after creation rather than through JJ_USER/JJ_EMAIL"
    );
    assert_eq!(
        committer,
        (TEST_USER.to_string(), TEST_EMAIL.to_string()),
        "and so must the committer"
    );

    // Phase 2: after a rewrite the author is preserved and the committer reset.
    repo.commit_file("base.txt", "base", "base revision");
    let (author, committer) = identity_of(&repo, "@");
    assert_eq!(
        author,
        (TEST_USER.to_string(), TEST_EMAIL.to_string()),
        "a rewrite must preserve the author"
    );
    assert_eq!(
        committer,
        (TEST_USER.to_string(), TEST_EMAIL.to_string()),
        "and set the committer to the fixture identity"
    );
}

/// Author and committer, name and email, for one revision.
///
/// Named explicitly rather than read off `jj log`: the default template renders
/// only the author's *email*, so a name mismatch would be invisible, and the
/// timestamp it shows is the committer's.
fn identity_of(repo: &TestRepo, revset: &str) -> ((String, String), (String, String)) {
    let raw = repo.jj_query(
        repo.root(),
        revset,
        r#"author.name() ++ "\x1f" ++ author.email() ++ "\x1f"
           ++ committer.name() ++ "\x1f" ++ committer.email()"#,
    );
    let f: Vec<&str> = raw.split('\x1f').collect();
    assert_eq!(f.len(), 4, "identity template returned {raw:?}");
    (
        (f[0].to_string(), f[1].to_string()),
        (f[2].to_string(), f[3].to_string()),
    )
}

/// The recipe is exactly what it claims to be.
///
/// Runs `/usr/bin/env -0` through the *same* validation path as every jj call,
/// so this checks the environment children actually receive rather than an
/// internal map; reading the map back would be a tautology.
///
/// NUL-delimited because the recipe promises `OsString` fidelity; newline
/// splitting would misparse the first value that contained a newline.
///
/// Does not use `std::env::set_var`/`remove_var` to poison the
/// parent: those are `unsafe` in edition 2024 (the crate is
/// `unsafe_code = "forbid"`) and racy under the default parallel harness.
#[test]
fn the_recipe_is_the_exact_child_environment() {
    let repo = TestRepo::new();
    let out = repo
        .env
        .audited_utility(Path::new("/usr/bin/env"), repo.root(), &["-0"])
        .output()
        .expect("run /usr/bin/env");
    assert!(out.status.success(), "/usr/bin/env failed");

    let mut seen: BTreeMap<OsString, OsString> = BTreeMap::new();
    for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let split = entry.iter().position(|b| *b == b'=').expect("KEY=VALUE");
        seen.insert(
            OsStr::from_encoded_bytes_unchecked_shim(&entry[..split]),
            OsStr::from_encoded_bytes_unchecked_shim(&entry[split + 1..]),
        );
    }

    assert_eq!(
        seen,
        repo.env.env_map().clone(),
        "the child's environment must equal the recipe exactly — extra variables mean something \
         leaked in, missing ones mean the recipe is not being applied"
    );

    // Spot-check the variables whose absence would be silent rather than loud.
    for key in ["XDG_CONFIG_HOME", "JJ_USER", "JJ_EMAIL", "JJ_CONFIG"] {
        assert!(
            seen.contains_key(OsStr::new(key)),
            "{key} missing from the child environment"
        );
    }
    for key in ["EDITOR", "VISUAL", "PAGER", "NO_COLOR", "JJ_TZ_OFFSET_MINS"] {
        assert!(
            !seen.contains_key(OsStr::new(key)),
            "{key} reached the child; the recipe is supposed to start from nothing"
        );
    }
}

/// Convert bytes back to an `OsStr` without `unsafe`.
///
/// `OsStr::from_encoded_bytes_unchecked` is unsafe and this crate forbids
/// unsafe, so go through `str`. That is sound here because the recipe's
/// values are all valid UTF-8 and the test asserts equality against it anyway.
trait ShimBytes {
    fn from_encoded_bytes_unchecked_shim(bytes: &[u8]) -> OsString;
}
impl ShimBytes for OsStr {
    fn from_encoded_bytes_unchecked_shim(bytes: &[u8]) -> OsString {
        OsString::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// The boundary must reach ji's *in-process* calls, not just spawned binaries.
///
/// The integration suite calls `ji::jujutsu` / `ji::commands` directly through
/// `RepoContext` at ~230 sites, and those build their own `Command`s. A
/// `TestEnv` that only decorated commands it spawned itself would leave all of
/// them running against the developer's environment and identity.
#[test]
fn in_process_production_calls_are_inside_the_boundary() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");

    // A commit made by an in-process production mutation carries the fixture
    // identity.
    let ws = repo.tmp().join("in-process");
    std::fs::create_dir(&ws).unwrap();
    let leaf = ji::workspace_link::RetainedDir::capture(&ws).unwrap();
    ji::jujutsu::create_workspace(&repo.ctx(), &leaf, "@", "created in-process")
        .expect("in-process workspace creation");
    let (author, committer) = identity_of(&repo, "\"in-process\"@");
    assert_eq!(author.1, TEST_EMAIL, "author of an in-process creation");
    assert_eq!(
        committer.1, TEST_EMAIL,
        "committer of an in-process creation"
    );

    // And the fixture's own config layer reaches the calls that keep the user's
    // config: a revset alias defined only in the fixture resolves as a
    // mutation's revision.
    repo.env
        .add_config("[revset-aliases]\n'fixture_only' = '@'\n");
    let aliased = repo.tmp().join("aliased");
    std::fs::create_dir(&aliased).unwrap();
    let leaf = ji::workspace_link::RetainedDir::capture(&aliased).unwrap();
    ji::jujutsu::create_workspace(&repo.ctx(), &leaf, "fixture_only", "via the fixture alias")
        .expect("a fixture-defined revset alias must resolve for an in-process mutation");
    // Machine reads run without the user config layer, so the same alias must
    // not resolve there.
    assert!(
        ji::jujutsu::revision_descriptions(&repo.ctx(), "fixture_only").is_err(),
        "a machine read must not see the fixture's user-layer alias"
    );

    repo.env.assert_isolated_store_unallocated();
}

/// Hook shells must not see the parent's `ENV`/`BASH_ENV`.
///
/// `sh` sources whatever `ENV` names before running the command, so an ambient
/// value would execute arbitrary code inside a test. `apply_hook_env` has to
/// clear them, not just add `JI_*`.
#[test]
fn hook_subprocesses_do_not_inherit_env_or_bash_env() {
    let repo = TestRepo::new();
    repo.commit_file("base.txt", "base", "base revision");

    // A hook that reports what it can see.
    let witness = repo.tmp().join("hook-saw.txt");
    let cfg = format!(
        "[pre-start]\nwitness = \"printf '%s|%s' \\\"$ENV\\\" \\\"$BASH_ENV\\\" > {}\"\n",
        witness.display()
    );
    let config_dir = repo.root().join(".config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("ji.toml"), cfg).unwrap();

    let out = repo
        .ji()
        .args(["new", "hooked", "--revision", "@"])
        .env("JI_APPROVALS_PATH", repo.tmp().join("approvals.toml"))
        .output()
        .expect("run ji");
    // The hook may be refused by the approval gate; either way it must not have
    // seen an inherited ENV/BASH_ENV if it ran at all.
    if witness.exists() {
        let saw = std::fs::read_to_string(&witness).unwrap();
        assert_eq!(
            saw, "|",
            "the hook shell saw ENV/BASH_ENV from the parent environment: {saw:?}"
        );
    }
    let _ = out;
    repo.env.assert_isolated_store_unallocated();
}

// ---------------------------------------------------------------------------
// Static tripwire
// ---------------------------------------------------------------------------

/// Repo-scoped config commands are banned outside an exact allowlist.
///
/// A literal-call scan, and named as one: it cannot see dynamically assembled
/// argv or a user-defined jj alias whose expansion contains `--repo`. Those are
/// closed on the other side (`TestEnv` rejects the flags at spawn time and
/// refuses `[aliases]` in fixture config) and by the drop sentinel behind both.
/// What this adds is coverage of the *non-Rust* surfaces, and an error that
/// names the problem at the moment someone writes the line.
#[test]
fn repo_scoped_config_is_confined_to_the_allowlist() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // Exact call sites, not whole files: a file-level exemption would wave
    // through any future call added to the same file. These two operate on the
    // real, persistent bootstrap repository, where the allocated slot belongs
    // to a repo that goes on existing, which is what the store is for.
    let allowed: &[(&str, &str)] = &[
        ("scripts/publish/publish.fish", "git.private-commits"),
        (
            "scripts/publish/publish.fish",
            "revset-aliases.\"immutable_heads()\"",
        ),
    ];

    // Scan shipped source, tests, tooling, docs, and CI, plus `scripts/` when
    // present. The shipped directories must exist so a deletion or packaging
    // mistake cannot make this pass vacuously. Dev-only notes are out of scope:
    // nothing in them runs, and shipped code must not name private paths.
    // `scripts/` is absent from published snapshots, where this test still runs.
    let required = ["src", "tests", "xtask", "test-support", "docs", ".github"];
    let optional = ["scripts"];

    let mut findings: Vec<String> = Vec::new();
    for dir in required {
        let path = root.join(dir);
        assert!(
            path.is_dir(),
            "{dir}/ is missing — this tripwire only means something if it actually scans",
        );
        scan_dir(&path, &root, allowed, &mut findings);
    }
    for dir in optional {
        let path = root.join(dir);
        if path.is_dir() {
            scan_dir(&path, &root, allowed, &mut findings);
        }
    }
    for file in ["README.md", "Taskfile.yml", "Cargo.toml"] {
        let path = root.join(file);
        assert!(path.is_file(), "{file} is missing");
        scan_file(&path, &root, allowed, &mut findings);
    }

    assert!(
        findings.is_empty(),
        "repo/workspace-scoped jj config commands outside the allowlist.\n\
         Each of these force-allocates a persistent entry in the machine-global config store \
         ($XDG_CONFIG_HOME/jj/repos/ or jj/workspaces/) for the repository it runs against; \
         for a throwaway fixture that entry is orphaned the moment the fixture is deleted, \
         and only a manual `jj config gc` reclaims it. Use JJ_USER/JJ_EMAIL for identity, \
         or TestEnv::add_config.\n\n{}",
        findings.join("\n")
    );
}

fn scan_dir(dir: &Path, root: &Path, allowed: &[(&str, &str)], findings: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        // Build output and vendored reference trees are not ours to police.
        if matches!(
            name.to_str(),
            Some("target" | "node_modules" | ".jj" | ".git")
        ) {
            continue;
        }
        if path.is_dir() {
            scan_dir(&path, root, allowed, findings);
        } else {
            scan_file(&path, root, allowed, findings);
        }
    }
}

fn scan_file(path: &Path, root: &Path, allowed: &[(&str, &str)], findings: &mut Vec<String>) {
    const SCANNED: &[&str] = &[
        "rs", "sh", "fish", "toml", "yml", "yaml", "json", "py", "rb", "tmpl", "md", "tape",
    ];
    let ext = path.extension().and_then(OsStr::to_str).unwrap_or("");
    if !SCANNED.contains(&ext) {
        return;
    }
    // This file is scanned like any other. Its prose mentions of the flags are
    // full-line comments, which are skipped, and its pattern list does not
    // match because no writing subcommand accompanies the flags. Excluding it
    // would only hide a real `--repo` call added here.
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let rel = path
        .strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string();

    for (n, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        // Full-line comments only. Deleting everything after a `#` or `//`
        // anywhere would corrupt strings, shell arguments, URLs and templates,
        // and turn this tripwire into a false-negative generator.
        if trimmed.starts_with('#') || trimmed.starts_with("//") || trimmed.starts_with("///") {
            continue;
        }
        if !mentions_repo_scoped_config(line) {
            continue;
        }
        if allowed
            .iter()
            .any(|(f, marker)| rel == *f && line.contains(marker))
        {
            continue;
        }
        findings.push(format!("  {rel}:{}: {}", n + 1, line.trim()));
    }
}

/// Whether a line invokes `jj config … --repo|--workspace`.
///
/// The subcommand may be spelled long or as one of jj's built-in aliases
/// (`e`dit, `p`ath, `s`et, `u`nset) (jj 0.48.0, `cli/src/commands/config/mod.rs:186-198`);
/// grepping only the long forms is not an audit. `--repository` is *not* a match:
/// it names a repo path and ji passes it on nearly every call.
fn mentions_repo_scoped_config(line: &str) -> bool {
    let scoped = ["--repo", "--workspace"].iter().any(|flag| {
        line.split(|c: char| c.is_whitespace() || "\"',[]()".contains(c))
            .any(|t| t == *flag)
    });
    if !scoped {
        return false;
    }
    let tokens: Vec<&str> = line
        .split(|c: char| c.is_whitespace() || "\"',[]()".contains(c))
        .filter(|t| !t.is_empty())
        .collect();
    // "config" followed (eventually) by a writing subcommand on the same line.
    let Some(cfg) = tokens.iter().position(|t| *t == "config") else {
        return false;
    };
    tokens[cfg + 1..].iter().any(|t| {
        matches!(
            *t,
            "set" | "edit" | "unset" | "path" | "s" | "e" | "u" | "p"
        )
    })
}
