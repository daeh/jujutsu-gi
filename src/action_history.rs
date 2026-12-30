use std::ffi::OsStr;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::jj_utils::JiDir;
use crate::jujutsu::OpHeadId;
use crate::state_dir::StateDir;
use crate::workspace_link::{RepoContext, is_identity_refusal};

/// The history's file name in `<repo>/.ji`.
const FILE_NAME: &str = "action-history.json";

/// Maximum persisted action records. Oldest entries are dropped when full.
const MAX_RECORDS: usize = 50;

/// A recorded ji action with pre/post jj operation IDs.
///
/// These ids select the operation `jj op restore` is handed, so the runtime
/// type carries the invariant rather than a `String` that merely happens to
/// hold one.
pub struct ActionRecord {
    pub label: String,
    pub pre_op_id: OpHeadId,
    pub post_op_id: OpHeadId,
}

/// On-disk representation of one record.
///
/// A DTO, not the runtime type: ids stay `String` on the wire and are
/// validated once, at the load boundary, in [`decode_best_effort`].
/// Deriving `Deserialize` on [`OpHeadId`] would give serde a second
/// construction path for a type meant to have only one constructor.
#[derive(Serialize, Deserialize)]
struct PersistedActionRecord {
    label: String,
    pre_op_id: String,
    post_op_id: String,
}

/// On-disk representation of the action history.
#[derive(Serialize, Deserialize)]
struct PersistedHistory {
    cursor: usize,
    #[serde(default)]
    last_op_head: Option<String>,
    records: Vec<PersistedActionRecord>,
}

/// Undo/redo stack for ji compound actions, persisted across sessions.
///
/// Each ji action (sync, create, close, etc.) runs multiple jj commands.
/// This records the jj `op_head` before and after, allowing undo/redo of the
/// entire compound action as a single step via `jj op restore`.
#[derive(Default)]
pub struct ActionHistory {
    records: Vec<ActionRecord>,
    /// Cursor into the undo stack. `records[0..cursor]` are applied,
    /// `records[cursor..]` are redo-able.
    cursor: usize,
    /// The op head after the most recent mutation (record/undo/redo).
    /// Used to detect if external jj work happened since the last ji action.
    pub last_op_head: Option<OpHeadId>,
}

impl ActionHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load this repository's undo/redo stack.
    ///
    /// Identity and parsing fail differently. "Am I reading the right
    /// repository's history?" fails loud: these records select the operation
    /// `jj op restore` is handed, so another repository's would offer an undo
    /// of work that is not the user's. "Is this JSON parseable?" stays soft: a
    /// corrupt or absent file yields an empty stack, because refusing to start
    /// the TUI over an unreadable convenience file is worse than losing the
    /// undo history. A `.ji` or a history file that [`StateDir`] refuses is
    /// unreadable too.
    pub fn load(ctx: &RepoContext) -> Result<Self> {
        let target = JiDir::Repo(ctx);
        let data = StateDir::open_existing(&target).and_then(|dir| match dir {
            Some(dir) => dir.read(OsStr::new(FILE_NAME)),
            None => Ok(None),
        });
        match data {
            Ok(Some(data)) => Ok(decode_best_effort(&data)),
            Err(e) if is_identity_refusal(&e) => Err(e),
            Ok(None) | Err(_) => Ok(Self::new()),
        }
    }

    /// Persist atomically, through [`StateDir::replace`].
    ///
    /// The directory is opened and proved here rather than carried from load
    /// time, since a TUI session can run for any length of time.
    pub fn save(&self, ctx: &RepoContext) -> Result<()> {
        let persisted = PersistedHistory {
            cursor: self.cursor,
            last_op_head: self.last_op_head.as_ref().map(ToString::to_string),
            records: self
                .records
                .iter()
                .map(|r| PersistedActionRecord {
                    label: r.label.clone(),
                    pre_op_id: r.pre_op_id.to_string(),
                    post_op_id: r.post_op_id.to_string(),
                })
                .collect(),
        };
        let json =
            serde_json::to_string_pretty(&persisted).context("failed to serialize history")?;
        let target = JiDir::Repo(ctx);
        StateDir::open(&target)?.replace(OsStr::new(FILE_NAME), json.as_bytes())
    }

    /// Record a completed action. Truncates any redo-able entries.
    pub fn record(&mut self, label: String, pre: OpHeadId, post: OpHeadId) {
        self.records.truncate(self.cursor);
        self.last_op_head = Some(post.clone());
        self.records.push(ActionRecord {
            label,
            pre_op_id: pre,
            post_op_id: post,
        });
        self.cursor = self.records.len();
        // Enforce cap: drop oldest when full.
        if self.records.len() > MAX_RECORDS {
            self.records.remove(0);
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    /// Record if both pre/post are `Some` and differ. No-ops otherwise.
    pub fn maybe_record(
        &mut self,
        label: impl Into<String>,
        pre: Option<OpHeadId>,
        post: Option<OpHeadId>,
    ) {
        if let (Some(pre), Some(post)) = (pre, post)
            && pre != post
        {
            self.record(label.into(), pre, post);
        }
    }

    /// What an undo *would* restore, without committing to it.
    ///
    /// Selection and commitment are separate because they happen at different
    /// times: the TUI selects here and restores later, in the drain, and the
    /// repository can move in between. Only [`Self::commit`] moves the cursor,
    /// and only a successful `jj op restore` calls it, so a refused or failed
    /// restore leaves the stack unchanged.
    pub fn peek_undo(&self) -> Option<(&OpHeadId, &str)> {
        let r = self.records.get(self.cursor.checked_sub(1)?)?;
        Some((&r.pre_op_id, &r.label))
    }

    /// After an undo the repository has a new head, but its contents came
    /// from the next record's starting point. Undoing the previous action
    /// crosses any gap between the two original records.
    pub(crate) fn undo_gap(&self) -> Option<(&OpHeadId, &OpHeadId)> {
        let start = &self.applied_records().last()?.post_op_id;
        let end = &self.records.get(self.cursor)?.pre_op_id;
        (start != end).then_some((start, end))
    }

    /// What a redo *would* restore. See [`Self::peek_undo`].
    pub fn peek_redo(&self) -> Option<(&OpHeadId, &str)> {
        let r = self.records.get(self.cursor)?;
        Some((&r.post_op_id, &r.label))
    }

    /// Move the cursor, after the restore this history selected has succeeded.
    pub fn commit(&mut self, is_redo: bool) {
        if is_redo {
            if self.cursor < self.records.len() {
                self.cursor += 1;
            }
        } else {
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    pub fn can_undo(&self) -> bool {
        self.cursor > 0
    }

    pub fn can_redo(&self) -> bool {
        self.cursor < self.records.len()
    }

    /// The applied (undo-able) action records.
    pub fn applied_records(&self) -> &[ActionRecord] {
        &self.records[..self.cursor]
    }
}

/// Decode a history file, or an empty stack on any error.
///
/// Infallible by design: see [`ActionHistory::load`] for why the identity
/// question and the parse question take different channels.
///
/// The operation ids are validated here, the only place they can be. They
/// arrive as `String`s from JSON that a user, an older ji, or a partial write
/// may have corrupted, and they select what `jj op restore` is handed. A
/// record that does not parse invalidates the whole history rather than being
/// dropped: the stack is an ordered sequence of operations, so removing one
/// from the middle would offer an undo that skips a step.
fn decode_best_effort(data: &[u8]) -> ActionHistory {
    let Ok(persisted) = serde_json::from_slice::<PersistedHistory>(data) else {
        return ActionHistory::new();
    };
    let records: Result<Vec<ActionRecord>> = persisted
        .records
        .into_iter()
        .map(|r| {
            Ok(ActionRecord {
                label: r.label,
                pre_op_id: OpHeadId::parse_any_case(&r.pre_op_id)?,
                post_op_id: OpHeadId::parse_any_case(&r.post_op_id)?,
            })
        })
        .collect();
    let Ok(records) = records else {
        return ActionHistory::new();
    };
    let last_op_head = match persisted
        .last_op_head
        .as_deref()
        .map(OpHeadId::parse_any_case)
    {
        None => None,
        Some(Ok(id)) => Some(id),
        Some(Err(_)) => return ActionHistory::new(),
    };
    // A cursor past the end, or records with no `last_op_head`, are states no
    // run of ji produces, but `#[serde(default)]` on `last_op_head` lets them
    // load. `try_undo_redo` returns on an empty stack, so the only way to reach
    // its unguarded undo branch is inconsistent persisted state; emptying the
    // history here (rather than clamping the cursor) keeps that branch
    // unreachable.
    if persisted.cursor > records.len() || (!records.is_empty() && last_op_head.is_none()) {
        return ActionHistory::new();
    }
    ActionHistory {
        records,
        cursor: persisted.cursor,
        last_op_head,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_access_refuses_a_repository_that_stopped_being_ours() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();
        std::fs::create_dir_all(repo_root.join(".ji")).unwrap();

        // Happy path first, so the refusals below cannot be an artefact of an
        // unusable fixture.
        ActionHistory::new().save(&ctx).unwrap();
        assert!(!ActionHistory::load(&ctx).unwrap().can_undo());

        std::fs::remove_dir_all(repo_root.join(".jj")).unwrap();
        assert!(
            ActionHistory::load(&ctx).is_err(),
            "the undo stack selects which operation `jj op restore` is handed; \
             reading it from an unprovable repository must fail closed"
        );
        assert!(ActionHistory::new().save(&ctx).is_err());
    }

    #[test]
    fn saving_history_after_ji_dir_becomes_a_symlink_fails_and_writes_nothing_outside() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();
        let ji = repo_root.join(".ji");
        std::fs::create_dir(&ji).unwrap();
        let mut history = ActionHistory::new();
        history.record("sync".to_string(), op_id('a'), op_id('b'));
        // Happy path first, so the refusal below comes from the link alone.
        history.save(&ctx).unwrap();
        assert!(ActionHistory::load(&ctx).unwrap().can_undo());

        let outside = tmp.path().join("outside");
        std::fs::rename(&ji, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &ji).unwrap();
        let saved = std::fs::read_to_string(outside.join(FILE_NAME)).unwrap();
        let names = || {
            let mut names: Vec<_> = std::fs::read_dir(&outside)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let before = names();

        history.record("close".to_string(), op_id('b'), op_id('c'));
        let result = history.save(&ctx);
        assert_eq!(
            std::fs::read_to_string(outside.join(FILE_NAME)).unwrap(),
            saved,
            "the save reached the link's target"
        );
        assert_eq!(names(), before);
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("symbolic link"), "{error}");
        assert!(
            !ActionHistory::load(&ctx).unwrap().can_undo(),
            "a history behind a link is not this repository's"
        );
    }

    fn op_id(fill: char) -> OpHeadId {
        OpHeadId::parse(&std::iter::repeat_n(fill, 128).collect::<String>()).unwrap()
    }

    #[test]
    fn a_history_written_by_an_earlier_ji_still_loads() {
        // Files in the earlier on-disk format (these literals) must still
        // load, including the shape with no `last_op_head`. Byte-for-byte
        // serialization equality is not the contract: JSON readers ignore
        // whitespace, so pinning bytes would fail on harmless formatting.
        //
        // Not pinned here: `#[serde(default)]` on `last_op_head` (serde_json
        // already reads a missing `Option<T>` as `None`), and a file with
        // records but no `last_op_head`, which the consistency check in
        // `decode_best_effort` loads as empty; see
        // `inconsistent_persisted_state_loads_as_an_empty_stack`.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();
        std::fs::create_dir_all(repo_root.join(".ji")).unwrap();
        let path = repo_root.join(".ji").join(FILE_NAME);
        let (a, b) = (op_id('a').to_string(), op_id('b').to_string());

        let legacy = format!(
            r#"{{
  "cursor": 1,
  "last_op_head": "{b}",
  "records": [
    {{
      "label": "sync feat → default",
      "pre_op_id": "{a}",
      "post_op_id": "{b}"
    }}
  ]
}}"#
        );
        std::fs::write(&path, &legacy).unwrap();
        let loaded = ActionHistory::load(&ctx).unwrap();
        assert!(loaded.can_undo() && !loaded.can_redo());
        assert_eq!(loaded.last_op_head, Some(op_id('b')));
        assert_eq!(loaded.applied_records()[0].label, "sync feat → default");
        assert_eq!(loaded.applied_records()[0].pre_op_id, op_id('a'));

        // No `last_op_head` and no records: the one such state the
        // consistency check accepts.
        std::fs::write(&path, r#"{"cursor": 0, "records": []}"#).unwrap();
        let loaded = ActionHistory::load(&ctx).unwrap();
        assert!(!loaded.can_undo() && !loaded.can_redo());
        assert_eq!(loaded.last_op_head, None);

        // Uppercase ids: earlier versions persisted the op-head file name
        // verbatim, so an uppercase head file left uppercase ids here. Strict
        // parsing would silently empty a real undo stack.
        // Only the values are upcased; upcasing the whole document would
        // rename the fields.
        let upper = legacy
            .replace(&a, &a.to_uppercase())
            .replace(&b, &b.to_uppercase());
        assert!(upper.contains("\"cursor\"") && upper.contains(&b.to_uppercase()));
        std::fs::write(&path, upper).unwrap();
        let loaded = ActionHistory::load(&ctx).unwrap();
        assert_eq!(
            loaded.last_op_head,
            Some(op_id('b')),
            "an uppercase id names the same operation and must load, canonicalized"
        );
    }

    #[test]
    fn the_wire_field_names_survive_a_round_trip_and_ids_are_validated_on_the_way_in() {
        // The DTO keeps the on-disk field names while the runtime type
        // carries validated ids, and validation happens at the load boundary.
        // Field names and values only; byte-level equality is not the
        // contract.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();
        std::fs::create_dir_all(repo_root.join(".ji")).unwrap();
        let path = repo_root.join(".ji").join(FILE_NAME);

        let mut history = ActionHistory::new();
        history.record("sync feat → default".to_string(), op_id('a'), op_id('b'));
        history.save(&ctx).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(json["cursor"], 1);
        assert_eq!(json["last_op_head"], op_id('b').to_string());
        assert_eq!(json["records"][0]["label"], "sync feat → default");
        assert_eq!(json["records"][0]["pre_op_id"], op_id('a').to_string());
        assert_eq!(json["records"][0]["post_op_id"], op_id('b').to_string());

        let loaded = ActionHistory::load(&ctx).unwrap();
        assert!(loaded.can_undo() && !loaded.can_redo());
        assert_eq!(loaded.last_op_head, Some(op_id('b')));

        // A record whose id does not parse invalidates the whole stack.
        std::fs::write(&path, raw.replace(&op_id('a').to_string(), "not-an-op-id")).unwrap();
        let loaded = ActionHistory::load(&ctx).unwrap();
        assert!(
            !loaded.can_undo() && !loaded.can_redo() && loaded.last_op_head.is_none(),
            "an unparseable id must empty the history, not be carried into `jj op restore`"
        );
    }

    #[test]
    fn inconsistent_persisted_state_loads_as_an_empty_stack() {
        // States no run of ji produces. Loaded as-is, they would reach
        // `try_undo_redo`'s unguarded undo branch, which an empty stack never
        // reaches.
        let tmp = tempfile::TempDir::new().unwrap();
        let (repo_root, linked) = crate::workspace_link::test_support::repo_tree(tmp.path(), 1);
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&linked[0], &repo_root).unwrap();
        std::fs::create_dir_all(repo_root.join(".ji")).unwrap();
        let path = repo_root.join(".ji").join(FILE_NAME);
        let (a, b) = (op_id('a').to_string(), op_id('b').to_string());
        let record = format!(r#"{{"label": "l", "pre_op_id": "{a}", "post_op_id": "{b}"}}"#);

        for (why, json) in [
            (
                "records with no operation head",
                format!(r#"{{"cursor": 1, "records": [{record}]}}"#),
            ),
            (
                "a cursor past the end",
                format!(r#"{{"cursor": 9, "last_op_head": "{b}", "records": [{record}]}}"#),
            ),
        ] {
            std::fs::write(&path, &json).unwrap();
            let loaded = ActionHistory::load(&ctx).unwrap();
            assert!(
                !loaded.can_undo() && !loaded.can_redo() && loaded.last_op_head.is_none(),
                "{why} must empty the history rather than be repaired into a stack \
                 that then runs unguarded"
            );
        }
    }

    #[test]
    fn selection_does_not_move_the_cursor_and_only_a_commit_does() {
        // The TUI selects on a keypress and restores later, in the drain; a
        // cursor that moved at selection would claim an undo that a refused
        // or failed restore never performed.
        let mut history = ActionHistory::new();
        history.record("one".to_string(), op_id('a'), op_id('b'));

        assert_eq!(history.peek_undo().map(|(id, _)| id), Some(&op_id('a')));
        assert!(
            history.can_undo(),
            "peeking twice must offer the same action: a peek is not a take"
        );
        assert_eq!(history.peek_undo().map(|(id, _)| id), Some(&op_id('a')));

        history.commit(false);
        assert!(!history.can_undo() && history.can_redo());
        assert_eq!(history.peek_redo().map(|(id, _)| id), Some(&op_id('b')));

        history.commit(true);
        assert!(history.can_undo() && !history.can_redo());
    }

    #[test]
    fn a_malformed_history_file_still_yields_an_empty_stack() {
        // A parse failure stays soft (see `ActionHistory::load`): a corrupt
        // file must not stop the TUI from starting.
        for data in [&b"{ not json at all"[..], b"", b"\xff\xfe"] {
            let history = decode_best_effort(data);
            assert!(!history.can_undo() && !history.can_redo());
        }
    }
}
