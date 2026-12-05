//! Dynamic shell-completion providers for `ji`.
//!
//! Driven by `clap_complete`'s `unstable-dynamic` engine: at completion time the
//! binary runs `CompleteEnv::try_complete` (see `main`), which invokes these
//! completers. Each reads live jj state through one non-mutating,
//! bounded-timeout subprocess and is fail-soft: any error yields no
//! candidates, never an error at the prompt.

use std::ffi::OsStr;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use clap_complete::engine::{ArgValueCompleter, CompletionCandidate};

use crate::jujutsu::{self, CompletionWorkspace};
use crate::text_utils::relative_time_short;

/// Shell name captured in `main` before `CompleteEnv::try_complete` strips the
/// `COMPLETE` env var (clap removes it before invoking completers, so a
/// completer can't read it directly). Normalized like clap: `COMPLETE` may be a
/// path such as `/bin/bash`, so take the file stem and lowercase it.
static SHELL: OnceLock<Option<String>> = OnceLock::new();

/// Record the active completion shell. Call once, in `main`, before
/// `try_complete`. Idempotent: later calls are ignored.
pub fn capture_shell(raw: Option<String>) {
    let normalized = raw.map(|s| {
        Path::new(&s).file_stem().map_or_else(
            || s.clone(),
            |stem| stem.to_string_lossy().to_ascii_lowercase(),
        )
    });
    let _ = SHELL.set(normalized);
}

/// Whether the active completion shell is bash. bash's dynamic completion does
/// not prefix-filter candidate values, so bash candidates are filtered in the
/// completer; zsh/fish do their own substring/fuzzy matching and receive the
/// full list (matching worktrunk).
fn is_bash() -> bool {
    SHELL.get().and_then(Clone::clone).as_deref() == Some("bash")
}

/// Current epoch seconds (UTC), or 0 if the clock predates the epoch.
fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Annotated workspace candidates: each workspace name with help
/// `(<reltime>)[<sym>]`, where `<sym>` is `*` (current) or `x` (orphaned), and
/// the brackets are omitted when neither applies. Sorted non-orphaned first,
/// then most-recently-touched, then name; `display_order` carries that order
/// through clap's engine. `current` is the token being completed.
fn workspace_candidates(current: &OsStr) -> Vec<CompletionCandidate> {
    let token = current.to_string_lossy();
    if token.starts_with('-') {
        return Vec::new(); // completing a flag, not a workspace
    }
    let Ok(workspaces) = jujutsu::completion_workspaces() else {
        return Vec::new(); // fail-soft
    };
    render_workspace_candidates(workspaces, now_secs(), is_bash(), &token)
}

/// Classify (current / orphaned), sort (non-orphaned first, then most-recently-
/// touched, then name), bash-only prefix-filter, and format each workspace as a
/// candidate with `(<reltime>)[<sym>]` help and engine `display_order`. Split
/// from the jj fetch so the pure logic is unit-testable.
///
/// "Current" is jj's answer, not a path comparison. The current workspace is
/// never orphaned: jj loaded it from cwd, so it is usable even when its
/// recorded root no longer exists (the directory was moved).
fn render_workspace_candidates(
    workspaces: Vec<CompletionWorkspace>,
    now: i64,
    bash: bool,
    token: &str,
) -> Vec<CompletionCandidate> {
    // (workspace, is_current, is_orphaned)
    let mut rows: Vec<(CompletionWorkspace, bool, bool)> = workspaces
        .into_iter()
        .map(|ws| {
            let is_current = ws.is_current;
            let is_orphaned = !is_current && ws.root.as_deref().is_none_or(|root| !root.exists());
            (ws, is_current, is_orphaned)
        })
        .collect();

    // non-orphaned before orphaned (false < true); then last_touched desc; name asc.
    rows.sort_by(|a, b| {
        a.2.cmp(&b.2)
            .then_with(|| b.0.last_touched.cmp(&a.0.last_touched))
            .then_with(|| a.0.name.cmp(&b.0.name))
    });

    rows.into_iter()
        .filter(|(ws, _, _)| !bash || ws.name.starts_with(token))
        .enumerate()
        .map(|(i, (ws, is_current, is_orphaned))| {
            let reltime = ws
                .last_touched
                .map_or_else(|| "?".to_string(), |t| relative_time_short(t, now));
            let sym = if is_current {
                "[*]"
            } else if is_orphaned {
                "[x]"
            } else {
                ""
            };
            CompletionCandidate::new(ws.name.as_str())
                .help(Some(format!("({reltime}){sym}").into()))
                .display_order(Some(i))
        })
        .collect()
}

/// Existing local bookmark names, annotated with `(<reltime>)`, for
/// `ji new <bookmark>` (novel names remain free-form). No `*`/`x`; those are
/// workspace states.
fn new_bookmark_candidates(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    if cur.starts_with('-') {
        return Vec::new();
    }
    let Ok(mut bookmarks) = jujutsu::completion_local_bookmarks() else {
        return Vec::new();
    };
    let now = now_secs();
    let bash = is_bash();
    // most-recently-touched first, then name.
    bookmarks.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    bookmarks
        .into_iter()
        .filter(|(name, _)| !bash || name.starts_with(&*cur))
        .enumerate()
        .map(|(i, (name, ts))| {
            let help = ts.map(|t| format!("({})", relative_time_short(t, now)));
            CompletionCandidate::new(name)
                .help(help.map(Into::into))
                .display_order(Some(i))
        })
        .collect()
}

/// Completer for workspace-target args (`switch`/`close`/`transfer`/`sync` and
/// their `--source` flags).
pub fn workspace_completer() -> ArgValueCompleter {
    ArgValueCompleter::new(workspace_candidates)
}

/// Completer for `ji new <bookmark>` (existing local bookmarks).
pub fn new_bookmark_completer() -> ArgValueCompleter {
    ArgValueCompleter::new(new_bookmark_candidates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ws(name: &str, root: Option<&str>, last: Option<i64>) -> CompletionWorkspace {
        CompletionWorkspace {
            name: name.to_string(),
            root: root.map(PathBuf::from),
            last_touched: last,
            is_current: false,
        }
    }

    /// Render to (value, help, `display_order`) triples for assertions.
    fn render(
        wss: Vec<CompletionWorkspace>,
        current: Option<&str>,
        bash: bool,
        token: &str,
    ) -> Vec<(String, String, Option<usize>)> {
        let wss = wss
            .into_iter()
            .map(|mut ws| {
                ws.is_current = current == Some(ws.name.as_str());
                ws
            })
            .collect();
        render_workspace_candidates(wss, 1_000_000, bash, token)
            .into_iter()
            .map(|c| {
                (
                    c.get_value().to_string_lossy().into_owned(),
                    c.get_help().map(ToString::to_string).unwrap_or_default(),
                    c.get_display_order(),
                )
            })
            .collect()
    }

    #[test]
    fn sort_symbols_and_display_order() {
        let now = 1_000_000;
        let wss = vec![
            ws("alpha", Some("/"), Some(now - 7200)), // 2h, exists
            ws("bravo", Some("/"), Some(now - 3600)), // 1h, exists, current
            ws("gone", None, Some(now - 86_400)),     // orphaned (root None), 1d
        ];
        let out = render(wss, Some("bravo"), false, "");
        // non-orphaned first by recency desc, then orphaned last.
        let names: Vec<&str> = out.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, ["bravo", "alpha", "gone"]);
        assert_eq!(out[0].1, "(1h)[*]"); // current
        assert_eq!(out[1].1, "(2h)"); // normal — brackets omitted
        assert_eq!(out[2].1, "(1d)[x]"); // orphaned
        // display_order strictly increasing from 0 (engine preserves our order).
        let orders: Vec<usize> = out.iter().map(|(_, _, d)| d.unwrap()).collect();
        assert_eq!(orders, [0, 1, 2]);
    }

    #[test]
    fn bash_prefix_filters_zsh_fish_do_not() {
        let now = 1_000_000;
        let make = || {
            vec![
                ws("main", Some("/"), Some(now - 10)),
                ws("maint", Some("/"), Some(now - 20)),
                ws("other", Some("/"), Some(now - 5)),
            ]
        };
        // bash filters to the typed prefix, inside the completer.
        let bash: Vec<String> = render(make(), None, true, "mai")
            .into_iter()
            .map(|(n, _, _)| n)
            .collect();
        assert_eq!(bash, ["main", "maint"]);
        // zsh/fish receive all candidates (they do their own matching).
        assert_eq!(render(make(), None, false, "mai").len(), 3);
    }

    /// A moved current workspace has no existing recorded root, but jj loaded
    /// it, so it is current and sorts with the usable ones, not the orphans.
    #[test]
    fn a_current_workspace_is_never_orphaned() {
        let now = 1_000_000;
        let wss = vec![
            ws("gone", None, Some(now - 10)),
            ws("moved", Some("/nonexistent/ji-moved"), Some(now - 86_400)),
            ws("alpha", Some("/"), Some(now - 3600)),
        ];
        let out = render(wss, Some("moved"), false, "");
        let names: Vec<&str> = out.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, ["alpha", "moved", "gone"]);
        assert_eq!(out[1].1, "(1d)[*]");
        assert_eq!(out[2].1, "(now)[x]");
    }
}
