use anyhow::{Context, Result};
use std::collections::BTreeMap;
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
    /// POSIX single-quoting, for anything handed to `sh -c`.
    Posix,
}

/// Expand `{{ var }}` placeholders, escaping each substituted value per `mode`.
///
/// `Posix` makes a value one shell word, so a path or bookmark name containing
/// whitespace or metacharacters cannot change how the command parses. The
/// guarantee covers the shell ji invokes: a hook that re-parses the word (via
/// `eval`, a nested `sh -c`, arithmetic) is outside it, and should read the
/// `JI_*` environment variables instead.
///
/// Substituted values are never rescanned: a value that itself contains
/// `{{ … }}`-looking text is emitted as-is rather than expanded again. Only an
/// exact `{{ name }}` naming a known variable is replaced; unknown, unclosed,
/// and differently-spaced placeholders are left verbatim.
pub fn expand_with(cmd: &str, vars: &HookVars, mode: EscapeMode) -> String {
    const OPEN: &str = "{{ ";
    const CLOSE: &str = " }}";

    let escape = |value: &str| match mode {
        EscapeMode::Literal => value.to_string(),
        EscapeMode::Posix => {
            shell_escape::unix::escape(std::borrow::Cow::Borrowed(value)).into_owned()
        }
    };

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
            return out;
        };
        match vars.get(&body[..close]) {
            Some(value) => {
                out.push_str(&escape(value));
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
    out
}

/// Verbatim expansion, for file templates and `workspace-path`.
pub fn expand(cmd: &str, vars: &HookVars) -> String {
    expand_with(cmd, vars, EscapeMode::Literal)
}

/// Environment-variable name for a template variable: `JI_` + uppercase.
/// Derived mechanically so a new `HOOK_VARS` entry is exported without a
/// second list to keep in step.
fn env_var_name(key: &str) -> String {
    format!("JI_{}", key.to_uppercase())
}

/// Apply the environment for a hook process: the base environment first, then
/// the `JI_*` overlay.
///
/// `env` is `Inherited` in production, so a hook sees the user's shell
/// environment, which is what a hook is for. Under test it is `Exact`, so the
/// hook shell starts empty and receives only the declared `JI_*` variables.
/// Without the base, ambient `ENV` or `BASH_ENV` would stay reachable, and
/// either makes `sh` source arbitrary files before the hook body runs.
fn apply_hook_env(cmd: &mut Command, env: &jujutsu::JjEnv, vars: &HookVars) {
    // `apply_vars`, not `apply`: a hook runs *in the workspace*, and the
    // neutral working directory `apply` installs for jj would relocate
    // everything the hook writes.
    env.apply_vars(cmd);
    for (key, value) in vars {
        cmd.env(env_var_name(key), value);
    }
}

/// Reverse-parse the `{{ bookmark }}` value from a workspace name using the
/// `workspace-path` template and known variables.
///
/// Takes the last path component of the template, substitutes all known
/// variables except `bookmark`, then matches the workspace name to extract
/// the bookmark portion.
pub fn derive_bookmark_from_ws_name(
    template: &str,
    repo_name: &str,
    ws_name: &str,
) -> Option<String> {
    // Extract the last path component (the directory name pattern).
    let name_pattern = template.rsplit('/').next()?;
    if !name_pattern.contains("{{ bookmark }}") {
        return None;
    }

    // Substitute known variables except bookmark.
    let pattern = name_pattern
        .replace("{{ repo }}", repo_name)
        .replace("{{ home }}", "")
        .replace("{{ default_workspace_path }}", "");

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

/// Run hooks sequentially. Fails on first non-zero exit.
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
        let cmd = expand_with(cmd, vars, EscapeMode::Posix);
        if !quiet {
            eprintln!("(ji)::hook running {label}/{name}: {cmd}");
        }
        let start = std::time::Instant::now();
        let mut command = Command::new("sh");
        command
            .args(["-c", &cmd])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        apply_hook_env(&mut command, ctx.env(), vars);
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
        let cmd = expand_with(cmd, vars, EscapeMode::Posix);
        if !quiet {
            eprintln!("(ji)::hook starting {label}/{name}: {cmd}");
        }
        let mut command = Command::new("sh");
        command
            .args(["-c", &cmd])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        apply_hook_env(&mut command, ctx.env(), vars);
        let result = command.spawn();
        crate::subprocess_log::log_hook(
            &format!("{label}/{name}"),
            &cmd,
            std::time::Duration::ZERO,
        );
        if let Err(e) = result {
            if !quiet {
                eprintln!("(ji)::hook failed to start {label}/{name}: {e}");
            }
            failures.push(LaunchFailure {
                label: label.to_string(),
                name: name.clone(),
                message: e.to_string(),
            });
        }
    }
    Ok(failures)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        _tmp: tempfile::TempDir,
        ctx: crate::workspace_link::RepoContext,
        ws: crate::workspace_link::AssessedWorkspace,
        root: std::path::PathBuf,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_root = tmp.path().join("repo");
        fs::create_dir_all(repo_root.join(".jj").join("repo")).unwrap();
        let ws_root = tmp.path().join("ws");
        fs::create_dir_all(ws_root.join(".jj")).unwrap();
        fs::write(ws_root.join(".jj").join("repo"), b"../../repo/.jj/repo").unwrap();
        let ctx =
            crate::workspace_link::RepoContext::anchor_between(&repo_root, &repo_root).unwrap();
        let ws = ctx
            .assess_workspace("ws", crate::jujutsu::WorkspaceRoot::Resolved(&ws_root))
            .unwrap()
            .expect("the fixture workspace is attached");
        Fixture {
            _tmp: tmp,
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
    fn an_identity_refusal_stops_every_remaining_background_launch() {
        // Unlike a per-hook launch failure, an identity refusal stops every
        // later hook (see `run_background`).
        //
        // The accumulate-and-continue path for launch failures is not pinned:
        // the cwd comes from an assessed handle, which exists, and no portable
        // fixture makes `sh` unspawnable.
        let f = fixture();
        let mut hooks = BTreeMap::new();
        hooks.insert("first".to_string(), "true".to_string());
        detach(&f);

        let err = run_background(&f.ctx, &f.ws, "post-start", &hooks, &vars(&[]), true)
            .expect_err("a detached workspace must refuse");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("refusing to start post-start/first"),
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
    fn a_substituted_value_is_not_rescanned_for_placeholders() {
        // `bookmark` sorts before `workspace_path`, so the old `.replace()` loop
        // over the BTreeMap expanded this value on a later iteration.
        let v = vars(&[
            ("bookmark", "{{ workspace_path }}"),
            ("workspace_path", "/ws"),
        ]);
        for mode in [EscapeMode::Literal, EscapeMode::Posix] {
            let out = expand_with("{{ bookmark }}", &v, mode);
            let expected = match mode {
                EscapeMode::Literal => "{{ workspace_path }}".to_string(),
                EscapeMode::Posix => "'{{ workspace_path }}'".to_string(),
            };
            assert_eq!(out, expected, "value re-expanded in {mode:?} mode");
        }
    }

    #[test]
    fn unknown_unclosed_and_respaced_placeholders_are_left_verbatim() {
        let v = vars(&[("bookmark", "feat")]);
        for mode in [EscapeMode::Literal, EscapeMode::Posix] {
            for input in ["{{ nope }}", "{{ oops", "{{bookmark}}"] {
                assert_eq!(
                    expand_with(input, &v, mode),
                    input,
                    "{input} should survive untouched in {mode:?} mode"
                );
            }
            // An unknown placeholder must not hide a known one after it.
            assert_eq!(
                expand_with("{{ nope }} {{ bookmark }}", &v, mode),
                "{{ nope }} feat"
            );
        }
    }

    #[test]
    fn posix_mode_quotes_a_value_into_one_word() {
        let v = vars(&[("workspace_path", "/ws/my repo; rm -rf ~")]);
        let out = expand_with("cd {{ workspace_path }} && ls", &v, EscapeMode::Posix);
        assert_eq!(out, "cd '/ws/my repo; rm -rf ~' && ls");
    }

    #[test]
    fn posix_mode_escapes_an_embedded_single_quote() {
        let v = vars(&[("bookmark", "it's")]);
        let out = expand_with("echo {{ bookmark }}", &v, EscapeMode::Posix);
        // Round-trips through sh as the literal value.
        let echoed = std::process::Command::new("sh")
            .args(["-c", &out])
            .output()
            .expect("sh should run");
        assert_eq!(String::from_utf8_lossy(&echoed.stdout).trim(), "it's");
    }

    #[test]
    fn posix_mode_survives_shell_metacharacters() {
        // Each of these would change the parse if substituted raw.
        for hostile in [
            "a b", "a;b", "a$(id)b", "a`id`b", "a\"b", "a'b", "a|b", "a\nb", "a>b",
        ] {
            let v = vars(&[("bookmark", hostile)]);
            let cmd = expand_with("printf %s {{ bookmark }}", &v, EscapeMode::Posix);
            let out = std::process::Command::new("sh")
                .args(["-c", &cmd])
                .output()
                .expect("sh should run");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                hostile,
                "value {hostile:?} must reach the command unchanged, as one argument"
            );
        }
    }

    #[test]
    fn literal_mode_does_not_quote() {
        let v = vars(&[("workspace_path", "/ws/my repo")]);
        let out = expand_with("{{ workspace_path }}/server.js", &v, EscapeMode::Literal);
        assert_eq!(out, "/ws/my repo/server.js");
        // `expand` is the literal form, for file templates and workspace-path.
        assert_eq!(expand("{{ workspace_path }}/server.js", &v), out);
    }

    #[test]
    fn hooks_receive_ji_environment_variables() {
        let f = fixture();
        let dir = &f.root;
        let v = vars(&[("workspace_path", "/ws/my repo"), ("bookmark", "feat/x")]);
        let mut hooks = BTreeMap::new();
        // Writes what the hook actually saw, so the assertion is on the child's
        // environment rather than on our own.
        hooks.insert(
            "probe".to_string(),
            format!(
                "printf '%s\\n%s\\n' \"$JI_WORKSPACE_PATH\" \"$JI_BOOKMARK\" > {}/seen",
                dir.display()
            ),
        );

        run_blocking(&f.ctx, &f.ws, "pre-start", &hooks, &v, true).expect("hook should run");

        let seen = std::fs::read_to_string(dir.join("seen")).unwrap();
        assert_eq!(seen, "/ws/my repo\nfeat/x\n");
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
