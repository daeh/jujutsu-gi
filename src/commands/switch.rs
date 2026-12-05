use anyhow::{Result, bail};

use crate::jujutsu;
use crate::workspace_link::{RepoContext, SwitchTarget};

/// Find the workspace matching `target` and return it as a `cd` destination.
///
/// Matches against workspace name, change ID prefix, and bookmarks. Errors if
/// no match or ambiguous.
///
/// The destination is a [`SwitchTarget`], not a bare path: `switch` selects,
/// and the shell `cd` happens later (on the TUI route, after the event loop
/// has exited), so the directory has to carry the identity that
/// [`RepoContext::revalidate_switch_target`] compares against before the
/// directive is written.
///
/// The root-state check runs here at selection time and again at revalidation.
/// A broken-but-present workspace is a legitimate destination: nothing is run
/// there, and it is where the user has to go to repair it. Only a destination
/// ji has no usable path for is refused, and that includes a recorded root that
/// is present but cannot be resolved.
pub fn switch(ctx: &RepoContext, target: &str) -> Result<SwitchTarget> {
    let workspaces = jujutsu::list_workspaces(ctx)?;

    let matches: Vec<&jujutsu::Workspace> = workspaces
        .iter()
        .filter(|ws| {
            ws.name == target
                || ws.change_id.starts_with(target)
                || ws.bookmarks_at_head.iter().any(|(b, _)| b == target)
                || ws.bookmarks_behind.iter().any(|(b, _)| b == target)
        })
        .collect();

    match matches.len() {
        0 => bail!("no workspace matching '{target}'"),
        1 => match ctx.select_switch_target(&matches[0].name, matches[0].root_state()?)? {
            Ok(selected) => Ok(selected),
            Err(refusal) => bail!("{refusal}"),
        },
        _ => {
            let names: Vec<&str> = matches.iter().map(|ws| ws.name.as_str()).collect();
            bail!("ambiguous target '{target}': matches {}", names.join(", "))
        }
    }
}
