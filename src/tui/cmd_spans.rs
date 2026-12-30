use ratatui::prelude::*;

/// Base style for command preview lines.
fn base() -> Style {
    Style::default().fg(Color::Yellow).dim()
}

/// Literal command text (yellow dim).
pub(crate) fn lit(s: &str) -> Span<'static> {
    Span::styled(s.to_string(), base())
}

/// The workspace annotation is copied together with the preview.
pub(crate) fn in_workspace(name: &str, command: &str) -> Span<'static> {
    lit(&format!(
        "[{}] {command}",
        crate::jujutsu::shell_quote_word(name)
    ))
}

/// Revision ID (#800B80 italic).
pub(crate) fn rev(s: &str) -> Span<'static> {
    Span::styled(
        s.to_string(),
        Style::default().fg(Color::Rgb(0x80, 0x0B, 0x80)).italic(),
    )
}

/// Keep plain descriptions double-quoted. Quote shell expansions and
/// embedded double quotes literally in all three supported shells.
pub(crate) fn quoted_msg(s: &str) -> Span<'static> {
    let word = if s.contains(['$', '`', '"', '!']) {
        crate::jujutsu::shell_quote_word(s)
    } else {
        format!("\"{s}\"")
    };
    Span::styled(word, Style::default().dim())
}

/// Extract plain text from styled command lines (for clipboard).
pub(crate) fn lines_to_plain(lines: &[Line]) -> String {
    lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn preview_arguments_survive_the_installed_shells() {
        let env = ji_test_support::TestEnv::new();
        let name = "qa*";
        let delete = crate::tui::dialog_common::bookmark_command(name, None).to_string();
        let pattern = delete.strip_prefix("jj bookmark delete -- ").unwrap();
        let words = ["=ls", "~/work", "two words", "a'b", "a$b"];
        let description = "(ji::merge) a$argv@abcd + b`printf hi`'\"@efgh";
        let mut script = String::from("printf '%s\\n'");
        for word in words {
            let forget = crate::workspace_link::forget_command(word, false).unwrap();
            script.push(' ');
            script.push_str(forget.strip_prefix("jj workspace forget ").unwrap());
        }
        let script = format!("{script} {pattern} {}", quoted_msg(description).content);
        let expected = words
            .into_iter()
            .chain([r#"exact:"qa*""#, description])
            .collect::<Vec<_>>()
            .join("\n");
        let mut failures = Vec::new();
        for (shell, flags) in [
            ("fish", &["--no-config"][..]),
            ("zsh", &["-f"]),
            ("bash", &["--noprofile", "--norc"]),
        ] {
            let Some(program) = std::env::split_paths(&env.env_map()[OsStr::new("PATH")])
                .map(|dir| dir.join(shell))
                .find(|path| path.is_absolute() && path.is_file())
            else {
                eprintln!("skipping {shell}: not installed");
                continue;
            };
            let args = [flags, &["-c", &script]].concat();
            let out = env
                .audited_utility(&program, env.path(), &args)
                .output()
                .unwrap();
            if !out.status.success() || out.stdout != format!("{expected}\n").as_bytes() {
                failures.push(format!("{shell}: {out:?}"));
            } else {
                eprintln!("{shell}: arguments matched");
            }
        }
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[test]
    fn preview_keeps_plain_descriptions_and_omits_unportable_names() {
        let plain = "(ji::merge) first@abc + default@def";
        assert_eq!(quoted_msg(plain).content, format!("\"{plain}\""));
        for name in [r"a\\b", r"a\'b", "a\nb"] {
            assert!(crate::workspace_link::forget_command(name, true).is_none());
            for target in [None, Some("abcd")] {
                let line = crate::tui::dialog_common::bookmark_command(name, target).to_string();
                assert!(!line.contains("jj ") && !line.contains('\n'), "{line}");
            }
        }
    }
}
