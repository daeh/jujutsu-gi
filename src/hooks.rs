use anyhow::{Context, Result};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::jujutsu;
use crate::workspace_link::{AssessedWorkspace, RepoContext};

/// Template variables available in hook commands.
pub type HookVars = BTreeMap<String, String>;

/// Variables valid in `workspace-path` templates (knowable before workspace creation).
pub const PATH_VARS: &[&str] = &["home", "repo", "bookmark", "default_workspace_path"];

/// Variables valid in hook commands and file templates (available after workspace creation).
pub const HOOK_VARS: &[&str] = &[
    "home",
    "repo",
    "bookmark",
    "workspace_path",
    "default_workspace_path",
    "workspace_name",
    "change_id",
];

// ---------------------------------------------------------------------------
// Template expansion
// ---------------------------------------------------------------------------

/// How a substituted value is escaped, mirroring worktrunk's `ShellEscapeMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeMode {
    /// Substitute verbatim. For file templates and `workspace-path`, which are
    /// never spliced into a command line.
    Literal,
    /// Quote each substitution as a shell word for `sh -c`.
    Posix,
}

/// Expand `{{ var }}` placeholders, escaping each substituted value per `mode`.
///
/// In `Posix` mode, put placeholders in unquoted argument positions, including
/// next to literal text such as `--dir={{ workspace_path }}`. The shell ji
/// invokes receives the value as one word. Inside user-written quotes or
/// when re-parsing a word, use the quoted `JI_*` variable at the final depth.
///
/// Substituted values are never rescanned: a value that itself contains
/// `{{ … }}`-looking text is emitted as-is rather than expanded again. Only an
/// exact `{{ name }}` naming a known variable is replaced; unknown, unclosed,
/// and differently-spaced placeholders are left verbatim.
///
/// # Errors
/// `Posix` rejects a NUL in the command or a value it substitutes. The hook
/// runners also check the environment, including variables unused here.
pub fn expand_with(cmd: &str, vars: &HookVars, mode: EscapeMode) -> Result<String> {
    match mode {
        EscapeMode::Literal => Ok(expand(cmd, vars)),
        EscapeMode::Posix => {
            anyhow::ensure!(!cmd.contains('\0'), "hook command contains a NUL byte");
            substitute(cmd, vars, |name, value| {
                shlex::try_quote(value)
                    .with_context(|| format!("cannot quote hook variable {name}"))
            })
        }
    }
}

/// Verbatim expansion, for file templates and `workspace-path`.
pub fn expand(cmd: &str, vars: &HookVars) -> String {
    let Ok(text) = substitute(cmd, vars, |_, value| {
        Ok::<_, Infallible>(Cow::Borrowed(value))
    });
    text
}

fn substitute<'a, E>(
    cmd: &str,
    vars: &'a HookVars,
    render: impl Fn(&str, &'a str) -> Result<Cow<'a, str>, E>,
) -> Result<String, E> {
    const OPEN: &str = "{{ ";
    const CLOSE: &str = " }}";

    let mut out = String::with_capacity(cmd.len());
    let mut rest = cmd;
    // Scans left to right, appending to `out` and never re-reading it, which is
    // what keeps a substituted value from being expanded a second time.
    while let Some(open) = rest.find(OPEN) {
        let (before, at_open) = rest.split_at(open);
        out.push_str(before);
        let body = &at_open[OPEN.len()..];
        let Some(close) = body.find(CLOSE) else {
            // Unclosed: the remainder is literal text.
            out.push_str(at_open);
            return Ok(out);
        };
        let name = &body[..close];
        match vars.get(name) {
            Some(value) => {
                out.push_str(&render(name, value)?);
                rest = &body[close + CLOSE.len()..];
            }
            None => {
                // Unknown variable: keep the delimiter and resume after it, so a
                // later placeholder in the same string is still found.
                out.push_str(OPEN);
                rest = body;
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// Environment-variable name for a template variable: `JI_` + uppercase.
/// Derived mechanically so a new `HOOK_VARS` entry is exported without a
/// second list to keep in step.
fn env_var_name(key: &str) -> String {
    format!("JI_{}", key.to_uppercase())
}

/// Prepare the command and its environment before reporting or launching it.
/// Even variables absent from the template must be valid in the `JI_*` overlay.
///
/// `env` is `Inherited` in production, so a hook sees the user's shell
/// environment, which is what a hook is for. Under test it is `Exact`, so the
/// hook shell receives only the fixture environment and the `JI_*` variables.
/// Without the base, ambient `ENV` or `BASH_ENV` would stay reachable, and
/// either makes `sh` source arbitrary files before the hook body runs.
fn prepare_hook(
    template: &str,
    vars: &HookVars,
    cwd: &Path,
    env: &jujutsu::JjEnv,
) -> Result<(String, Command)> {
    let cmd = expand_with(template, vars, EscapeMode::Posix)?;
    let mut command = Command::new("sh");
    command
        .args(["-c", &cmd])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // `apply_vars`, not `apply`: a hook runs *in the workspace*, and the
    // neutral working directory `apply` installs for jj would relocate
    // everything the hook writes.
    env.apply_vars(&mut command);
    for (key, value) in vars {
        let name = env_var_name(key);
        anyhow::ensure!(
            !name.contains('\0'),
            "hook environment variable name {name:?} contains a NUL byte"
        );
        anyhow::ensure!(!value.contains('\0'), "{name} contains a NUL byte");
        command.env(name, value);
    }
    Ok((cmd, command))
}

/// The workspace name pattern after expanding all path variables except
/// the bookmark. A path variable can itself supply the final component.
pub(crate) fn workspace_name_pattern(
    ctx: &RepoContext,
    template: &str,
    repo_name: &str,
) -> Option<String> {
    let vars = jujutsu::path_vars(ctx, "{{ bookmark }}", repo_name);
    let expanded = expand(template, &vars);
    let leaf = expanded.trim_end_matches('/').rsplit('/').next()?;
    leaf.contains("{{ bookmark }}").then(|| leaf.to_string())
}

/// Recover the sanitized bookmark from the expanded workspace name pattern.
pub fn derive_bookmark_from_ws_name(
    ctx: &RepoContext,
    template: &str,
    repo_name: &str,
    ws_name: &str,
) -> Option<String> {
    let pattern = workspace_name_pattern(ctx, template, repo_name)?;
    // Split on {{ bookmark }} to get prefix and suffix.
    let (prefix, suffix) = pattern.split_once("{{ bookmark }}")?;

    // Match the workspace name against prefix..suffix to extract the bookmark.
    let rest = ws_name.strip_prefix(prefix)?;
    let bookmark = rest.strip_suffix(suffix)?;
    if bookmark.is_empty() {
        return None;
    }
    Some(bookmark.to_string())
}

// ---------------------------------------------------------------------------
// Template validation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarningKind {
    /// Well-formed `{{ x }}` where x is not a known variable.
    UnknownVariable,
    /// Looks like a template variable but delimiters are wrong
    /// (e.g. `{{x}}`, `{{ x}}`, `{ x }`).
    MalformedDelimiters,
    /// `workspace-path` template lacks `{{ bookmark }}`, so every workspace
    /// resolves to the same path.
    MissingBookmark,
    /// `workspace-path` contains shell syntax (`~`, `${…}`) that won't be
    /// expanded because paths are passed as process arguments, not through a shell.
    ShellSyntax,
    /// A `[templates]` key is absolute or contains `..`, so it would write
    /// outside the workspace.
    EscapingTemplateKey,
}

#[derive(Debug, Clone)]
pub struct TemplateWarning {
    /// Which config field produced this warning (e.g. "workspace-path", "pre-start/deps").
    pub context: String,
    /// The suspicious text found (e.g. "{{ bbb }}", "{{home}}").
    pub pattern: String,
    /// What kind of problem was detected.
    pub kind: WarningKind,
}

impl fmt::Display for TemplateWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            WarningKind::UnknownVariable => {
                write!(
                    f,
                    "unknown template variable '{}' in {}",
                    self.pattern, self.context
                )
            }
            WarningKind::MalformedDelimiters => {
                write!(
                    f,
                    "malformed template variable '{}' in {} (expected '{{{{ name }}}}')",
                    self.pattern, self.context
                )
            }
            WarningKind::MissingBookmark => {
                write!(
                    f,
                    "{} must contain {{{{ bookmark }}}} — each workspace needs a unique path",
                    self.context
                )
            }
            WarningKind::ShellSyntax => {
                write!(
                    f,
                    "{} contains '{}' which won't be expanded (use {{{{ home }}}} instead)",
                    self.context, self.pattern
                )
            }
            WarningKind::EscapingTemplateKey => {
                write!(
                    f,
                    "template key '{}' in {} would write outside the workspace \
                     (keys are relative paths inside it)",
                    self.pattern, self.context
                )
            }
        }
    }
}

/// Scan a template string for unrecognized or malformed variable references.
///
/// Returns an empty vec if everything looks clean.
pub fn validate_template(
    template: &str,
    context: &str,
    known_vars: &[&str],
) -> Vec<TemplateWarning> {
    let mut warnings = Vec::new();
    let bytes = template.as_bytes();
    let len = bytes.len();

    // Pass 1: double-brace patterns  {{ ... }}  or {{...}}
    let mut i = 0;
    while i + 1 < len {
        if bytes[i] == b'{' && bytes[i + 1] == b'{' {
            // Find closing }}
            if let Some(close) = find_double_close(bytes, i + 2) {
                let inner = &template[i + 2..close];
                let full_pattern = &template[i..close + 2];
                let trimmed = inner.trim();

                if is_word(trimmed) {
                    if known_vars.contains(&trimmed) {
                        // Check if spacing is canonical: "{{ name }}"
                        let canonical = format!("{{{{ {trimmed} }}}}");
                        if full_pattern != canonical {
                            warnings.push(TemplateWarning {
                                context: context.to_string(),
                                pattern: full_pattern.to_string(),
                                kind: WarningKind::MalformedDelimiters,
                            });
                        }
                        // else: valid, skip
                    } else {
                        warnings.push(TemplateWarning {
                            context: context.to_string(),
                            pattern: full_pattern.to_string(),
                            kind: WarningKind::UnknownVariable,
                        });
                    }
                }
                i = close + 2;
            } else {
                // `{{` with no closing `}}`: nothing will be substituted and the
                // literal text ends up in the command or file, so report it.
                warnings.push(TemplateWarning {
                    context: context.to_string(),
                    pattern: template[i..].to_string(),
                    kind: WarningKind::MalformedDelimiters,
                });
                i += 2;
            }
        } else {
            i += 1;
        }
    }

    // Pass 2: single-brace patterns  { word }  but not {{ (already handled)
    i = 0;
    while i < len {
        if bytes[i] == b'{'
            && (i + 1 >= len || bytes[i + 1] != b'{')
            && (i == 0 || bytes[i - 1] != b'{')
            && (i == 0 || bytes[i - 1] != b'$')
        {
            if let Some(close) = bytes[i + 1..].iter().position(|&b| b == b'}') {
                let close_abs = i + 1 + close;
                // Make sure it's not a double-close
                if close_abs + 1 >= len || bytes[close_abs + 1] != b'}' {
                    let inner = &template[i + 1..close_abs];
                    let trimmed = inner.trim();
                    if is_word(trimmed) {
                        let full_pattern = &template[i..=close_abs];
                        warnings.push(TemplateWarning {
                            context: context.to_string(),
                            pattern: full_pattern.to_string(),
                            kind: WarningKind::MalformedDelimiters,
                        });
                    }
                }
                i = close_abs + 1;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }

    warnings
}

/// Find the position of `}}` starting from `start`.
fn find_double_close(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = start;
    while j + 1 < bytes.len() {
        if bytes[j] == b'}' && bytes[j + 1] == b'}' {
            return Some(j);
        }
        j += 1;
    }
    None
}

/// Check if a string is a single word (alphanumeric + underscore, non-empty).
fn is_word(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Structural checks specific to the `workspace-path` template.
///
/// Unlike [`validate_template`] (which checks syntax / variable names), this
/// function checks semantic requirements:
/// - `{{ bookmark }}` must be present (uniqueness).
/// - Shell syntax (`~`, `${…}`) must not appear (won't be expanded).
pub fn validate_workspace_path_template(template: &str) -> Vec<TemplateWarning> {
    let ctx = "workspace-path";
    let mut warnings = Vec::new();

    // 1. {{ bookmark }} is required for uniqueness.
    if !template.contains("{{ bookmark }}") {
        warnings.push(TemplateWarning {
            context: ctx.to_string(),
            pattern: String::new(),
            kind: WarningKind::MissingBookmark,
        });
    }

    // 2. Leading tilde (shell home-directory expansion).
    if template == "~" || template.starts_with("~/") {
        warnings.push(TemplateWarning {
            context: ctx.to_string(),
            pattern: "~".to_string(),
            kind: WarningKind::ShellSyntax,
        });
    }

    // 3. ${…} shell variable references.
    let bytes = template.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'$' && bytes[i + 1] == b'{' {
            if let Some(close) = bytes[i + 2..].iter().position(|&b| b == b'}') {
                let full = &template[i..=i + 2 + close]; // ${…}
                warnings.push(TemplateWarning {
                    context: ctx.to_string(),
                    pattern: full.to_string(),
                    kind: WarningKind::ShellSyntax,
                });
                i += 2 + close + 1;
            } else {
                i += 2;
            }
        } else {
            i += 1;
        }
    }

    warnings
}

/// Warn about `[templates]` keys that would escape the workspace.
///
/// The write path rejects these too; warning at config load means an
/// `ji init`-generated config is flagged before anyone runs `ji new`.
pub fn validate_template_keys(
    keys: impl IntoIterator<Item = impl AsRef<str>>,
) -> Vec<TemplateWarning> {
    keys.into_iter()
        .filter(|k| check_template_key(k.as_ref()).is_err())
        .map(|k| TemplateWarning {
            context: "templates".to_string(),
            pattern: k.as_ref().to_string(),
            kind: WarningKind::EscapingTemplateKey,
        })
        .collect()
}

/// Format a "known variables" hint for error messages.
pub fn known_vars_hint(known_vars: &[&str]) -> String {
    known_vars.join(", ")
}

/// Run hooks sequentially. Stop on the first preparation, launch, or exit failure.
/// Takes `(ctx, workspace)` rather than a `cwd`, and revalidates before each
/// invocation.
///
/// Each hook is an arbitrary program handed a directory, and the previous one
/// may have done anything, including forgetting the workspace and re-adding it
/// elsewhere. A single check before the loop would vouch only for the first.
///
/// The handle alone cannot revalidate: proving attachment means re-running the
/// resolver against the retained repository, which only the context holds.
/// `hooks.rs` stays approvals-unaware; the caller enforces the gate through
/// the `ApprovedHookPlan` it passes.
pub fn run_blocking(
    ctx: &RepoContext,
    workspace: &AssessedWorkspace,
    label: &str,
    hooks: &BTreeMap<String, String>,
    vars: &HookVars,
    quiet: bool,
) -> Result<()> {
    let cwd = workspace.root();
    for (name, cmd) in hooks {
        ctx.ensure_workspace(workspace)
            .with_context(|| format!("refusing to run {label}/{name}"))?;
        let (cmd, mut command) = prepare_hook(cmd, vars, cwd, ctx.env())
            .with_context(|| format!("failed to prepare {label}/{name}"))?;
        if !quiet {
            eprintln!("(ji)::hook running {label}/{name}: {cmd}");
        }
        let start = std::time::Instant::now();
        let status = command
            .status()
            .with_context(|| format!("failed to run {label}/{name}"))?;
        crate::subprocess_log::log_hook(&format!("{label}/{name}"), &cmd, start.elapsed());
        if !status.success() {
            anyhow::bail!("{label}/{name} failed with {status}");
        }
    }
    Ok(())
}

/// Reject a template key that would escape the workspace before any of it is
/// used as a path. Absolute keys and `..` segments are decidable from the key
/// alone; a symlinked parent is not, and is caught at write time.
fn check_template_key(rel_path: &str) -> Result<()> {
    let p = Path::new(rel_path);
    anyhow::ensure!(
        !p.is_absolute(),
        "template key '{rel_path}' is an absolute path; keys are relative to the workspace root"
    );
    anyhow::ensure!(
        !p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir)),
        "template key '{rel_path}' contains '..'; keys must stay inside the workspace"
    );
    Ok(())
}

/// Confirm `dest` is inside `ws_root` once the filesystem is consulted, so a
/// symlinked parent cannot redirect the write. Canonicalizes the deepest
/// component that already exists; `dest` itself does not yet.
///
/// Re-proves the repository before every canonicalization. The containment
/// verdict is what the write relies on: a verdict computed against repository
/// B's layout, followed by A being restored and proved, would authorize a write
/// against a layout never validated for A. The walk is one canonicalize per
/// surviving ancestor, so the guards cost only a few `stat`s.
fn check_dest_inside_workspace(
    ctx: &RepoContext,
    workspace: &AssessedWorkspace,
    dest: &Path,
    ws_root: &Path,
    rel_path: &str,
) -> Result<()> {
    ctx.ensure_workspace(workspace)
        .with_context(|| format!("refusing to resolve the destination for {rel_path}"))?;
    let root = ws_root
        .canonicalize()
        .with_context(|| format!("failed to resolve workspace root {}", ws_root.display()))?;
    let mut probe = dest.parent().unwrap_or(dest);
    loop {
        ctx.ensure_workspace(workspace)
            .with_context(|| format!("refusing to resolve the destination for {rel_path}"))?;
        if let Ok(resolved) = probe.canonicalize() {
            anyhow::ensure!(
                resolved.starts_with(&root),
                "template key '{rel_path}' resolves outside the workspace \
                 (via {}); refusing to write",
                probe.display()
            );
            return Ok(());
        }
        match probe.parent() {
            Some(p) if p != probe => probe = p,
            _ => return Ok(()),
        }
    }
}

/// Write file templates with expanded variables.
///
/// Existing destinations are skipped, not overwritten: a generated file the
/// user has since edited must survive re-creating a workspace at the same path.
/// Creation is `create_new`, so the check and the write are one operation and a
/// final-component symlink is refused rather than followed.
///
/// Returns the messages worth surfacing, one per skip. They are returned
/// rather than printed so a skip recorded before a later template's failure is
/// still reported, and so the TUI can show them.
/// Takes `(ctx, workspace)` and revalidates per filesystem operation, not per
/// iteration: one pass can create directories and then open a file.
///
/// The symlink-containment check is separate: it asks whether a key escapes
/// the workspace, and neither check subsumes the other.
///
/// Skip notes ride out on a later error's context, so "three templates were
/// skipped" is not lost because the fourth failed.
pub fn write_templates(
    ctx: &RepoContext,
    workspace: &AssessedWorkspace,
    templates: &BTreeMap<String, String>,
    vars: &HookVars,
    quiet: bool,
) -> Result<Vec<String>> {
    let ws_root = workspace.root();
    let mut notes: Vec<String> = Vec::new();
    let carry = |e: anyhow::Error, notes: &[String]| -> anyhow::Error {
        if notes.is_empty() {
            e
        } else {
            e.context(notes.join("\n"))
        }
    };
    for (rel_path, content) in templates {
        if let Err(e) = check_template_key(rel_path) {
            return Err(carry(e, &notes));
        }
        let expanded = expand(content, vars);
        let dest = ws_root.join(rel_path);
        if let Err(e) = check_dest_inside_workspace(ctx, workspace, &dest, ws_root, rel_path) {
            return Err(carry(e, &notes));
        }
        if let Some(parent) = dest.parent() {
            if let Err(e) = ctx
                .ensure_workspace(workspace)
                .with_context(|| format!("refusing to create the directory for {rel_path}"))
            {
                return Err(carry(e, &notes));
            }
            if let Err(e) = fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory for {rel_path}"))
            {
                return Err(carry(e, &notes));
            }
        }
        if let Err(e) = ctx
            .ensure_workspace(workspace)
            .with_context(|| format!("refusing to write {rel_path}"))
        {
            return Err(carry(e, &notes));
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
        {
            Ok(mut file) => {
                use std::io::Write as _;
                if let Err(e) = file
                    .write_all(expanded.as_bytes())
                    .with_context(|| format!("failed to write template {rel_path}"))
                {
                    return Err(carry(e, &notes));
                }
                if !quiet {
                    eprintln!("(ji)::template wrote {rel_path}");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let note = format!("template skipped {rel_path} (already exists)");
                if !quiet {
                    eprintln!("(ji)::{note}");
                }
                notes.push(note);
            }
            Err(e) => {
                return Err(carry(
                    anyhow::Error::new(e).context(format!("failed to write template {rel_path}")),
                    &notes,
                ));
            }
        }
    }
    Ok(notes)
}

/// A background hook that could not be started.
///
/// Only the *launch* is observable: the process is detached and never reaped,
/// so its exit status is nobody's to collect. A launch failure is reported and
/// never fatal: a background hook that did not start is no reason to undo a
/// workspace that exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchFailure {
    pub label: String,
    pub name: String,
    pub message: String,
}

impl fmt::Display for LaunchFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "could not start {}/{}: {}",
            self.label, self.name, self.message
        )
    }
}

/// Spawn hooks in background. Does not wait for completion.
///
/// Returns the entries that failed to start rather than printing them, since
/// the TUI has no stderr to show. Every entry is attempted: one that cannot
/// start says nothing about the next.
///
/// Fallible, because two failures need different responses. A launch failure
/// is per-hook and the loop continues; a background hook that did not start is
/// no reason to undo a workspace that exists. An identity refusal stops every
/// remaining launch: the directory is no longer provably this repository's
/// workspace, and spawning the next program in it is the mutation being
/// guarded against.
///
/// The refusal carries the launch failures already accumulated as context,
/// rather than a dedicated `Result<Vec<LaunchFailure>, IdentityRefused>` whose
/// `Err` arm would drop them (and which the crate-wide `anyhow::Result`
/// convention would not admit without justification).
pub fn run_background(
    ctx: &RepoContext,
    workspace: &AssessedWorkspace,
    label: &str,
    hooks: &BTreeMap<String, String>,
    vars: &HookVars,
    quiet: bool,
) -> Result<Vec<LaunchFailure>> {
    let cwd = workspace.root();
    let mut failures: Vec<LaunchFailure> = Vec::new();
    for (name, cmd) in hooks {
        if let Err(e) = ctx.ensure_workspace(workspace) {
            let refusal = e.context(format!(
                "refusing to start {label}/{name}; no later {label} hook was started either"
            ));
            return Err(if failures.is_empty() {
                refusal
            } else {
                refusal.context(
                    failures
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            });
        }
        let result = prepare_hook(cmd, vars, cwd, ctx.env()).and_then(|(cmd, mut command)| {
            if !quiet {
                eprintln!("(ji)::hook starting {label}/{name}: {cmd}");
            }
            let result = command.spawn();
            crate::subprocess_log::log_hook(
                &format!("{label}/{name}"),
                &cmd,
                std::time::Duration::ZERO,
            );
            result.map_err(Into::into)
        });
        if let Err(e) = result {
            if !quiet {
                eprintln!("(ji)::hook failed to start {label}/{name}: {e:#}");
            }
            failures.push(LaunchFailure {
                label: label.to_string(),
                name: name.clone(),
                message: format!("{e:#}"),
            });
        }
    }
    Ok(failures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ji_test_support::TestEnv;

    #[test]
    fn valid_template_produces_no_warnings() {
        let w = validate_template("../{{ repo }}.{{ bookmark }}", "test", PATH_VARS);
        assert!(w.is_empty(), "expected no warnings, got: {w:?}");
    }

    #[test]
    fn unknown_variable_detected() {
        let w = validate_template("{{ bbb }}", "workspace-path", PATH_VARS);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].pattern, "{{ bbb }}");
        assert_eq!(w[0].kind, WarningKind::UnknownVariable);
        assert_eq!(w[0].context, "workspace-path");
    }

    #[test]
    fn malformed_no_spaces() {
        let w = validate_template("{{home}}", "workspace-path", PATH_VARS);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].pattern, "{{home}}");
        assert_eq!(w[0].kind, WarningKind::MalformedDelimiters);
    }

    #[test]
    fn malformed_asymmetric_spaces() {
        let w = validate_template("{{ home}}", "workspace-path", PATH_VARS);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].kind, WarningKind::MalformedDelimiters);

        let w = validate_template("{{home }}", "workspace-path", PATH_VARS);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].kind, WarningKind::MalformedDelimiters);
    }

    fn vars(pairs: &[(&str, &str)]) -> HookVars {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    /// A filesystem-only repo tree plus an assessed workspace inside it.
    ///
    /// The guarded entry points take `(ctx, workspace)`, and `AssessedWorkspace`
    /// has one construction boundary, so these tests need a real (if
    /// jj-binary-free) repository shape. `RepoContext::for_test` cannot serve:
    /// it fails every guarded call by construction, so no hook would ever run.
    struct Fixture {
        _env: TestEnv,
        ctx: crate::workspace_link::RepoContext,
        ws: crate::workspace_link::AssessedWorkspace,
        root: std::path::PathBuf,
    }

    fn fixture() -> Fixture {
        let env = TestEnv::new();
        let repo_root = env.path().join("repo");
        fs::create_dir_all(repo_root.join(".jj").join("repo")).unwrap();
        let ws_root = env.path().join("ws");
        fs::create_dir_all(ws_root.join(".jj")).unwrap();
        fs::write(ws_root.join(".jj").join("repo"), b"../../repo/.jj/repo").unwrap();
        let ctx = RepoContext::anchor_between_with_env(
            &repo_root,
            &repo_root,
            jujutsu::JjEnv::exact(env.env_map().clone(), env.tmp_dir().to_path_buf()),
        )
        .unwrap();
        let ws = ctx
            .assess_workspace("ws", crate::jujutsu::WorkspaceRoot::Resolved(&ws_root))
            .unwrap()
            .expect("the fixture workspace is attached");
        Fixture {
            _env: env,
            ctx,
            ws,
            root: ws_root,
        }
    }

    /// Detach the fixture workspace, so the next guarded call refuses.
    fn detach(f: &Fixture) {
        fs::write(f.root.join(".jj").join("repo"), b"../../gone/.jj/repo").unwrap();
    }

    // -- run_background --

    #[test]
    fn a_background_hook_that_starts_reports_nothing() {
        let f = fixture();
        let mut hooks = BTreeMap::new();
        hooks.insert("ok".to_string(), "true".to_string());
        assert_eq!(
            run_background(&f.ctx, &f.ws, "post-start", &hooks, &vars(&[]), true).unwrap(),
            Vec::<LaunchFailure>::new()
        );
    }

    #[test]
    fn an_identity_refusal_takes_precedence_over_a_quoting_failure() {
        let f = fixture();
        detach(&f);
        let hooks = vars(&[("first", "echo {{ repo }}")]);
        let v = vars(&[("repo", "bad\0value")]);
        let err = run_background(&f.ctx, &f.ws, "post-start", &hooks, &v, true).unwrap_err();
        assert!(crate::workspace_link::is_identity_refusal(&err));
        assert!(
            format!("{err:#}").contains("refusing to start post-start/first"),
            "{err:#}"
        );
    }

    #[test]
    fn an_invalid_command_stops_blocking_hooks_but_only_skips_its_own_background_launch() {
        let mut f = fixture();
        f.ctx.set_phase_hook(|_| {});
        let hooks = vars(&[("first", "true\0"), ("second", "true"), ("third", "true\0")]);
        let err = run_blocking(&f.ctx, &f.ws, "pre-start", &hooks, &vars(&[]), true).unwrap_err();
        assert!(format!("{err:#}").contains("pre-start/first"), "{err:#}");
        assert_eq!(f.ctx.proofs_taken(), 1, "only the first hook was attempted");

        let failures =
            run_background(&f.ctx, &f.ws, "post-start", &hooks, &vars(&[]), true).unwrap();
        assert_eq!(
            f.ctx.proofs_taken(),
            4,
            "all three background hooks were attempted"
        );
        assert_eq!(
            failures.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["first", "third"]
        );
        assert!(
            failures
                .iter()
                .all(|f| f.message.contains("command contains a NUL byte"))
        );
    }

    #[test]
    fn nul_in_a_hook_variable_prevents_both_substitution_and_export() {
        let f = fixture();
        let hooks = vars(&[
            ("expand", "printf %s {{ repo }} > seen"),
            ("export", "printf %s \"$JI_REPO\" > seen"),
        ]);
        let v = vars(&[("repo", "private\0value")]);
        let err = run_blocking(&f.ctx, &f.ws, "pre-start", &hooks, &v, true).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("pre-start/expand"), "{message}");
        assert!(message.contains("repo"), "{message}");
        assert_eq!(
            err.downcast_ref::<shlex::QuoteError>(),
            Some(&shlex::QuoteError::Nul)
        );
        assert!(!message.contains("private"), "{message}");
        assert!(!f.root.join("seen").exists());

        // Even the second hook, with no placeholders, exports every variable.
        let failures = run_background(&f.ctx, &f.ws, "post-start", &hooks, &v, true).unwrap();
        let [expand, export] = failures.as_slice() else {
            panic!("expected both launch failures, got {failures:?}");
        };
        assert_eq!(expand.name, "expand");
        assert!(expand.message.contains("repo"), "{expand}");
        assert_eq!(export.name, "export");
        assert!(export.message.contains("JI_REPO"), "{export}");
        for failure in &failures {
            assert_eq!(failure.label, "post-start");
            assert!(
                failure.message.to_ascii_lowercase().contains("nul byte"),
                "{failure}"
            );
            assert!(!failure.message.contains("private"), "{failure}");
        }
    }

    #[test]
    fn an_identity_refusal_stops_background_launches_and_keeps_earlier_failures() {
        let mut f = fixture();
        let hooks = vars(&[("first", "true\0"), ("second", "true\0"), ("third", "true")]);
        let link = f.root.join(".jj/repo");
        f.ctx.set_phase_hook(move |n| {
            if n == 1 {
                fs::write(&link, b"../../gone/.jj/repo").unwrap();
            }
        });

        let err = run_background(&f.ctx, &f.ws, "post-start", &hooks, &vars(&[]), true)
            .expect_err("a detached workspace must refuse");
        assert!(crate::workspace_link::is_identity_refusal(&err));
        assert_eq!(f.ctx.proofs_taken(), 2);
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("could not start post-start/first"),
            "{rendered}"
        );
        assert!(
            rendered.contains("refusing to start post-start/second"),
            "unexpected error: {rendered}"
        );
        assert!(
            rendered.contains("no later post-start hook was started"),
            "the scope of the refusal must be stated: {rendered}"
        );
    }

    // -- write_templates --

    fn one_template(key: &str, body: &str) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        m.insert(key.to_string(), body.to_string());
        m
    }

    #[test]
    fn existing_destination_is_skipped_not_overwritten() {
        let f = fixture();
        std::fs::write(f.root.join(".envrc"), "hand-edited").unwrap();

        let notes = write_templates(
            &f.ctx,
            &f.ws,
            &one_template(".envrc", "generated"),
            &vars(&[]),
            true,
        )
        .expect("skipping is not an error");

        assert_eq!(
            std::fs::read_to_string(f.root.join(".envrc")).unwrap(),
            "hand-edited",
            "an edited file must survive re-creating the workspace"
        );
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].contains(".envrc"),
            "the skip is reported: {notes:?}"
        );
    }

    #[test]
    fn a_skip_survives_a_later_templates_failure() {
        let f = fixture();
        std::fs::write(f.root.join("a.txt"), "kept").unwrap();

        // "a.txt" skips, then the escaping key fails, so the skip has
        // happened by the time the error is raised. The key spelling matters:
        // `BTreeMap` sorts by key, and a key like "/etc/z" would sort before
        // "a.txt" (ASCII `/` < `a`) and never reach the skip.
        let mut templates = one_template("a.txt", "generated");
        templates.insert("b/../../escape".to_string(), "nope".to_string());

        let err = write_templates(&f.ctx, &f.ws, &templates, &vars(&[]), true).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(rendered.contains(".."), "got: {rendered}");
        assert!(
            rendered.contains("a.txt"),
            "the skip must ride out on the failure rather than being lost with it: {rendered}"
        );
        assert_eq!(
            std::fs::read_to_string(f.root.join("a.txt")).unwrap(),
            "kept"
        );
    }

    #[test]
    fn a_workspace_that_stops_being_ours_stops_the_writes() {
        // Checked per operation, not once before the loop: one iteration can
        // create directories and then open a file.
        let f = fixture();
        detach(&f);
        let err = write_templates(
            &f.ctx,
            &f.ws,
            &one_template("nested/f.txt", "body"),
            &vars(&[]),
            true,
        )
        .expect_err("a detached workspace must refuse");
        assert!(format!("{err:#}").contains("refusing to"), "got: {err:#}");
        assert!(!f.root.join("nested").exists(), "nothing may be written");
    }

    #[test]
    fn absolute_and_parent_keys_are_rejected() {
        let f = fixture();
        for key in ["/tmp/escape", "../escape", "sub/../../escape"] {
            let err = write_templates(&f.ctx, &f.ws, &one_template(key, "x"), &vars(&[]), true)
                .unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("absolute") || msg.contains(".."),
                "key {key:?} should be refused, got: {msg}"
            );
        }
        // And the same keys are flagged at config-load time.
        let flagged = validate_template_keys(["/tmp/escape", "../escape"]);
        assert_eq!(flagged.len(), 2);
        assert!(
            flagged
                .iter()
                .all(|w| w.kind == WarningKind::EscapingTemplateKey)
        );
    }

    #[test]
    fn a_symlinked_parent_cannot_redirect_the_write() {
        let f = fixture();
        let outside = f.root.parent().unwrap().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        // ws/link -> ../outside
        std::os::unix::fs::symlink(&outside, f.root.join("link")).unwrap();

        let err = write_templates(
            &f.ctx,
            &f.ws,
            &one_template("link/pwned", "x"),
            &vars(&[]),
            true,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("outside the workspace"),
            "got: {err:#}"
        );
        assert!(
            !outside.join("pwned").exists(),
            "nothing may be written through the symlink"
        );
    }

    #[test]
    fn a_fresh_destination_is_written() {
        let f = fixture();
        let notes = write_templates(
            &f.ctx,
            &f.ws,
            &one_template("nested/dir/f.txt", "body"),
            &vars(&[]),
            true,
        )
        .unwrap();
        assert!(notes.is_empty(), "no skip expected: {notes:?}");
        assert_eq!(
            std::fs::read_to_string(f.root.join("nested/dir/f.txt")).unwrap(),
            "body"
        );
    }

    #[test]
    fn unknown_unclosed_and_respaced_placeholders_are_left_verbatim() {
        let v = vars(&[("bookmark", "feat")]);
        for mode in [EscapeMode::Literal, EscapeMode::Posix] {
            for input in ["{{ nope }}", "{{ oops", "{{bookmark}}"] {
                assert_eq!(
                    expand_with(input, &v, mode).unwrap(),
                    input,
                    "{input} should survive untouched in {mode:?} mode"
                );
            }
            // An unknown placeholder must not hide a known one after it.
            assert_eq!(
                expand_with("{{ nope }} {{ bookmark }}", &v, mode).unwrap(),
                format!(
                    "{{{{ nope }}}} {}",
                    expand_with("{{ bookmark }}", &v, mode).unwrap()
                )
            );
        }
    }

    #[test]
    fn only_shell_expansion_rejects_nul_bytes() {
        let v = vars(&[("repo", "raw\0value")]);
        let template = "{{ repo }}";
        assert_eq!(expand(template, &v), "raw\0value");
        assert_eq!(
            expand_with(template, &v, EscapeMode::Literal).unwrap(),
            "raw\0value"
        );
        let err = expand_with(template, &v, EscapeMode::Posix).unwrap_err();
        assert_eq!(
            err.downcast_ref::<shlex::QuoteError>(),
            Some(&shlex::QuoteError::Nul)
        );
        assert_eq!(expand("raw\0text", &v), "raw\0text");
        assert!(expand_with("raw\0text", &v, EscapeMode::Posix).is_err());
    }

    #[test]
    fn hook_substitutions_reach_sh_as_one_unchanged_argument() {
        let f = fixture();
        // Give an unquoted glob something to match, even on the first run.
        fs::write(f.root.join("match"), "").unwrap();
        let hooks = vars(&[(
            "probe",
            r#"set -- {{ bookmark }}; [ "$#" -eq 1 ] && printf %s "$1" > seen"#,
        )]);
        for value in [
            "",
            "feature_42",
            "a b",
            "a;b",
            "a$(printf x)b",
            "a`printf x`b",
            "a\"b",
            "it's",
            "a|b",
            "a\nb\n",
            "a\tb",
            "a>b",
            "*",
            "?[a-z]*",
            "{one,two}",
            "a && printf unexpected",
            "name=value",
            "#comment",
            "~",
            "$HOME",
            "a\\b",
            "a'\"$!^\\",
            "λ\u{a0}猫",
            "--flag=value",
            "{{ workspace_path }}",
        ] {
            // A second pass over substitutions would expand the last case.
            let v = vars(&[("bookmark", value), ("workspace_path", "/ws")]);
            run_blocking(&f.ctx, &f.ws, "pre-start", &hooks, &v, true)
                .unwrap_or_else(|e| panic!("hook failed for {value:?}: {e:#}"));
            assert_eq!(
                fs::read(f.root.join("seen")).unwrap(),
                value.as_bytes(),
                "{value:?}"
            );
            assert_eq!(expand("{{ bookmark }}", &v), value);
        }
    }

    #[test]
    fn literal_mode_does_not_quote() {
        let v = vars(&[("workspace_path", "/ws/my repo")]);
        let out = expand_with("{{ workspace_path }}/server.js", &v, EscapeMode::Literal).unwrap();
        assert_eq!(out, "/ws/my repo/server.js");
        // `expand` is the literal form, for file templates and workspace-path.
        assert_eq!(expand("{{ workspace_path }}/server.js", &v), out);
    }

    #[test]
    fn hook_words_compose_with_literal_text_and_match_the_environment() {
        let f = fixture();
        let v = vars(&[("workspace_path", "/ws/my repo"), ("bookmark", "it's $x")]);
        let hooks = vars(&[(
            "probe",
            r#"set -- {{ workspace_path }}/app --name={{ bookmark }} {{ bookmark }}
               [ "$#" -eq 3 ] && [ "$1" = "$JI_WORKSPACE_PATH/app" ] &&
               [ "$2" = "--name=$JI_BOOKMARK" ] && [ "$3" = "$JI_BOOKMARK" ] &&
               printf '%s\n%s\n' "$JI_WORKSPACE_PATH" "$JI_BOOKMARK" > seen"#,
        )]);

        run_blocking(&f.ctx, &f.ws, "pre-start", &hooks, &v, true).expect("hook should run");

        let seen = fs::read_to_string(f.root.join("seen")).unwrap();
        assert_eq!(seen, "/ws/my repo\nit's $x\n");
    }

    #[test]
    fn a_workspace_that_stops_being_ours_stops_the_next_hook() {
        // The previous hook may have forgotten the workspace and re-added it
        // elsewhere (see `run_blocking`).
        let f = fixture();
        let mut hooks = BTreeMap::new();
        hooks.insert("first".to_string(), "true".to_string());
        detach(&f);
        let err = run_blocking(&f.ctx, &f.ws, "pre-start", &hooks, &vars(&[]), true)
            .expect_err("a detached workspace must refuse");
        assert!(
            format!("{err:#}").contains("refusing to run pre-start/first"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn env_var_names_derive_from_the_template_variable() {
        assert_eq!(env_var_name("workspace_path"), "JI_WORKSPACE_PATH");
        assert_eq!(env_var_name("repo"), "JI_REPO");
        // Every documented hook variable gets one, with no second list.
        for v in HOOK_VARS {
            assert!(env_var_name(v).starts_with("JI_"));
        }
    }

    #[test]
    fn unclosed_double_brace_is_reported() {
        let w = validate_template("{{ workspace_path", "pre-start/x", HOOK_VARS);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].pattern, "{{ workspace_path");
        assert_eq!(w[0].kind, WarningKind::MalformedDelimiters);
    }

    #[test]
    fn unclosed_double_brace_after_a_valid_one() {
        let w = validate_template("{{ repo }}/{{ bookmark", "workspace-path", PATH_VARS);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].pattern, "{{ bookmark");
        assert_eq!(w[0].kind, WarningKind::MalformedDelimiters);
    }

    #[test]
    fn malformed_single_braces() {
        let w = validate_template("{home}", "workspace-path", PATH_VARS);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].pattern, "{home}");
        assert_eq!(w[0].kind, WarningKind::MalformedDelimiters);
    }

    #[test]
    fn single_braces_with_spaces() {
        let w = validate_template("{ home }", "workspace-path", PATH_VARS);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].kind, WarningKind::MalformedDelimiters);
    }

    #[test]
    fn unknown_with_malformed_delimiters() {
        // Unknown variable + wrong delimiters: still UnknownVariable since the name isn't known
        let w = validate_template("{{bbb}}", "workspace-path", PATH_VARS);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].kind, WarningKind::UnknownVariable);
    }

    #[test]
    fn multiple_issues_in_one_template() {
        let w = validate_template(
            "../{{ bbb }}/{{home}}/{{ repo }}",
            "workspace-path",
            PATH_VARS,
        );
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].pattern, "{{ bbb }}");
        assert_eq!(w[0].kind, WarningKind::UnknownVariable);
        assert_eq!(w[1].pattern, "{{home}}");
        assert_eq!(w[1].kind, WarningKind::MalformedDelimiters);
    }

    #[test]
    fn hook_vars_superset_of_path_vars() {
        for v in PATH_VARS {
            assert!(HOOK_VARS.contains(v), "{v} should be in HOOK_VARS");
        }
    }

    #[test]
    fn no_false_positives_on_plain_text() {
        let w = validate_template("/some/path/to/dir", "test", PATH_VARS);
        assert!(w.is_empty());
    }

    #[test]
    fn no_false_positives_on_json_braces() {
        let w = validate_template(r#"{"key": "value"}"#, "test", HOOK_VARS);
        assert!(w.is_empty());
    }

    #[test]
    fn no_false_positives_on_shell_vars() {
        let w = validate_template("echo ${HOME}/bin", "pre-start/test", HOOK_VARS);
        assert!(w.is_empty());
    }

    #[test]
    fn hook_context_allows_workspace_path() {
        let w = validate_template("{{ workspace_path }}", "pre-start/mcp", HOOK_VARS);
        assert!(w.is_empty());
    }

    #[test]
    fn path_context_rejects_workspace_path() {
        let w = validate_template("{{ workspace_path }}", "workspace-path", PATH_VARS);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].kind, WarningKind::UnknownVariable);
    }

    // -- validate_workspace_path_template tests --

    #[test]
    fn ws_template_with_bookmark_no_missing_warning() {
        let w = validate_workspace_path_template("../{{ repo }}.{{ bookmark }}");
        assert!(
            !w.iter().any(|w| w.kind == WarningKind::MissingBookmark),
            "expected no MissingBookmark, got: {w:?}"
        );
    }

    #[test]
    fn ws_template_without_bookmark_warns() {
        let w = validate_workspace_path_template("../{{ repo }}");
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].kind, WarningKind::MissingBookmark);
    }

    #[test]
    fn ws_template_tilde_slash_warns() {
        let w = validate_workspace_path_template("~/workspaces/{{ bookmark }}");
        assert!(
            w.iter()
                .any(|w| w.kind == WarningKind::ShellSyntax && w.pattern == "~")
        );
    }

    #[test]
    fn ws_template_bare_tilde_warns() {
        let w = validate_workspace_path_template("~");
        // MissingBookmark + ShellSyntax
        assert!(
            w.iter()
                .any(|w| w.kind == WarningKind::ShellSyntax && w.pattern == "~")
        );
        assert!(w.iter().any(|w| w.kind == WarningKind::MissingBookmark));
    }

    #[test]
    fn ws_template_shell_var_warns() {
        let w = validate_workspace_path_template("${HOME}/ws/{{ bookmark }}");
        assert!(
            w.iter()
                .any(|w| w.kind == WarningKind::ShellSyntax && w.pattern == "${HOME}")
        );
    }

    #[test]
    fn ws_template_home_var_no_shell_warning() {
        let w = validate_workspace_path_template("{{ home }}/ws/{{ bookmark }}");
        assert!(
            !w.iter().any(|w| w.kind == WarningKind::ShellSyntax),
            "expected no ShellSyntax, got: {w:?}"
        );
    }

    #[test]
    fn ws_template_combined_issues() {
        let w = validate_workspace_path_template("~/ws/${USER}");
        assert!(w.iter().any(|w| w.kind == WarningKind::MissingBookmark));
        assert!(
            w.iter()
                .any(|w| w.kind == WarningKind::ShellSyntax && w.pattern == "~")
        );
        assert!(
            w.iter()
                .any(|w| w.kind == WarningKind::ShellSyntax && w.pattern == "${USER}")
        );
    }
}
