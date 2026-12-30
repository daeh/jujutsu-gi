// Modules are declared in the library crate (src/lib.rs) and re-exported
// here so the binary and the xtask helper share one compilation. Declaring
// them in both crates would mint two distinct copies of each type (a
// bin-crate `Config` is not a lib-crate `Config`), so keep a single source.
use anyhow::{Context, bail};
use clap::Parser;
use std::io::IsTerminal;
use std::path::PathBuf;

use ji::cli::{ApprovalCommands, Cli, Commands, ConfigCommands, ShellCommands};
use ji::{
    approvals, commands, config, jujutsu, operations, shell, subprocess_log, text_utils, tui,
    workspace_link,
};

fn main() -> anyhow::Result<()> {
    // Dynamic shell completion. Capture the shell name before `try_complete`
    // strips $COMPLETE (clap removes it before invoking completers), then
    // handle any completion request fail-soft and before any jj/logger/cd-
    // directive work runs (so completion never snapshots or writes a directive).
    // `try_complete` (not `complete()`) so an engine error can't `e.exit()`.
    ji::completion::capture_shell(std::env::var("COMPLETE").ok());
    match clap_complete::env::CompleteEnv::with_factory(ji::cli::completion_command)
        .try_complete(std::env::args_os(), std::env::current_dir().ok().as_deref())
    {
        Ok(true) => return Ok(()), // completion handled
        Ok(false) => {}            // not a completion request — continue
        Err(_) => return Ok(()),   // swallow engine errors — clean no-op exit
    }

    let cli = Cli::parse();

    // Phase one of subprocess logging. `JI_LOG=<path>` opens now; `JI_LOG=1`
    // names a directory inside the current workspace, so it waits until
    // `commands::anchor` has something to prove that directory against.
    // Startup spawns no jj process just to locate a log file.
    subprocess_log::configure();

    // Every arm's `?` must reach the shared error handling below.
    let result = (|| match cli.command {
        None => tui::run(),

        Some(Commands::Switch { target }) => tui::switch(&target),

        Some(Commands::New {
            bookmark,
            revision,
            path,
            message,
            create_if_necessary,
            nested,
        }) => {
            if create_if_necessary {
                tui::create_or_switch(
                    &bookmark,
                    revision.as_deref(),
                    path.as_deref(),
                    message.as_deref(),
                )
            } else {
                let destination = if nested {
                    commands::create::Destination::Nested
                } else {
                    commands::create::Destination::from_override(path.as_deref())
                };
                tui::create(
                    &bookmark,
                    revision.as_deref(),
                    destination,
                    message.as_deref(),
                )
            }
        }

        Some(Commands::Close {
            target,
            source,
            method,
            delete_files,
        }) => {
            // Validate: target required for non-disposal methods.
            let needs_target = !matches!(
                method,
                commands::types::CloseMethod::Detach | commands::types::CloseMethod::Abandon
            );
            if needs_target && target.is_none() && source.is_none() {
                bail!("target workspace is required for --method {method:?}");
            }

            // Anchor once, here, before anything reads the repository. Nothing
            // below re-anchors.
            let ctx = commands::anchor()?;
            let _lock = commands::repo_lock::RepoLock::acquire(&ctx, false)?;
            let repo_root = ctx.root().to_path_buf();
            let cfg = config::load_config(&ctx)?;
            let repo_name = config::resolve_repo_name(&cfg, &repo_root);
            // First list only resolves names/paths (snapshot-stable).
            let workspaces = jujutsu::list_workspaces(&ctx)?;

            let (src_name, src_path, tgt_name, tgt_path) =
                resolve_src_tgt(&ctx, &workspaces, source.as_deref(), target.as_deref())?;

            // Guard (mirrors the TUI's `ws.name == "default"` block): closing the default
            // workspace would gut the repo and remove the rescue target (repo_root).
            if src_name == "default" {
                bail!("refusing to close the default workspace");
            }
            if needs_target {
                refuse_same_workspace(&src_name, &tgt_name)?;
            }
            // Capture the launch cwd before close/removal. Close decides whether
            // it is closing the current workspace by identity before the forget.
            //
            // Both `cd` operands are retained here because `apply_close_cd` runs
            // after the close has deleted directories; capturing them then would
            // retain whatever is at those pathnames by that point. A capture
            // failure aborts before anything is mutated.
            let shell_cwd = std::env::current_dir().context("get current directory")?;
            let cd_origin = workspace_link::RetainedDir::capture(&shell_cwd)
                .context("retaining the directory ji was launched from")?;
            // The safety destination comes from the anchor rather than a fresh
            // capture: capturing re-reads the path, so a root replaced since
            // anchoring would be frozen into the guard. No I/O, so it cannot fail.
            let cd_safety = ctx.retained_root();

            // Entry snapshot (conditional) of the workspaces this method
            // consumes, before gathering param state: `revisions` and
            // `target_change_id` below must reflect post-snapshot reality.
            let mut required: Vec<(&str, jujutsu::WorkspaceRoot<'_>)> =
                vec![(&src_name, jujutsu::WorkspaceRoot::Resolved(&src_path))];
            if needs_target {
                required.push((&tgt_name, jujutsu::WorkspaceRoot::Resolved(&tgt_path)));
            }
            commands::snapshot_workspaces(&ctx, &required)?;

            // Re-list post-snapshot: the snapshot may have folded pending
            // edits into a workspace's @ (emptiness, revision data).
            let workspaces = jujutsu::list_workspaces(&ctx)?;

            let src_ws = workspaces.iter().find(|w| w.name == src_name);
            let revisions = commands::close::abandonable_revisions(
                &src_name,
                workspaces
                    .iter()
                    .map(|w| (w.name.as_str(), w.revisions.as_slice())),
            );

            let params = commands::close::CloseParams {
                ctx: &ctx,
                source_name: &src_name,
                source_path: &src_path,
                target_name: &tgt_name,
                target_path: &tgt_path,
                target_change_id: &src_ws
                    .and_then(|_| workspaces.iter().find(|w| w.name == tgt_name))
                    .map(|w| w.change_id.clone())
                    .unwrap_or_default(),
                method,
                delete_files,
                bookmark_action: commands::types::BookmarkAction::NoAction,
                bookmarks: Vec::new(),
                revisions: &revisions,
                workspace_path_template: &cfg.workspace_path,
                repo_name: &repo_name,
                author: cfg.ji_author.as_deref(),
                preserve_finder_xattrs: cfg.preserve_finder_xattrs,
            };

            if delete_files {
                // The check reads the whole directory, which can take seconds.
                eprintln!("(ji)::checking {} for other workspaces", src_path.display());
            }
            let result = commands::close::close(&params)?;

            let had_post_errors = !result.post_errors.is_empty();
            if had_post_errors {
                eprintln!(
                    "{}",
                    commands::types::format_post_close_errors(&src_name, &result.post_errors)
                );
            }
            if !result.warnings.is_empty() {
                eprintln!("{}", commands::types::format_warnings(&result.warnings));
            }
            if !result.stale_warnings.is_empty() {
                eprintln!("(ji)::stale: {}", result.stale_warnings.join(", "));
            }
            let mut remove_failed = false;
            if let Some(pending) = result.pending_remove_path {
                let shown = pending.operational_path().display();
                eprintln!("(ji)::removing {shown}");
                // Checked again immediately before the recursive delete: close
                // retained this directory before its own mutations, and the
                // pathname on its own cannot say whether it still leads there,
                // or whether another workspace is in it by now.
                match commands::removal::remove_workspace_files(&ctx, &pending) {
                    workspace_link::GuardedRemoval::Removed => {}
                    workspace_link::GuardedRemoval::NothingToRemove => {
                        eprintln!("(ji)::removing skipped: {shown} was already gone");
                    }
                    workspace_link::GuardedRemoval::Refused(why) => {
                        eprintln!(
                            "(ji)::removing refused: workspace {} was closed, but {shown} was not \
                             removed: {why}",
                            approvals::render_line(&src_name)
                        );
                        remove_failed = true;
                    }
                }
            }

            // If we closed the current workspace, cd to the repo root: rescue (loud +
            // non-zero) if the launch cwd no longer exists, benign hint otherwise.
            // This runs before any exit below: leaving the shell in a deleted
            // directory would be a worse outcome than the failure being reported.
            if result.closes_current {
                shell::apply_close_cd(&cd_origin, &cd_safety)?;
            }

            if had_post_errors || remove_failed {
                std::process::exit(1);
            }

            Ok(())
        }

        Some(Commands::Transfer {
            target,
            source,
            method,
        }) => {
            // Anchor once, here, before anything reads the repository. Nothing
            // below re-anchors.
            let ctx = commands::anchor()?;
            let _lock = commands::repo_lock::RepoLock::acquire(&ctx, false)?;
            let repo_root = ctx.root().to_path_buf();
            let cfg = config::load_config(&ctx)?;
            let repo_name = config::resolve_repo_name(&cfg, &repo_root);
            // First list only resolves names/paths (snapshot-stable).
            let workspaces = jujutsu::list_workspaces(&ctx)?;

            let (src_name, src_path, tgt_name, tgt_path) =
                resolve_src_tgt(&ctx, &workspaces, source.as_deref(), target.as_deref())?;
            refuse_same_workspace(&src_name, &tgt_name)?;

            // Entry snapshot (conditional): every transfer method consumes
            // both workspaces. Runs before param state is gathered.
            commands::snapshot_workspaces(
                &ctx,
                &[
                    (
                        src_name.as_str(),
                        jujutsu::WorkspaceRoot::Resolved(&src_path),
                    ),
                    (
                        tgt_name.as_str(),
                        jujutsu::WorkspaceRoot::Resolved(&tgt_path),
                    ),
                ],
            )?;

            let params = commands::transfer::TransferParams {
                ctx: &ctx,
                source_name: &src_name,
                source_path: &src_path,
                target_name: &tgt_name,
                target_path: &tgt_path,
                method,
                workspace_path_template: &cfg.workspace_path,
                repo_name: &repo_name,
                author: cfg.ji_author.as_deref(),
                preserve_finder_xattrs: cfg.preserve_finder_xattrs,
            };

            let result = commands::transfer::transfer(&params)?;

            let had_post_errors = !result.post_errors.is_empty();
            for error in &result.post_errors {
                eprintln!("(ji)::error: {}", error.display_block());
            }
            if !result.warnings.is_empty() {
                eprintln!("{}", commands::types::format_warnings(&result.warnings));
            }
            if !result.stale_warnings.is_empty() {
                eprintln!("(ji)::stale: {}", result.stale_warnings.join(", "));
            }

            if had_post_errors {
                std::process::exit(1);
            }

            Ok(())
        }

        Some(Commands::Sync { target, source }) => {
            // Anchor once, here, before anything reads the repository.
            let ctx = commands::anchor()?;
            let _lock = commands::repo_lock::RepoLock::acquire(&ctx, false)?;
            let repo_root = ctx.root().to_path_buf();
            let cfg = config::load_config(&ctx)?;
            let repo_name = config::resolve_repo_name(&cfg, &repo_root);
            let workspaces = jujutsu::list_workspaces(&ctx)?;

            let (src_name, src_path, tgt_name, tgt_path) =
                resolve_src_tgt(&ctx, &workspaces, source.as_deref(), target.as_deref())?;

            // Entry snapshot (conditional): sync consumes both workspaces.
            // Must precede the mode detection inside `sync` so pending
            // on-disk edits are visible to it.
            commands::snapshot_workspaces(
                &ctx,
                &[
                    (
                        src_name.as_str(),
                        jujutsu::WorkspaceRoot::Resolved(&src_path),
                    ),
                    (
                        tgt_name.as_str(),
                        jujutsu::WorkspaceRoot::Resolved(&tgt_path),
                    ),
                ],
            )?;

            let outcome = commands::sync::sync(&commands::sync::SyncParams {
                ctx: &ctx,
                source_name: &src_name,
                source_path: &src_path,
                target_name: &tgt_name,
                target_path: &tgt_path,
                workspace_path_template: &cfg.workspace_path,
                repo_name: &repo_name,
                author: cfg.ji_author.as_deref(),
                preserve_finder_xattrs: cfg.preserve_finder_xattrs,
            })?;

            let sync_failed = match outcome {
                operations::SyncOutcome::AlreadyInSync {
                    warnings,
                    post_errors,
                } => {
                    eprintln!("(ji)::sync already in sync");
                    for w in &warnings {
                        eprintln!("(ji)::sync warning: {w}");
                    }
                    // Reachable here too: the protection phase and the
                    // Finder-metadata restore ran even though the sync mutated
                    // nothing.
                    for e in &post_errors {
                        eprintln!("(ji)::error: {}", e.display_block());
                    }
                    !post_errors.is_empty()
                }
                operations::SyncOutcome::Done {
                    warnings,
                    post_errors,
                    merge_id: _,
                } => {
                    for w in &warnings {
                        eprintln!("(ji)::sync warning: {w}");
                    }
                    for e in &post_errors {
                        eprintln!("(ji)::error: {}", e.display_block());
                    }
                    !post_errors.is_empty()
                }
            };

            if sync_failed {
                std::process::exit(1);
            }

            Ok(())
        }

        Some(Commands::Ls) => cmd_ls(),
        Some(Commands::Init) => cmd_init(),
        Some(Commands::Config { command }) => match command {
            // `ji config init` is an alias of `ji init`; route through the
            // same handler so behavior can't diverge.
            ConfigCommands::Init => cmd_init(),
            ConfigCommands::Shell {
                command: ShellCommands::Init { shell: sh },
            } => {
                let sh = sh.map_or_else(shell::detect_shell, Ok)?;
                shell::print_init(&sh)
            }
            ConfigCommands::Shell {
                command:
                    ShellCommands::Install {
                        shell: sh,
                        all,
                        dry_run,
                        force,
                        yes,
                    },
            } => {
                let env = shell::ShellEnv::from_process_env()?;
                // Interactivity is decided at the CLI boundary: prompt only on a TTY and
                // when --yes wasn't passed. The library install() stays non-interactive.
                let interactive = !yes && std::io::stdin().is_terminal();
                let opts = shell::InstallOpts {
                    dry_run,
                    force,
                    interactive,
                };
                if all {
                    shell::install_all(&env, opts)
                } else {
                    let sh = sh.map_or_else(shell::detect_shell, Ok)?;
                    shell::install(&env, &sh, opts)
                }
            }
            ConfigCommands::Shell {
                command:
                    ShellCommands::Uninstall {
                        shell: sh,
                        dry_run,
                        force,
                    },
            } => {
                let sh = sh.map_or_else(shell::detect_shell, Ok)?;
                let env = shell::ShellEnv::from_process_env()?;
                let opts = shell::UninstallOpts { dry_run, force };
                shell::uninstall(&env, &sh, opts)
            }
            ConfigCommands::Shell {
                command: ShellCommands::Status { shell: sh },
            } => {
                let env = shell::ShellEnv::from_process_env()?;
                shell::status(&env, sh.as_deref())
            }
            ConfigCommands::Approvals {
                command: ApprovalCommands::List,
            } => cmd_approvals_list(),
            ConfigCommands::Approvals {
                command: ApprovalCommands::Add { configured: _, yes },
            } => cmd_approvals_add(yes),
            ConfigCommands::Approvals {
                command: ApprovalCommands::Remove { identity },
            } => cmd_approvals_remove(&identity),
        },
    })();

    if let Err(ref e) = result {
        // A failed creation carries a `CreateFailureReport`, whose `Display`
        // leads with the trigger's own context chain. When the trigger is a
        // stale working copy that chain contains jj's stale wording, so the
        // substring test below would match and replace the whole report with
        // one generic line, losing the only account of what the unwind put
        // back and what it left behind. A report-carrying error therefore skips
        // the substring test.
        let carries_unwind_report = e
            .downcast_ref::<commands::create_unwind::CreateFailureReport>()
            .is_some();
        let carries_stale_refusal = e
            .downcast_ref::<commands::StaleInvolvedWorkspace>()
            .is_some();
        if !carries_unwind_report && !carries_stale_refusal && jujutsu::is_stale_error(e) {
            eprintln!(
                "(ji)::stale working copy is stale — another tool modified the repo.\n\
                 Fix with: jj workspace update-stale"
            );
            std::process::exit(1);
        }
        if shell::is_cd_not_applied(e) || tui::is_already_reported(e) {
            // The reason-aware note / rescue escape was already printed; exit non-zero
            // quietly (no anyhow `Error:` dump).
            std::process::exit(1);
        }
    }
    result
}

/// Resolve source and target workspace names/paths from CLI arguments.
///
/// - Without `--source`: source = current workspace (cwd), target = positional.
/// - With `--source`: both looked up by name from workspace list.
///
/// The current workspace comes from the anchored context, not from a fresh
/// `jj workspace root`: callers want what it was when this operation anchored,
/// not what it is now. Asking again would also bypass both identity guards,
/// since the bootstrap builder is reserved for initial discovery.
fn resolve_src_tgt(
    ctx: &workspace_link::RepoContext,
    workspaces: &[jujutsu::Workspace],
    source: Option<&str>,
    target: Option<&str>,
) -> anyhow::Result<(String, PathBuf, String, PathBuf)> {
    let find_ws = |name: &str| -> anyhow::Result<(String, PathBuf)> {
        let ws = workspaces
            .iter()
            .find(|w| w.name == name)
            .with_context(|| format!("workspace '{name}' not found"))?;
        Ok((ws.name.clone(), ws.path.clone()))
    };

    let (src_name, src_path) = if let Some(src) = source {
        find_ws(src)?
    } else {
        let index = match ctx.match_current_root(workspaces.iter().map(|ws| ws.path.as_path())) {
            workspace_link::CurrentMatch::One(index) => index,
            workspace_link::CurrentMatch::NoMatch { unresolvable } if unresolvable.is_empty() => {
                bail!("current directory is not a jj workspace");
            }
            workspace_link::CurrentMatch::NoMatch { unresolvable } => {
                let roots = unresolvable
                    .iter()
                    .map(|root| {
                        format!(
                            "{}: {}",
                            approvals::render_path(&root.root),
                            approvals::render_line(&root.error)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                bail!("cannot identify the current workspace: {roots}");
            }
            workspace_link::CurrentMatch::Ambiguous(indices) => {
                let names = indices
                    .iter()
                    .map(|&i| approvals::render_line(&workspaces[i].name))
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!("current workspace matches multiple registered workspaces: {names}");
            }
        };
        let src_ws = &workspaces[index];
        (src_ws.name.clone(), src_ws.path.clone())
    };

    let (tgt_name, tgt_path) = if let Some(tgt) = target {
        find_ws(tgt)?
    } else {
        // No target specified: use the repo root's default workspace.
        let default_ws = workspaces
            .iter()
            .find(|w| w.path == *ctx.root())
            .context("no target workspace specified and no default workspace found")?;
        (default_ws.name.clone(), default_ws.path.clone())
    };

    Ok((src_name, src_path, tgt_name, tgt_path))
}

/// A workspace cannot be moved into itself. `sync` needs no such check: with
/// itself, a workspace is already in sync.
fn refuse_same_workspace(source: &str, target: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        source != target,
        "source and target are the same workspace: {}",
        approvals::render_line(source)
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Hook approvals
// ---------------------------------------------------------------------------

/// `ji config approvals list`: the audit surface.
///
/// A global-store operation: it needs no repository and no configuration, which
/// is why it prints identities rather than resolving one. Templates are
/// rendered with control characters defused, since they come from files ji did
/// not write.
fn cmd_approvals_list() -> anyhow::Result<()> {
    let path = approvals::store_path()?;
    let approvals = approvals::load(&path)?;
    let mut any = false;
    for (identity, templates) in approvals.entries() {
        any = true;
        println!("{}", approvals::render_line(identity));
        for template in templates {
            let mut lines = approvals::render_template(template).into_iter();
            println!("  - {}", lines.next().unwrap_or_default());
            for line in lines {
                println!("    {line}");
            }
        }
    }
    if !any {
        println!("no hook commands are approved (store: {})", path.display());
    }
    Ok(())
}

/// `ji config approvals add --configured [--yes]`.
///
/// Re-reads this repository's configured batch and shows it. There is no
/// free-form template argument, because hook templates are multiline and
/// shell-sensitive, and a template retyped at a shell prompt is not the one
/// that would run.
fn cmd_approvals_add(yes: bool) -> anyhow::Result<()> {
    // Anchored, like every other repository-touching entry point, so a
    // repoint that anchoring can observe is refused. This does not make the
    // working directory trustworthy afterwards: `RepoContext::discover` names
    // two residual windows it cannot close.
    let ctx = commands::anchor()?;
    let config = config::load_config(&ctx)?;
    let configured = approvals::configured_hooks(&config);
    if configured.is_empty() {
        println!("this repository configures no hooks, so there is nothing to approve");
        return Ok(());
    }

    let identity = approvals::repo_identity(&ctx)?;
    let path = approvals::store_path()?;
    let stored = approvals::load(&path)?;
    let approvals::Gate::NeedsApproval { unapproved, .. } =
        approvals::gate(&config, &identity, &stored)
    else {
        println!(
            "every configured hook command is already approved for {}",
            approvals::render_line(&identity)
        );
        return Ok(());
    };

    if !yes {
        anyhow::ensure!(
            approvals::can_prompt(),
            "no terminal to prompt on; re-run with --yes to approve this repository's \
             configured hook commands without prompting"
        );
        anyhow::ensure!(
            approvals::prompt_for_approval(&identity, &unapproved)?,
            "not approved; nothing was stored"
        );
    }

    let templates: Vec<String> = unapproved.into_iter().map(|c| c.template).collect();
    if let Some(warning) = approvals::persist(&identity, &templates, &path) {
        eprintln!("(ji)::warning: {warning}");
        return Ok(());
    }
    println!(
        "approved {} hook command(s) for {}",
        templates.len(),
        approvals::render_line(&identity)
    );
    Ok(())
}

/// `ji config approvals remove <IDENTITY>`: withdraw one repository's approvals.
///
/// Per repository, not per template: batch approval is the unit the user
/// reasons about, and it is the unit that was granted.
fn cmd_approvals_remove(identity: &str) -> anyhow::Result<()> {
    let path = approvals::store_path()?;
    let mut removed = false;
    approvals::update(&path, |a| removed = a.remove(identity))?;
    if removed {
        println!(
            "removed the approvals for {}",
            approvals::render_line(identity)
        );
    } else {
        println!(
            "no approvals were stored for {}",
            approvals::render_line(identity)
        );
    }
    Ok(())
}

fn cmd_init() -> anyhow::Result<()> {
    // Write to the default workspace root, where config is loaded from, so
    // the template lands where `ji` will read it regardless of which
    // workspace the command is invoked from.
    //
    // Anchored rather than bootstrapped: `ctx.root()` is cross-checked against
    // the workspace this was invoked from rather than taken on trust from
    // `jj workspace root`, so a repoint that anchoring can observe is refused.
    let ctx = commands::anchor()?;
    config::create_config(&ctx)
}

fn cmd_ls() -> anyhow::Result<()> {
    // `ls` reads the repository, so it anchors like every other repo-root
    // caller: it refuses in a working directory whose workspace no longer
    // belongs to the repository it names, rather than describing whichever
    // repository the path happens to reach.
    let ctx = commands::anchor()?;
    let mut workspaces = jujutsu::list_workspaces(&ctx)?;
    let current = ctx.match_current_root(workspaces.iter().map(|ws| ws.path.as_path()));
    for (index, ws) in workspaces.iter_mut().enumerate() {
        ws.is_current = current == workspace_link::CurrentMatch::One(index);
    }

    for ws in &workspaces {
        let gutter = if ws.is_current { "@" } else { "+" };
        let short_id = if ws.change_id.len() > 8 {
            &ws.change_id[..8]
        } else {
            &ws.change_id
        };

        let mut bm_parts: Vec<String> = Vec::new();
        for (bm, _) in &ws.bookmarks_at_head {
            bm_parts.push(bm.clone());
        }
        for (bm, _) in &ws.bookmarks_behind {
            bm_parts.push(format!("({bm})"));
        }
        let bookmarks = bm_parts.join(", ");

        let desc = text_utils::workspace_description_column(&ws.description);
        let desc = text_utils::truncate_end(&desc, 60);

        println!(
            "{gutter} {:<20} {:<10} {:<20} {}",
            ws.name, short_id, bookmarks, desc
        );
    }
    Ok(())
}
