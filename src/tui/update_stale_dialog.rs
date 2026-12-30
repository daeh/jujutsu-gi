use super::dialog_common::{Footer, FooterKey};
use crate::jj_utils::JiDir;
use crate::jujutsu::{self, SkippedDirectory, StaleDiff};
use crate::state_dir::StateDir;
use crate::workspace_link::{AssessedWorkspace, RepoContext};
use anyhow::{Context, Result};
use crossterm::event::KeyCode;
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::Path;

pub(crate) use crate::jujutsu::StaleDiffKind as DiffKind;

pub(crate) struct UpdateStaleDiffDialog {
    items: Vec<(DiffKind, String)>,
    state: ListState,
    summary: String,
    skipped_directories: Vec<SkippedDirectory>,
    /// The assessed workspace, not its path: the deferred actions below run
    /// `jj file show` inside it and write into its `.ji/diffs`, and the handle
    /// is what lets each of those revalidate before it acts.
    ws: AssessedWorkspace,
    commit_id: String,
}

pub(crate) struct SaveAllDiffsArgs {
    pub ws: AssessedWorkspace,
    pub commit_id: String,
    pub items: Vec<(DiffKind, String)>,
    pub skipped_directories: Vec<SkippedDirectory>,
}

impl UpdateStaleDiffDialog {
    /// Snapshot for the deferred `PendingHandoff::SaveDiff` variant. Clones
    /// the currently selected item plus the workspace path so the drain
    /// block can call `save_diff_inline` without a borrow of the dialog.
    pub(crate) fn save_diff_args(&self) -> Option<(AssessedWorkspace, String, DiffKind, String)> {
        let idx = self.state.selected()?;
        let (kind, rel_path) = self.items.get(idx)?;
        Some((
            self.ws.clone(),
            self.commit_id.clone(),
            *kind,
            rel_path.clone(),
        ))
    }

    /// Snapshot for `PendingHandoff::SaveAllDiffs`. Clones the items + handle.
    pub(crate) fn save_all_diffs_args(&self) -> SaveAllDiffsArgs {
        SaveAllDiffsArgs {
            ws: self.ws.clone(),
            commit_id: self.commit_id.clone(),
            items: self.items.clone(),
            skipped_directories: self.skipped_directories.clone(),
        }
    }
}

impl UpdateStaleDiffDialog {
    pub(crate) fn new(diff: &StaleDiff, ws: &AssessedWorkspace) -> Self {
        let mut items = Vec::new();
        for p in &diff.modified {
            items.push((DiffKind::Modified, p.clone()));
        }
        for p in &diff.disk_only {
            items.push((DiffKind::DiskOnly, p.clone()));
        }
        for p in &diff.jj_only {
            items.push((DiffKind::JjOnly, p.clone()));
        }
        for (path, reason) in &diff.unsupported {
            items.push((DiffKind::Unsupported { reason }, path.clone()));
        }
        let mut state = ListState::default();
        if !items.is_empty() {
            state.select(Some(0));
        }
        Self {
            items,
            state,
            summary: diff.summary(),
            skipped_directories: diff.skipped_directories.clone(),
            ws: ws.clone(),
            commit_id: diff.commit_id.clone(),
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyCode) {
        let len = self.items.len();
        if len == 0 {
            return;
        }
        let current = self.state.selected().unwrap_or(0);
        match key {
            KeyCode::Up | KeyCode::Char('k') => {
                let next = if current == 0 { len - 1 } else { current - 1 };
                self.state.select(Some(next));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let next = if current >= len - 1 { 0 } else { current + 1 };
                self.state.select(Some(next));
            }
            _ => {}
        }
    }

    pub(crate) fn draw(&self, frame: &mut Frame, area: Rect) {
        use ratatui::widgets::{Paragraph, Wrap};
        use unicode_width::UnicodeWidthStr;

        let visible = self.items.len().min(10);
        let width = 64u16.min(area.width.saturating_sub(4));
        let notice = jujutsu::skipped_directories_notice(&self.skipped_directories);
        // Leave an extra row per logical line for word wrapping.
        let notice_height = notice
            .lines()
            .map(|line| {
                line.width()
                    .div_ceil(usize::from(width.saturating_sub(2).max(1)))
                    + 1
            })
            .sum::<usize>()
            .min(usize::from(area.height.saturating_sub(5))) as u16;
        let height = ((visible as u16) + 5 + notice_height).min(area.height);
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);
        let block = Block::bordered()
            .title(" Update stale ")
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(notice_height),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

        // Summary line
        frame.render_widget(
            ratatui::widgets::Paragraph::new(Span::styled(&self.summary, Style::default().dim())),
            Rect::new(
                chunks[0].x + 1,
                chunks[0].y,
                chunks[0].width.saturating_sub(2),
                1,
            ),
        );

        frame.render_widget(
            Paragraph::new(notice)
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(Color::Yellow)),
            chunks[1],
        );

        // File list
        let list_items: Vec<ListItem> = self
            .items
            .iter()
            .map(|(kind, path)| {
                let (prefix, color) = match kind {
                    DiffKind::Modified => ("M ", Color::Yellow),
                    DiffKind::DiskOnly => ("A ", Color::Green),
                    DiffKind::JjOnly => ("D ", Color::Red),
                    DiffKind::Unsupported { .. } => ("! ", Color::Red),
                };
                ListItem::new(Line::from(vec![
                    Span::styled(prefix, Style::default().fg(color).bold()),
                    Span::raw(match kind {
                        DiffKind::Unsupported { reason } => format!("{path} ({reason})"),
                        _ => path.clone(),
                    }),
                ]))
            })
            .collect();

        let list = List::new(list_items).highlight_style(Style::default().bg(Color::DarkGray));
        frame.render_stateful_widget(list, chunks[2], &mut self.state.clone());

        frame.render_widget(footer(UpdateStaleFooter::Diff).line(), chunks[3]);
    }
}

/// Save one file's diff to `.ji/diffs/`, callable from the
/// `PendingHandoff::SaveDiff` arm without a borrow of the dialog.

#[derive(Debug)]
pub(crate) enum SaveDiffOutcome {
    Saved(String),
    Skipped(String),
}

#[derive(Debug, Default)]
pub(crate) struct SaveAllDiffsOutcome {
    pub saved: usize,
    pub skipped: Vec<String>,
    pub skipped_directories: Vec<SkippedDirectory>,
}

impl SaveAllDiffsOutcome {
    pub(crate) fn message(&self) -> String {
        let mut parts = vec![if self.saved == 0
            && self.skipped.is_empty()
            && self.skipped_directories.is_empty()
        {
            "No diffs to save".to_owned()
        } else {
            format!("Saved {} diff(s) to .ji/diffs/", self.saved)
        }];
        if !self.skipped.is_empty() {
            parts.push(format!("Skipped {}", self.skipped.join("; ")));
        }
        if !self.skipped_directories.is_empty() {
            parts.push(
                jujutsu::skipped_directories_notice(&self.skipped_directories).replace('\n', "; "),
            );
        }
        parts.join("; ")
    }
}

pub(crate) fn save_diff_inline(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    commit_id: &str,
    kind: DiffKind,
    rel_path: &str,
) -> Result<SaveDiffOutcome> {
    ctx.ensure_workspace(ws)?;
    let entries = jujutsu::tracked_files_at(ctx, ws, commit_id)?;
    write_one_diff_inline(ctx, ws, commit_id, &entries, kind, rel_path)
}

/// Revalidate and save each entry, reporting unsupported or changed kinds.
pub(crate) fn save_all_diffs_inline(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    skipped_directories: &[SkippedDirectory],
    commit_id: &str,
    items: &[(DiffKind, String)],
) -> Result<SaveAllDiffsOutcome> {
    let mut outcome = SaveAllDiffsOutcome {
        skipped_directories: skipped_directories.to_vec(),
        ..SaveAllDiffsOutcome::default()
    };
    if items.is_empty() {
        return Ok(outcome);
    }
    ctx.ensure_workspace(ws)?;
    let entries = jujutsu::tracked_files_at(ctx, ws, commit_id)?;
    for (kind, rel_path) in items {
        match write_one_diff_inline(ctx, ws, commit_id, &entries, *kind, rel_path)? {
            SaveDiffOutcome::Saved(_) => outcome.saved += 1,
            SaveDiffOutcome::Skipped(reason) => outcome.skipped.push(reason),
        }
    }
    Ok(outcome)
}

/// Read from the previewed tree and the checked disk descriptor before creating
/// output directories. Revalidation failures never create a partial artifact.
fn write_one_diff_inline(
    ctx: &RepoContext,
    ws: &AssessedWorkspace,
    commit_id: &str,
    entries: &[jujutsu::TrackedEntry],
    kind: DiffKind,
    rel_path: &str,
) -> Result<SaveDiffOutcome> {
    let entry = entries.iter().find(|entry| entry.path == rel_path);
    let current = jujutsu::stale_file_content(ctx, ws, commit_id, entry, rel_path)?;
    if current.kind != Some(kind) {
        let reason = match current.kind {
            Some(DiffKind::Unsupported { reason }) => reason,
            _ => "file presence or difference changed",
        };
        return Ok(SaveDiffOutcome::Skipped(format!(
            "{rel_path}: changed since the scan: {reason}"
        )));
    }
    let content = match kind {
        DiffKind::Modified => unified_diff(rel_path, &current.jj, &current.disk),
        DiffKind::DiskOnly => all_added(rel_path, &current.disk),
        DiffKind::JjOnly => all_removed(rel_path, &current.jj),
        DiffKind::Unsupported { reason } => {
            return Ok(SaveDiffOutcome::Skipped(format!("{rel_path}: {reason}")));
        }
    };
    let rel = Path::new(rel_path);
    let name = rel
        .file_name()
        .with_context(|| format!("not a file path: {rel_path:?}"))?;
    let target = JiDir::Workspace(ctx, ws);
    let mut dir = StateDir::open(&target)?.subdir(OsStr::new("diffs"))?;
    for component in rel.parent().into_iter().flat_map(Path::components) {
        dir = dir.subdir(component.as_os_str())?;
    }
    dir.replace(name, content.as_bytes())?;
    Ok(SaveDiffOutcome::Saved(
        dir.path().join(name).display().to_string(),
    ))
}

fn unified_diff(path: &str, old: &[u8], new: &[u8]) -> String {
    let old_s = String::from_utf8_lossy(old);
    let new_s = String::from_utf8_lossy(new);
    let old_lines: Vec<&str> = old_s.lines().collect();
    let new_lines: Vec<&str> = new_s.lines().collect();
    let mut out = format!("--- jj@/{path}\n+++ disk/{path}\n");
    let _ = writeln!(out, "@@ -1,{} +1,{} @@", old_lines.len(), new_lines.len());
    for line in &old_lines {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in &new_lines {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn all_added(path: &str, content: &[u8]) -> String {
    let s = String::from_utf8_lossy(content);
    let lines: Vec<&str> = s.lines().collect();
    let mut out = format!("--- /dev/null\n+++ disk/{path}\n");
    let _ = writeln!(out, "@@ -0,0 +1,{} @@", lines.len());
    for line in &lines {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn all_removed(path: &str, content: &[u8]) -> String {
    let s = String::from_utf8_lossy(content);
    let lines: Vec<&str> = s.lines().collect();
    let mut out = format!("--- jj@/{path}\n+++ /dev/null\n");
    let _ = writeln!(out, "@@ -1,{} +0,0 @@", lines.len());
    for line in &lines {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Which state the update-stale dialog is in, for its footer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpdateStaleFooter {
    /// No diff yet, and none running.
    Idle,
    /// The diff is being computed.
    Computing,
    /// The diff is shown.
    Diff,
}

/// The update-stale dialog's footer. `y` updates in every state. The save keys
/// are listed throughout and dimmed until the diff is shown (pressing them
/// earlier says why); `d` is offered only while no diff exists or runs. The
/// diff keys keep their cyan.
pub(crate) fn footer(state: UpdateStaleFooter) -> Footer<'static> {
    let cyan = Style::default().fg(Color::Cyan).bold();
    let diff_key = |keys, label| {
        let key = FooterKey::secondary(keys, label);
        if state == UpdateStaleFooter::Diff {
            FooterKey {
                key_style: Some(cyan),
                ..key
            }
        } else {
            key.available(false)
        }
    };
    let mut keys = vec![FooterKey::proceed("y", "update")];
    if state == UpdateStaleFooter::Idle {
        keys.push(FooterKey {
            key_style: Some(cyan),
            ..FooterKey::secondary("d", "diff")
        });
    }
    keys.push(diff_key("Enter", "save diff"));
    keys.push(diff_key("a", "save all"));
    keys.push(FooterKey::secondary("Esc", "cancel"));
    Footer::new(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ji_test_support::TestEnv;

    /// A real repository whose working copy is stale in all three ways at once.
    ///
    /// Staleness is produced as it happens in practice, by leaving the working
    /// copy behind an operation that rewrote `@`, rather than by editing files
    /// and hoping the classifier agrees. `--ignore-working-copy` on the rewrite
    /// leaves the copy behind without snapshotting the disk first.
    fn stale_repo() -> (TestEnv, RepoContext, AssessedWorkspace) {
        let env = TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::write(root.join("kept.txt"), "original\n").unwrap();
        std::fs::write(root.join("gone.txt"), "removed later\n").unwrap();
        env.jj(&root, &["commit", "--message", "base"]);

        // `@` now holds both files. Editing the disk gives the three kinds:
        // `kept.txt` differs (Modified), `extra.txt` is untracked (DiskOnly),
        // and `gone.txt` is deleted from disk but still in `@` (JjOnly).
        std::fs::write(root.join("kept.txt"), "changed on disk\n").unwrap();
        std::fs::write(root.join("extra.txt"), "untracked\n").unwrap();
        std::fs::remove_file(root.join("gone.txt")).unwrap();

        let root = std::fs::canonicalize(&root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let ws = jujutsu::assess_default_workspace(&ctx).unwrap();
        (env, ctx, ws)
    }

    fn directory_scan_repo() -> (TestEnv, RepoContext, AssessedWorkspace) {
        let env = TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::create_dir(root.join("blocked")).unwrap();
        std::fs::write(root.join("blocked/draft.txt"), "hidden draft\n").unwrap();
        std::fs::write(root.join("safe.txt"), "recoverable\n").unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let ws = jujutsu::assess_default_workspace(&ctx).unwrap();
        (env, ctx, ws)
    }

    fn assert_incomplete_scan_notice(
        ctx: &RepoContext,
        ws: &AssessedWorkspace,
        diff: &StaleDiff,
        reason: &str,
        has_safe_file: bool,
    ) {
        assert!(
            !diff.is_complete(),
            "a skipped directory must mark the scan incomplete"
        );
        assert_eq!(diff.skipped_directories.len(), 1);
        assert_eq!(diff.skipped_directories[0].path, "blocked");
        assert!(diff.skipped_directories[0].error.contains(reason));
        let dialog = UpdateStaleDiffDialog::new(diff, ws);
        for width in [80, 120] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 30)).unwrap();
            terminal
                .draw(|frame| dialog.draw(frame, frame.area()))
                .unwrap();
            let screen = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>();
            assert!(screen.contains("Incomplete scan"), "{screen}");
            assert!(screen.contains("blocked"), "{screen}");
            assert!(screen.contains(reason), "{screen}");
        }
        assert_eq!(
            diff.disk_only,
            if has_safe_file {
                vec!["safe.txt"]
            } else {
                vec![]
            }
        );
        let args = dialog.save_all_diffs_args();
        let report = save_all_diffs_inline(
            ctx,
            &args.ws,
            &args.skipped_directories,
            &args.commit_id,
            &args.items,
        )
        .unwrap();
        assert_eq!(report.saved, usize::from(has_safe_file));
        let message = report.message();
        assert!(
            message.contains("blocked") && message.contains(reason),
            "{message}"
        );
        if has_safe_file {
            assert!(
                std::fs::read_to_string(ws.root().join(".ji/diffs/safe.txt"))
                    .unwrap()
                    .contains("+recoverable")
            );
        } else {
            assert!(!ws.root().join(".ji/diffs").exists());
        }
        assert!(!ws.root().join(".ji/diffs/blocked").exists());
    }

    /// The fixture tracks no files, so the tracked-file loop is empty and only
    /// the traversal's own check can stop a cancelled diff.
    #[test]
    fn a_cancelled_diff_stops_inside_the_traversal() {
        let (_env, ctx, ws) = directory_scan_repo();
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));

        jujutsu::stale_workspace_diff_threaded(ctx, ws, tx, cancel);

        let done = rx.try_iter().find_map(|msg| match msg {
            jujutsu::StaleDiffMsg::Done(result) => Some(result),
            jujutsu::StaleDiffMsg::Total(_) | jujutsu::StaleDiffMsg::Checked(_) => None,
        });
        let error = match done {
            Some(Err(e)) => format!("{e:#}"),
            Some(Ok(diff)) => panic!("the diff ran to the end: {}", diff.summary()),
            None => panic!("the diff reported nothing"),
        };
        assert!(error.contains("cancelled"), "{error}");
    }

    #[test]
    fn stale_scan_reports_unreadable_directories() {
        use std::os::unix::fs::PermissionsExt;
        for has_safe_file in [true, false] {
            let (_env, ctx, ws) = directory_scan_repo();
            if !has_safe_file {
                std::fs::remove_file(ws.root().join("safe.txt")).unwrap();
            }
            let blocked = ws.root().join("blocked");
            let permissions = blocked.metadata().unwrap().permissions();
            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let scan = jujutsu::stale_workspace_diff(&ctx, &ws);
            std::fs::set_permissions(&blocked, permissions).unwrap();
            assert_incomplete_scan_notice(
                &ctx,
                &ws,
                &scan.unwrap(),
                "Permission denied",
                has_safe_file,
            );
        }
    }

    #[test]
    fn stale_scan_reports_a_queued_directory_replaced_by_a_symlink() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let (env, mut ctx, ws) = directory_scan_repo();
        let blocked = ws.root().join("blocked");
        let moved = env.path().join("moved-directory");
        let replaced = Arc::new(AtomicBool::new(false));
        let observed = replaced.clone();
        ctx.set_phase_hook(move |n| {
            // Head, file list, root enumeration, safe.txt, then queued blocked/.
            if n == 4 {
                std::fs::rename(&blocked, &moved).unwrap();
                std::os::unix::fs::symlink(&moved, &blocked).unwrap();
                observed.store(true, Ordering::SeqCst);
            }
        });
        let diff = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        assert!(
            replaced.load(Ordering::SeqCst),
            "queued-directory guard was not exercised"
        );
        assert_incomplete_scan_notice(&ctx, &ws, &diff, "symbolic links", true);
    }

    #[test]
    fn stale_scan_keeps_children_of_a_file_replaced_by_a_directory() {
        let (env, ctx, ws) = stale_repo();
        std::fs::write(ws.root().join("notes"), "old notes\n").unwrap();
        env.jj(ws.root(), &["status"]);
        std::fs::remove_file(ws.root().join("notes")).unwrap();
        std::fs::create_dir(ws.root().join("notes")).unwrap();
        std::fs::write(ws.root().join("notes/draft.txt"), "new draft\n").unwrap();
        let diff = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        assert!(
            diff.unsupported
                .contains(&("notes".into(), "file type changed"))
        );
        assert_eq!(diff.disk_only, ["notes/draft.txt"]);
        let dialog = UpdateStaleDiffDialog::new(&diff, &ws);
        let report = save_all_diffs_inline(&ctx, &ws, &[], &diff.commit_id, &dialog.items).unwrap();
        assert_eq!(report.saved, 1);
        assert_eq!(report.skipped, ["notes: file type changed"]);
        let saved = std::fs::read_to_string(ws.root().join(".ji/diffs/notes/draft.txt")).unwrap();
        assert!(saved.contains("+new draft\n"), "{saved}");
    }

    fn assert_unsupported_and_unsavable(
        ctx: &RepoContext,
        ws: &AssessedWorkspace,
        path: &str,
        reason: &str,
    ) {
        let diff = jujutsu::stale_workspace_diff(ctx, ws).unwrap();
        assert!(
            diff.unsupported
                .iter()
                .any(|(p, why)| p == path && *why == reason),
            "unsupported guard did not fire for {path}: {diff:?}"
        );
        assert!(
            !diff
                .modified
                .iter()
                .chain(&diff.disk_only)
                .chain(&diff.jj_only)
                .any(|p| p == path)
        );
        let dialog = UpdateStaleDiffDialog::new(&diff, ws);
        let (kind, _) = dialog.items.iter().find(|(_, p)| p == path).unwrap();
        assert!(matches!(kind, DiffKind::Unsupported { reason: why } if *why == reason));
        let single = save_diff_inline(ctx, ws, &diff.commit_id, *kind, path).unwrap();
        assert!(
            matches!(single, SaveDiffOutcome::Skipped(ref why) if why.contains(reason)),
            "{single:?}"
        );
        assert!(!ws.root().join(".ji/diffs").join(path).exists());
        let all = save_all_diffs_inline(
            ctx,
            ws,
            &diff.skipped_directories,
            &diff.commit_id,
            &[(*kind, path.into())],
        )
        .unwrap();
        assert_eq!(all.saved, 0);
        assert_eq!(all.skipped.len(), 1);
        assert!(all.skipped[0].contains(reason), "{all:?}");
        assert!(!ws.root().join(".ji/diffs").join(path).exists());
    }

    fn tracked_link() -> (TestEnv, RepoContext, AssessedWorkspace) {
        let (env, ctx, ws) = stale_repo();
        std::os::unix::fs::symlink("kept.txt", ws.root().join("link")).unwrap();
        env.jj(ws.root(), &["status"]);
        (env, ctx, ws)
    }

    #[test]
    fn a_symlink_whose_target_changed_is_unsupported() {
        let (_env, ctx, ws) = tracked_link();
        std::fs::write(ws.root().join("kept.txt"), "target changed\n").unwrap();
        assert_unsupported_and_unsavable(&ctx, &ws, "link", "symbolic link");
    }

    #[test]
    fn a_symlink_deleted_on_disk_is_unsupported() {
        let (_env, ctx, ws) = tracked_link();
        std::fs::remove_file(ws.root().join("link")).unwrap();
        assert_unsupported_and_unsavable(&ctx, &ws, "link", "symbolic link");
    }

    #[test]
    fn a_file_replaced_by_a_symlink_is_unsupported() {
        let (_env, ctx, ws) = stale_repo();
        std::fs::remove_file(ws.root().join("kept.txt")).unwrap();
        std::os::unix::fs::symlink("extra.txt", ws.root().join("kept.txt")).unwrap();
        assert_unsupported_and_unsavable(&ctx, &ws, "kept.txt", "symbolic link");
    }

    #[test]
    fn a_symlink_replaced_by_a_file_is_unsupported() {
        let (_env, ctx, ws) = tracked_link();
        std::fs::remove_file(ws.root().join("link")).unwrap();
        std::fs::write(ws.root().join("link"), "a regular file\n").unwrap();
        assert_unsupported_and_unsavable(&ctx, &ws, "link", "symbolic link");
    }

    #[test]
    fn a_symlinked_intermediate_directory_is_unsupported() {
        let (env, ctx, ws) = stale_repo();
        std::fs::create_dir(ws.root().join("nested")).unwrap();
        std::fs::write(ws.root().join("nested/file"), "original\n").unwrap();
        env.jj(ws.root(), &["status"]);
        let moved = env.path().join("moved-directory");
        std::fs::rename(ws.root().join("nested"), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, ws.root().join("nested")).unwrap();
        assert_unsupported_and_unsavable(&ctx, &ws, "nested/file", "symbolic link");
    }

    fn replace_after_preview_with_link(all: bool) {
        let (_env, ctx, ws) = stale_repo();
        let diff = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        assert!(diff.modified.contains(&"kept.txt".into()));
        std::fs::remove_file(ws.root().join("kept.txt")).unwrap();
        std::os::unix::fs::symlink("extra.txt", ws.root().join("kept.txt")).unwrap();
        let result = if all {
            format!(
                "{:?}",
                save_all_diffs_inline(
                    &ctx,
                    &ws,
                    &[],
                    &diff.commit_id,
                    &[(DiffKind::Modified, "kept.txt".into())]
                )
            )
        } else {
            format!(
                "{:?}",
                save_diff_inline(&ctx, &ws, &diff.commit_id, DiffKind::Modified, "kept.txt")
            )
        };
        assert!(
            result.contains("changed since the scan") && result.contains("symbolic link"),
            "{result}"
        );
        assert!(!ws.root().join(".ji/diffs/kept.txt").exists());
    }

    #[test]
    fn a_file_replaced_by_a_symlink_after_preview_is_skipped_on_save() {
        replace_after_preview_with_link(false);
    }

    #[test]
    fn a_file_replaced_by_a_symlink_after_preview_is_skipped_on_save_all() {
        replace_after_preview_with_link(true);
    }

    // A blocking open must fail the test after rescuing and joining its reader.
    // The writer is nonblocking too, so the rescue has its own finite deadline.
    fn with_fifo_deadline(
        path: &std::path::Path,
        read: impl FnOnce() + Send + 'static,
    ) -> std::result::Result<(), String> {
        use rustix::fs::{Mode, OFlags};
        use std::sync::mpsc::{self, RecvTimeoutError};
        use std::time::{Duration, Instant};

        let (tx, rx) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("fifo-reader".to_string())
            .spawn(move || {
                read();
                let _ = tx.send(());
            })
            .expect("spawn the FIFO reader thread");
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(()) => {
                worker.join().expect("FIFO reader panicked");
                Ok(())
            }
            Err(RecvTimeoutError::Disconnected) => {
                worker.join().expect("FIFO reader panicked");
                panic!("FIFO reader exited without reporting completion");
            }
            Err(RecvTimeoutError::Timeout) => {
                let until = Instant::now() + Duration::from_secs(3);
                let rescue = loop {
                    match rustix::fs::open(
                        path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    ) {
                        Ok(writer) => {
                            drop(writer);
                            break Ok(());
                        }
                        Err(rustix::io::Errno::NXIO) if Instant::now() < until => {
                            if worker.is_finished() {
                                break Ok(());
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => break Err(error),
                    }
                };
                match rx.recv_timeout(Duration::from_secs(5)) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                        worker.join().expect("rescued FIFO reader panicked");
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        panic!("FIFO reader did not return after bounded rescue: {rescue:?}");
                    }
                }
                Err(format!(
                    "FIFO reader exceeded deadline; NONBLOCK guard did not fire; \
                     reader joined after rescue: {rescue:?}"
                ))
            }
        }
    }

    #[test]
    fn a_file_replaced_by_a_fifo_is_rejected_without_blocking() {
        use std::os::unix::fs::FileTypeExt;

        let mut timeouts = Vec::new();
        for action in ["scan", "save", "save-all"] {
            let (env, ctx, ws) = stale_repo();
            let commit_id = if action == "scan" {
                None
            } else {
                let preview = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
                assert!(preview.modified.contains(&"kept.txt".into()));
                Some(preview.commit_id)
            };
            let path = ws.root().join("kept.txt");
            std::fs::remove_file(&path).unwrap();
            let output = env
                .audited_utility(
                    std::path::Path::new("/usr/bin/mkfifo"),
                    ws.root(),
                    &[path.as_os_str()],
                )
                .output()
                .expect("spawn mkfifo inside the fixture");
            assert!(
                output.status.success(),
                "mkfifo failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(path.symlink_metadata().unwrap().file_type().is_fifo());

            let read_ws = ws.clone();
            let result = with_fifo_deadline(&path, move || match action {
                "scan" => {
                    let diff = jujutsu::stale_workspace_diff(&ctx, &read_ws).unwrap();
                    assert!(
                        diff.unsupported
                            .contains(&("kept.txt".into(), "file type changed")),
                        "FIFO type guard did not fire: {diff:?}"
                    );
                    assert!(
                        !diff
                            .modified
                            .iter()
                            .chain(&diff.disk_only)
                            .chain(&diff.jj_only)
                            .any(|path| path == "kept.txt"),
                        "{diff:?}"
                    );
                }
                "save" => {
                    let outcome = save_diff_inline(
                        &ctx,
                        &read_ws,
                        commit_id.as_ref().unwrap(),
                        DiffKind::Modified,
                        "kept.txt",
                    )
                    .unwrap();
                    assert!(
                        matches!(outcome, SaveDiffOutcome::Skipped(ref reason)
                        if reason.contains("changed since the scan: file type changed")),
                        "save must report the FIFO type guard: {outcome:?}"
                    );
                }
                "save-all" => {
                    let outcome = save_all_diffs_inline(
                        &ctx,
                        &read_ws,
                        &[],
                        commit_id.as_ref().unwrap(),
                        &[(DiffKind::Modified, "kept.txt".into())],
                    )
                    .unwrap();
                    assert_eq!(outcome.saved, 0);
                    assert_eq!(outcome.skipped.len(), 1);
                    assert!(
                        outcome.skipped[0].contains("changed since the scan: file type changed"),
                        "save-all must report the FIFO type guard: {outcome:?}"
                    );
                }
                _ => unreachable!(),
            });
            if let Err(reason) = result {
                timeouts.push(format!("{action}: {reason}"));
            }
            assert!(
                !ws.root().join(".ji/diffs").exists(),
                "{action} wrote an artifact"
            );
        }
        assert_eq!(timeouts, Vec::<String>::new());
    }

    #[test]
    fn a_regular_file_facing_a_directory_is_unsupported() {
        let (_env, ctx, ws) = stale_repo();
        std::fs::remove_file(ws.root().join("kept.txt")).unwrap();
        std::fs::create_dir(ws.root().join("kept.txt")).unwrap();
        assert_unsupported_and_unsavable(&ctx, &ws, "kept.txt", "file type changed");
    }

    fn two_file_workspace() -> (TestEnv, RepoContext, AssessedWorkspace, std::path::PathBuf) {
        let env = TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        for name in ["a", "b"] {
            std::fs::write(root.join(name), "original\n").unwrap();
        }
        env.jj(&root, &["commit", "--message", "base"]);
        let obs = env.path().join("obs");
        env.jj(
            &root,
            &[
                "workspace",
                "add",
                "--revision",
                "@-",
                "--name",
                "obs",
                obs.to_str().unwrap(),
            ],
        );
        for name in ["a", "b"] {
            std::fs::write(obs.join(name), "disk edit\n").unwrap();
        }
        let other = env.path().join("other");
        std::fs::create_dir(&other).unwrap();
        env.jj(&other, &["git", "init", "--no-colocate"]);
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let ws = ctx
            .assess_workspace("obs", jujutsu::WorkspaceRoot::Resolved(&obs))
            .unwrap()
            .unwrap();
        (env, ctx, ws, other)
    }

    #[test]
    fn a_workspace_retargeted_between_scanned_files_is_refused() {
        let (_env, mut ctx, ws, other) = two_file_workspace();
        let control = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        assert_eq!(control.modified, ["a", "b"]);
        let pointer = ws.root().join(".jj/repo");
        ctx.set_phase_hook(move |n| {
            // Head, list, first disk descriptor, first file-show, second disk descriptor.
            if n == 4 {
                std::fs::remove_file(&pointer).unwrap();
                std::os::unix::fs::symlink(other.join(".jj/repo"), &pointer).unwrap();
            }
        });
        let error = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap_err();
        assert!(
            crate::workspace_link::is_identity_refusal(&error),
            "{error:#}"
        );
        assert!(
            format!("{error:#}").contains("different repository"),
            "{error:#}"
        );
        assert_eq!(
            ctx.proofs_taken(),
            5,
            "the second disk descriptor must refuse"
        );
    }

    #[test]
    fn a_workspace_retargeted_between_saved_files_is_refused() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let (_env, mut ctx, ws, other) = two_file_workspace();
        let preview = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        let dialog = UpdateStaleDiffDialog::new(&preview, &ws);
        let pointer = ws.root().join(".jj/repo");
        let first = ws.root().join(".ji/diffs/a");
        let changed = Arc::new(AtomicBool::new(false));
        let changed_hook = changed.clone();
        ctx.set_phase_hook(move |_| {
            if first.exists() && !changed_hook.swap(true, Ordering::SeqCst) {
                std::fs::remove_file(&pointer).unwrap();
                std::os::unix::fs::symlink(other.join(".jj/repo"), &pointer).unwrap();
            }
        });
        let error =
            save_all_diffs_inline(&ctx, &ws, &[], &preview.commit_id, &dialog.items).unwrap_err();
        assert!(
            changed.load(Ordering::SeqCst),
            "first artifact must be saved before the retarget"
        );
        assert!(
            crate::workspace_link::is_identity_refusal(&error),
            "{error:#}"
        );
        assert!(
            format!("{error:#}").contains("different repository"),
            "{error:#}"
        );
        assert!(ws.root().join(".ji/diffs/a").is_file());
        assert!(!ws.root().join(".ji/diffs/b").exists());
    }

    #[test]
    fn a_scan_keeps_one_commit_when_the_workspace_head_moves_between_files() {
        let (env, mut ctx, ws, _other) = two_file_workspace();
        let expected_commit = jujutsu::workspace_head_commit_id(&ctx, &ws).unwrap();
        // Prepare a second tree before the hook, without changing obs@.
        std::fs::write(ctx.root().join("b"), "disk edit\n").unwrap();
        env.jj(ctx.root(), &["status"]);
        let hook_env = env;
        let editor = ctx.root().to_path_buf();
        ctx.set_phase_hook(move |n| {
            if n == 4 {
                hook_env.jj(&editor, &["restore", "--from", "@", "--into", "obs@", "b"]);
            }
        });
        let diff = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        assert_eq!(diff.commit_id, expected_commit);
        assert_eq!(
            diff.modified,
            ["a", "b"],
            "the second file must still use the preview tree"
        );
        assert_ne!(
            jujutsu::workspace_head_commit_id(&ctx, &ws).unwrap(),
            expected_commit
        );
    }

    #[test]
    fn a_user_file_show_template_does_not_appear_in_a_saved_diff() {
        let (env, ctx, ws) = stale_repo();
        env.add_config("[templates]\nfile_show = '\"HEADER\\n\"'\n");
        let diff = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        assert!(diff.modified.contains(&"kept.txt".to_owned()));
        save_diff_inline(&ctx, &ws, &diff.commit_id, DiffKind::Modified, "kept.txt").unwrap();
        let saved = std::fs::read_to_string(ws.root().join(".ji/diffs/kept.txt")).unwrap();
        assert!(
            !saved.contains("HEADER"),
            "user template polluted the saved diff: {saved}"
        );
        assert!(saved.contains("-original\n"), "{saved}");
    }

    #[test]
    fn fileset_looking_names_are_scanned_and_saved_literally() {
        let (env, ctx, ws) = stale_repo();
        let names = [
            "glob:*.txt",
            "a\"quote.txt",
            "with spaces.txt",
            "-leading.txt",
        ];
        for name in names {
            std::fs::write(ws.root().join(name), format!("original {name}\n")).unwrap();
        }
        env.jj(ws.root(), &["status"]);
        let clean = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        assert_eq!(clean.modified, Vec::<String>::new());
        for name in names {
            std::fs::write(ws.root().join(name), format!("changed {name}\n")).unwrap();
        }
        let diff = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        assert_eq!(diff.modified.len(), names.len());
        for name in names {
            assert!(diff.modified.contains(&name.to_owned()));
            save_diff_inline(&ctx, &ws, &diff.commit_id, DiffKind::Modified, name).unwrap();
            let saved = std::fs::read_to_string(ws.root().join(".ji/diffs").join(name)).unwrap();
            assert_eq!(
                saved,
                format!(
                    "--- jj@/{name}\n+++ disk/{name}\n@@ -1,1 +1,1 @@\n-original {name}\n+changed {name}\n"
                )
            );
        }
    }

    #[test]
    fn a_materialized_file_conflict_still_exports_its_diff() {
        let (env, ctx, ws) = stale_repo();
        env.jj(ws.root(), &["describe", "--message", "left"]);
        let left = env.jj(
            ws.root(),
            &[
                "log",
                "--no-graph",
                "--revision",
                "@",
                "--template",
                "change_id",
            ],
        );
        env.jj(ws.root(), &["new", "@-", "--message", "right"]);
        std::fs::write(ws.root().join("kept.txt"), "right side\n").unwrap();
        env.jj(ws.root(), &["new", &left, "@"]);
        let entries = jujutsu::tracked_files(&ctx, &ws).unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry.path == "kept.txt" && entry.file_type == "conflict")
        );
        let path = ws.root().join("kept.txt");
        let materialized = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{materialized}recovered\n")).unwrap();
        let diff = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        assert_eq!(diff.modified, ["kept.txt"]);
        save_diff_inline(&ctx, &ws, &diff.commit_id, DiffKind::Modified, "kept.txt").unwrap();
        let saved = std::fs::read_to_string(ws.root().join(".ji/diffs/kept.txt")).unwrap();
        assert!(saved.contains("+recovered\n"), "{saved}");
        assert!(materialized.contains("right side\n"), "{materialized}");
        assert!(materialized.contains("changed on disk\n"), "{materialized}");
        for line in materialized.lines() {
            assert!(saved.contains(&format!("-{line}\n")), "{saved}");
        }
    }

    /// The dialog's save-all action writes one diff per changed file, of each kind.
    #[test]
    fn every_kind_of_stale_change_is_written_to_its_own_diff_file() {
        let (_env, ctx, ws) = stale_repo();

        let diff = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        let dialog = UpdateStaleDiffDialog::new(&diff, &ws);
        let saved = save_all_diffs_inline(&ctx, &ws, &[], &diff.commit_id, &dialog.items).unwrap();
        assert_eq!(saved.skipped, Vec::<String>::new());
        assert_eq!(
            saved.saved, 3,
            "one diff per changed file, of all three kinds"
        );

        let diffs = ws.root().join(".ji").join("diffs");
        let read = |name: &str| {
            std::fs::read_to_string(diffs.join(name))
                .unwrap_or_else(|e| panic!("{name} was not written: {e}"))
        };

        // Modified: jj's content on the `---` side, the disk's on `+++`.
        let modified = read("kept.txt");
        assert!(modified.contains("--- jj@/kept.txt"), "{modified}");
        assert!(modified.contains("-original"), "{modified}");
        assert!(modified.contains("+changed on disk"), "{modified}");

        // DiskOnly: everything added.
        let disk_only = read("extra.txt");
        assert!(disk_only.contains("+untracked"), "{disk_only}");
        assert!(!disk_only.contains("-untracked"), "{disk_only}");

        // JjOnly: everything removed: the content jj still has and the disk
        // does not, which is the half a user cannot recover from the disk.
        let jj_only = read("gone.txt");
        assert!(jj_only.contains("-removed later"), "{jj_only}");
    }

    /// `--path` can put a workspace at `.ji/diffs`, where a file of the same
    /// name may hold the only copy of someone's edit.
    #[test]
    fn saving_a_diff_does_not_overwrite_a_workspace_at_ji_diffs() {
        let (env, ctx, ws) = stale_repo();
        std::fs::create_dir(ws.root().join(".ji")).unwrap();
        let nested = ws.root().join(".ji/diffs");
        env.jj(
            ws.root(),
            &[
                "workspace",
                "add",
                "--name",
                "nested",
                nested.to_str().unwrap(),
            ],
        );
        std::fs::write(nested.join("notes.txt"), "unsaved work\n").unwrap();
        std::fs::write(ws.root().join("notes.txt"), "stale copy\n").unwrap();

        let diff = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        assert!(diff.disk_only.contains(&"notes.txt".into()), "{diff:?}");
        let result = save_diff_inline(&ctx, &ws, &diff.commit_id, DiffKind::DiskOnly, "notes.txt");

        assert_eq!(
            std::fs::read_to_string(nested.join("notes.txt")).unwrap(),
            "unsaved work\n"
        );
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains(".ji/diffs") && error.contains(".jj"),
            "{error}"
        );
    }

    /// Nothing to save writes nothing, and does not create the directory.
    #[test]
    fn a_clean_workspace_saves_no_diffs() {
        let env = TestEnv::new();
        let root = env.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        env.jj(&root, &["git", "init", "--no-colocate"]);
        std::fs::write(root.join("a.txt"), "content\n").unwrap();
        env.jj(&root, &["commit", "--message", "base"]);

        let root = std::fs::canonicalize(&root).unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &root,
            &root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let ws = jujutsu::assess_default_workspace(&ctx).unwrap();

        let diff = jujutsu::stale_workspace_diff(&ctx, &ws).unwrap();
        let dialog = UpdateStaleDiffDialog::new(&diff, &ws);
        let outcome =
            save_all_diffs_inline(&ctx, &ws, &[], &diff.commit_id, &dialog.items).unwrap();
        assert_eq!(outcome.saved, 0);
        assert_eq!(outcome.skipped, Vec::<String>::new());
        assert!(
            !root.join(".ji").join("diffs").exists(),
            "an empty save must not create the directory"
        );
    }

    #[test]
    fn update_stale_footers_list_save_keys_dimmed_until_the_diff() {
        let cyan = Style::default().fg(Color::Cyan).bold();
        let dim = Style::default().dim();
        let style_of = |footer: &Footer<'_>, content: &str| {
            footer
                .line()
                .spans
                .iter()
                .find(|span| span.content == content)
                .unwrap()
                .style
        };

        let idle = footer(UpdateStaleFooter::Idle);
        assert_eq!(
            idle.text(),
            "  y  update   d  diff   Enter  save diff   a  save all   Esc  cancel"
        );
        assert_eq!(idle.main().keys, "y");
        assert_eq!(style_of(&idle, "d"), cyan);
        assert_eq!(style_of(&idle, "Enter"), dim);
        assert_eq!(style_of(&idle, "a"), dim);

        let computing = footer(UpdateStaleFooter::Computing);
        assert_eq!(
            computing.text(),
            "  y  update   Enter  save diff   a  save all   Esc  cancel"
        );
        assert_eq!(style_of(&computing, "Enter"), dim);

        let diff = footer(UpdateStaleFooter::Diff);
        assert_eq!(diff.text(), computing.text());
        assert_eq!(style_of(&diff, "Enter"), cyan);
        assert_eq!(style_of(&diff, "a"), cyan);
    }
}
