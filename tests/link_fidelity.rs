//! macOS alias / xattr / link fidelity across ji workspace operations.
//!
//! These tests pin the fidelity contract: Finder aliases (regular files
//! whose data fork is bookmark data plus a `com.apple.FinderInfo` xattr
//! carrying the kIsAlias flag), symlinks, and hard-linked file content
//! survive `ji` create/close/transfer, and ji warns where fidelity cannot
//! be preserved. A passing run confirms correct behavior; corruption fails
//! the suite. Hard-link *identity* is unrepresentable in jj's git object
//! model, so those tests assert content preservation plus ji's
//! "hard link broken" warning, never inode identity.
//!
//! Requirements (same as the other jj-backed suites): `jj` and `git` on
//! PATH, macOS, and an xattr-capable `TMPDIR` (APFS — the default on
//! macOS).
//!
//! Synthetic aliases are used throughout: bookmark-magic content plus a
//! programmatically set FinderInfo xattr. Corruption is xattr loss, so
//! nothing here needs Finder or resolvable bookmark data.

use std::path::Path;
use std::process::Command;

use ji::commands;
use ji::commands::types::{BookmarkAction, CloseMethod, CloseTransferResult, TransferMethod};
use ji::config::Config;
use ji::finder_xattrs::{
    BOOKMARK_MAGIC, FINDER_INFO_XATTR, RESOURCE_FORK_XATTR, finder_info_marks_alias, get_xattr,
};

mod common;
use common::TestRepo;

// ---------------------------------------------------------------------------
// Alias fixtures
// ---------------------------------------------------------------------------

fn alias_finder_info() -> [u8; 32] {
    let mut info = [0u8; 32];
    info[..8].copy_from_slice(b"alisMACS");
    info[8] = 0x80; // kIsAlias, big-endian finderFlags bit 15
    info
}

fn bookmark_content(payload: &[u8]) -> Vec<u8> {
    let mut content = BOOKMARK_MAGIC.to_vec();
    content.extend_from_slice(payload);
    content
}

/// Write a synthetic Finder alias: bookmark-magic data fork + alias-flagged
/// FinderInfo xattr. No Finder involvement needed.
fn write_synthetic_alias(path: &Path, payload: &[u8]) {
    std::fs::write(path, bookmark_content(payload)).unwrap();
    ji::finder_xattrs::set_xattr(path, FINDER_INFO_XATTR, &alias_finder_info()).unwrap();
}

fn strip_finder_info(path: &Path) {
    let output = Command::new("/usr/bin/xattr")
        .args(["-d", FINDER_INFO_XATTR])
        .arg(path)
        .output()
        .expect("run /usr/bin/xattr -d");
    assert!(
        output.status.success(),
        "xattr -d failed on {}",
        path.display()
    );
}

/// Independent oracle for the FinderInfo xattr: `/usr/bin/xattr -px` hex
/// output, whitespace-normalized. `None` when the attribute is absent.
fn xattr_cli_hex(path: &Path) -> Option<String> {
    let output = Command::new("/usr/bin/xattr")
        .args(["-px", FINDER_INFO_XATTR])
        .arg(path)
        .output()
        .expect("run /usr/bin/xattr -px");
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    })
}

#[track_caller]
fn assert_alias_flag(path: &Path) {
    let info = get_xattr(path, FINDER_INFO_XATTR)
        .unwrap()
        .unwrap_or_else(|| {
            panic!(
                "{} has no FinderInfo xattr (alias corrupted)",
                path.display()
            )
        });
    assert!(
        finder_info_marks_alias(&info),
        "{} FinderInfo lacks the kIsAlias flag: {info:02x?}",
        path.display()
    );
    // Cross-check through the system CLI so the assertion doesn't depend
    // solely on the same crate the implementation uses.
    let hex = xattr_cli_hex(path).expect("xattr CLI must see the FinderInfo attribute");
    assert!(
        hex.starts_with("61 6C 69 73 4D 41 43 53 80"),
        "unexpected FinderInfo via xattr CLI: {hex}"
    );
}

#[track_caller]
fn assert_no_alias_flag(path: &Path) {
    let info = get_xattr(path, FINDER_INFO_XATTR).unwrap();
    assert!(
        info.is_none(),
        "{} unexpectedly carries FinderInfo: {info:02x?}",
        path.display()
    );
}

// ---------------------------------------------------------------------------
// ji operation helpers (library-level, the same entry points the CLI uses)
// ---------------------------------------------------------------------------

fn ji_create(repo: &TestRepo, config: &Config, name: &str) -> commands::types::CreateResult {
    ji_create_at(repo, config, name, "@")
}

/// The plan an approved repository hands to creation.
///
/// Built through the real gate — approve every configured template, then let
/// `gate` prove the batch — so the tests exercise the same construction path
/// production does. Leaked because `CreateParams` borrows it and the helpers
/// below build params inline; a few bytes per test process is not worth
/// threading an owner through every call site.
fn approved_plan(config: &Config) -> &'static ji::approvals::ApprovedHookPlan {
    use ji::approvals::{Approvals, Gate, configured_hooks, gate};
    let mut store = Approvals::default();
    store.approve(
        "test-identity",
        configured_hooks(config).into_iter().map(|c| c.template),
    );
    let plan = match gate(config, "test-identity", &store) {
        Gate::Approved(plan) => plan,
        Gate::NeedsApproval { .. } => unreachable!("everything configured was just approved"),
    };
    Box::leak(Box::new(plan))
}

fn ji_create_at(
    repo: &TestRepo,
    config: &Config,
    name: &str,
    revision: &str,
) -> commands::types::CreateResult {
    let ws_path = repo.tmp().join(name);
    let msg = format!("{name} start");
    let ctx = repo.ctx();
    commands::create::create(&commands::create::CreateParams {
        ctx: &ctx,
        config,
        repo_name: "repo",
        bookmark: name,
        revision,
        entry_ws_root: repo.root(),
        source_ws_root: repo.root(),
        ws_path: &ws_path,
        msg: &msg,
        hooks: approved_plan(config),
        quiet: false,
        source_expect: None,
        contained_in: None,
    })
    .expect("ji create")
}

fn merge_close(repo: &TestRepo, ws_name: &str, ws_path: &Path) -> CloseTransferResult {
    let ctx = repo.ctx();
    let params = commands::close::CloseParams {
        ctx: &ctx,
        source_name: ws_name,
        source_path: ws_path,
        target_name: "default",
        target_path: repo.root(),
        target_change_id: "",
        method: CloseMethod::Merge,
        delete_files: false,
        bookmark_action: BookmarkAction::NoAction,
        bookmarks: Vec::new(),
        revisions: &[],
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: true,
    };
    commands::close::close(&params).expect("merge-close")
}

fn transfer_ff_to(repo: &TestRepo, ws_name: &str, ws_path: &Path) -> CloseTransferResult {
    let ctx = repo.ctx();
    let params = commands::transfer::TransferParams {
        ctx: &ctx,
        source_name: "default",
        source_path: repo.root(),
        target_name: ws_name,
        target_path: ws_path,
        method: TransferMethod::FastForwardTarget,
        workspace_path_template: "",
        repo_name: "repo",
        author: None,
        preserve_finder_xattrs: true,
    };
    commands::transfer::transfer(&params).expect("transfer fast-forward-target")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Regression guard: symlinks are tracked as git mode 120000 and must
/// round-trip through workspace creation as symlinks.
#[test]
fn symlink_survives_workspace_create() {
    let repo = TestRepo::new();
    std::fs::write(repo.root().join("target.txt"), "the target").unwrap();
    std::os::unix::fs::symlink("target.txt", repo.root().join("link-sym")).unwrap();
    repo.jj_at(repo.root(), &["describe", "-m", "with symlink"]);

    let result = ji_create(&repo, &Config::default(), "feat");

    let ws_link = result.workspace_path.join("link-sym");
    let meta = std::fs::symlink_metadata(&ws_link).expect("symlink must materialize");
    assert!(
        meta.file_type().is_symlink(),
        "link-sym must still be a symlink"
    );
    assert_eq!(
        std::fs::read_link(&ws_link).unwrap(),
        std::path::PathBuf::from("target.txt")
    );
}

/// A Finder alias in the source workspace keeps its data fork AND its
/// FinderInfo xattr in the newly created workspace.
#[test]
fn alias_finder_info_survives_workspace_create() {
    assert!(
        Config::default().preserve_finder_xattrs,
        "preserve-finder-xattrs must default to on"
    );
    let repo = TestRepo::new();
    write_synthetic_alias(&repo.root().join("link.alias"), b"points-somewhere");
    repo.jj_at(repo.root(), &["describe", "-m", "with alias"]);

    let result = ji_create(&repo, &Config::default(), "feat");

    let ws_alias = result.workspace_path.join("link.alias");
    assert_eq!(
        std::fs::read(&ws_alias).unwrap(),
        bookmark_content(b"points-somewhere"),
        "alias data fork must be preserved byte-for-byte"
    );
    assert_alias_flag(&ws_alias);
}

/// An alias retargeted in the workspace (data fork rewritten) merges back
/// into the target with the new data fork and an intact alias flag — even
/// when the workspace copy itself lost its xattr along the way.
#[test]
fn retargeted_alias_survives_merge_close() {
    let repo = TestRepo::new();
    let default_alias = repo.root().join("link.alias");
    write_synthetic_alias(&default_alias, b"old-target");
    repo.jj_at(repo.root(), &["describe", "-m", "with alias"]);

    let result = ji_create(&repo, &Config::default(), "feat");
    let ws_alias = result.workspace_path.join("link.alias");

    // Retarget in the workspace; strip the workspace copy's xattr to force
    // the content-independent flag-restore rule (no exact-content candidate).
    std::fs::write(&ws_alias, bookmark_content(b"new-target")).unwrap();
    strip_finder_info(&ws_alias);
    repo.jj_at(
        &result.workspace_path,
        &["describe", "-m", "retarget alias"],
    );

    merge_close(&repo, "feat", &result.workspace_path);

    assert_eq!(
        std::fs::read(&default_alias).unwrap(),
        bookmark_content(b"new-target"),
        "merge-close must land the retargeted data fork in the target"
    );
    assert_alias_flag(&default_alias);
}

/// A brand-new alias created in the workspace arrives in the target with
/// its alias flag (cross-workspace exact-content restore).
#[test]
fn new_alias_created_in_workspace_reaches_target_on_close() {
    let repo = TestRepo::new();
    std::fs::write(repo.root().join("base.txt"), "base").unwrap();
    repo.jj_at(repo.root(), &["describe", "-m", "base"]);

    let result = ji_create(&repo, &Config::default(), "feat");
    write_synthetic_alias(&result.workspace_path.join("fresh.alias"), b"born-in-ws");
    repo.jj_at(&result.workspace_path, &["describe", "-m", "add alias"]);

    merge_close(&repo, "feat", &result.workspace_path);

    let default_alias = repo.root().join("fresh.alias");
    assert_eq!(
        std::fs::read(&default_alias).unwrap(),
        bookmark_content(b"born-in-ws")
    );
    assert_alias_flag(&default_alias);
}

/// An alias retargeted in default@ AFTER the workspace was created reaches
/// the workspace with data fork and alias flag intact on transfer.
#[test]
fn alias_changed_in_default_survives_transfer_to_workspace() {
    let repo = TestRepo::new();
    let default_alias = repo.root().join("link.alias");
    write_synthetic_alias(&default_alias, b"old-target");
    repo.jj_at(repo.root(), &["describe", "-m", "with alias"]);

    let result = ji_create(&repo, &Config::default(), "feat");

    // Retarget in default@ after workspace creation (in-place write keeps
    // default's own xattr; jj sees only the content change).
    std::fs::write(&default_alias, bookmark_content(b"new-target")).unwrap();
    repo.jj_at(repo.root(), &["describe", "-m", "retarget in default"]);

    transfer_ff_to(&repo, "feat", &result.workspace_path);

    let ws_alias = result.workspace_path.join("link.alias");
    assert_eq!(
        std::fs::read(&ws_alias).unwrap(),
        bookmark_content(b"new-target"),
        "transfer must land the retargeted data fork in the workspace"
    );
    assert_alias_flag(&ws_alias);
}

/// Negative guard: a plain file that REPLACES an alias (fresh file, no
/// bookmark magic) must not come out of a merge-close carrying the alias
/// flag — the restore rules must never over-apply.
#[test]
fn plain_file_replacing_alias_does_not_gain_alias_flag() {
    let repo = TestRepo::new();
    let default_alias = repo.root().join("link.alias");
    write_synthetic_alias(&default_alias, b"old-target");
    repo.jj_at(repo.root(), &["describe", "-m", "with alias"]);

    let result = ji_create(&repo, &Config::default(), "feat");
    let ws_file = result.workspace_path.join("link.alias");
    // Replace, don't retarget: remove + recreate gives a fresh inode with no
    // inherited xattr, matching how a user would author a plain replacement.
    std::fs::remove_file(&ws_file).unwrap();
    std::fs::write(&ws_file, "plain text now").unwrap();
    repo.jj_at(
        &result.workspace_path,
        &["describe", "-m", "replace alias with text"],
    );

    merge_close(&repo, "feat", &result.workspace_path);

    assert_eq!(std::fs::read(&default_alias).unwrap(), b"plain text now");
    assert_no_alias_flag(&default_alias);
}

/// Hard-link CONTENT survives workspace creation. Link identity (shared
/// inode) is unrepresentable in jj's git object model and is deliberately
/// not asserted — ji's contract for identity is the warning, tested below.
#[test]
fn hard_link_content_survives_create() {
    let repo = TestRepo::new();
    std::fs::write(repo.root().join("a.sh"), "#!/bin/sh\necho linked\n").unwrap();
    std::fs::hard_link(repo.root().join("a.sh"), repo.root().join("b.sh")).unwrap();
    repo.jj_at(repo.root(), &["describe", "-m", "with hard link"]);

    let result = ji_create(&repo, &Config::default(), "feat");

    for name in ["a.sh", "b.sh"] {
        assert_eq!(
            std::fs::read_to_string(result.workspace_path.join(name)).unwrap(),
            "#!/bin/sh\necho linked\n",
            "{name} content must be preserved"
        );
    }
}

/// Creating a workspace from a source containing hard-linked tracked files
/// warns that the links were broken (materialized as independent files).
#[test]
fn broken_hard_link_warns_on_create() {
    let repo = TestRepo::new();
    std::fs::write(repo.root().join("a.sh"), "#!/bin/sh\necho linked\n").unwrap();
    std::fs::hard_link(repo.root().join("a.sh"), repo.root().join("b.sh")).unwrap();
    repo.jj_at(repo.root(), &["describe", "-m", "with hard link"]);

    let result = ji_create(&repo, &Config::default(), "feat");

    // One warning for the pair, naming each file on its own line.
    assert_eq!(
        warnings_starting(&result, "hard link broken:"),
        [
            "hard link broken: 2 files in feat are now independent files (jj cannot represent hard \
          links):\n  a.sh\n  b.sh"
        ],
        "got: {:?}",
        result.warnings
    );
}

/// The warnings of `result` that start with `prefix`, in order.
fn warnings_starting(result: &commands::types::CreateResult, prefix: &str) -> Vec<String> {
    result
        .warnings
        .iter()
        .filter(|w| w.starts_with(prefix))
        .cloned()
        .collect()
}

/// What ji reports when the source's copy of `link.alias` had already lost its
/// alias flag before `ji new` ran. Without the TUI's expectation, creation
/// names the source workspace by its role, as its other source warnings do.
const STRIPPED_LINK_ALIAS: &str = "finder alias: feat:link.alias has bookmark data but no alias \
                                   flag; the copy in source was already stripped, so there was \
                                   none to restore (see docs/xattrs.md)";

/// The source's copy of an alias had already lost its flag, to some earlier jj
/// rewrite. Creation cannot restore a flag the source does not have, and the
/// warning says that copy was already stripped rather than calling the flag
/// lost by this operation.
#[test]
fn alias_already_stripped_in_source_warns_on_create() {
    let repo = TestRepo::new();
    let alias = repo.root().join("link.alias");
    std::fs::write(&alias, bookmark_content(b"points-somewhere")).unwrap();
    repo.jj_at(repo.root(), &["describe", "-m", "with a stripped alias"]);

    let result = ji_create(&repo, &Config::default(), "feat");

    assert_no_alias_flag(&result.workspace_path.join("link.alias"));
    assert_eq!(
        warnings_starting(&result, "finder alias:"),
        [STRIPPED_LINK_ALIAS],
        "got: {:?}",
        result.warnings
    );
}

/// The source's copy kept other FinderInfo (a label) but not the alias flag.
/// Creation restores that FinderInfo byte for byte and still warns, because
/// the copy is an alias Finder will not resolve.
#[test]
fn flagless_finder_info_is_restored_and_warned_on_create() {
    let repo = TestRepo::new();
    let alias = repo.root().join("link.alias");
    std::fs::write(&alias, bookmark_content(b"points-somewhere")).unwrap();
    let mut labeled = alias_finder_info();
    labeled[8] = 0;
    labeled[9] = 0x0e;
    ji::finder_xattrs::set_xattr(&alias, FINDER_INFO_XATTR, &labeled).unwrap();
    repo.jj_at(
        repo.root(),
        &["describe", "-m", "with a labeled stripped alias"],
    );

    let result = ji_create(&repo, &Config::default(), "feat");

    assert_eq!(
        get_xattr(&result.workspace_path.join("link.alias"), FINDER_INFO_XATTR).unwrap(),
        Some(labeled.to_vec()),
        "the label comes back"
    );
    assert_eq!(
        warnings_starting(&result, "finder alias:"),
        [STRIPPED_LINK_ALIAS],
        "got: {:?}",
        result.warnings
    );
}

/// The same with a copy that kept only a resource fork.
#[test]
fn fork_only_bookmark_is_restored_and_warned_on_create() {
    let repo = TestRepo::new();
    let alias = repo.root().join("link.alias");
    std::fs::write(&alias, bookmark_content(b"points-somewhere")).unwrap();
    ji::finder_xattrs::set_xattr(&alias, RESOURCE_FORK_XATTR, b"a fork").unwrap();
    repo.jj_at(
        repo.root(),
        &["describe", "-m", "with a fork-only stripped alias"],
    );

    let result = ji_create(&repo, &Config::default(), "feat");

    assert_eq!(
        std::fs::read(result.workspace_path.join("link.alias/..namedfork/rsrc")).unwrap(),
        b"a fork",
        "the fork comes back"
    );
    assert_eq!(
        warnings_starting(&result, "finder alias:"),
        [STRIPPED_LINK_ALIAS],
        "got: {:?}",
        result.warnings
    );
}

/// Several aliases one workspace cannot restore are one warning: the count,
/// then each path on its own line.
#[test]
fn unrestorable_aliases_in_one_workspace_are_one_warning() {
    let repo = TestRepo::new();
    for name in ["b.alias", "a.alias", "c.alias"] {
        std::fs::write(repo.root().join(name), bookmark_content(name.as_bytes())).unwrap();
    }
    repo.jj_at(repo.root(), &["describe", "-m", "with stripped aliases"]);

    let result = ji_create(&repo, &Config::default(), "feat");

    assert_eq!(
        warnings_starting(&result, "finder alias:"),
        [
            "finder alias: 3 files in feat have bookmark data but no alias flag; their copies in \
          source were already stripped, so there was none to restore (see \
          docs/xattrs.md):\n  a.alias\n  b.alias\n  c.alias"
        ],
        "got: {:?}",
        result.warnings
    );
}

/// Documented limitation: xattrs exist only on disk. An alias that lives
/// only in an old revision — deleted from every current checkout — has no
/// metadata oracle; ji materializes the data fork, warns, and cannot
/// restore the flag.
#[test]
fn alias_without_disk_oracle_warns_on_create() {
    let repo = TestRepo::new();
    write_synthetic_alias(&repo.root().join("link.alias"), b"points-somewhere");
    repo.jj_at(repo.root(), &["describe", "-m", "with alias"]);
    let r1 = repo.change_id("@");

    repo.jj_at(repo.root(), &["new", "-m", "remove alias"]);
    std::fs::remove_file(repo.root().join("link.alias")).unwrap();
    repo.jj_at(repo.root(), &["describe", "-m", "remove alias"]);

    let result = ji_create_at(&repo, &Config::default(), "feat", &r1);

    let ws_alias = result.workspace_path.join("link.alias");
    assert_eq!(
        std::fs::read(&ws_alias).unwrap(),
        bookmark_content(b"points-somewhere"),
        "the data fork always materializes"
    );
    assert_no_alias_flag(&ws_alias);
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("alias flag lost") && w.contains("link.alias")),
        "expected a no-oracle alias warning, got: {:?}",
        result.warnings
    );
}

/// `preserve-finder-xattrs = false` disables the restore writes but keeps
/// the fidelity warnings (detect & warn stands alone).
#[test]
fn fixup_disabled_by_config_still_warns() {
    let repo = TestRepo::new();
    write_synthetic_alias(&repo.root().join("link.alias"), b"points-somewhere");
    repo.jj_at(repo.root(), &["describe", "-m", "with alias"]);

    let config = Config {
        preserve_finder_xattrs: false,
        ..Config::default()
    };
    let result = ji_create(&repo, &config, "feat");

    let ws_alias = result.workspace_path.join("link.alias");
    assert_no_alias_flag(&ws_alias);
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("preserve-finder-xattrs = false") && w.contains("link.alias")),
        "expected a restore-disabled warning, got: {:?}",
        result.warnings
    );
}
