//! Status-line severity model: one source of truth for the color of transient
//! status messages and of the "STATUS" help-bar marker. `StatusStack` wraps a
//! private message stack; each message renders in its own level color and the
//! marker takes the most-severe level present.

use ratatui::prelude::*;

/// Severity of a transient status-line message.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum StatusLevel {
    Error,
    Warning,
    Info,
    Success,
}

impl StatusLevel {
    /// Message/marker color. All ANSI-16 named colors, so the palette follows
    /// the terminal theme (no hardcoded RGB). `Error` reuses the app's red (also
    /// the stale-workspace color); it renders orange-ish in most themes.
    pub(crate) fn color(self) -> Color {
        match self {
            Self::Error => Color::Red,
            Self::Warning => Color::Yellow,
            Self::Info => Color::LightBlue,
            Self::Success => Color::LightGreen,
        }
    }

    /// Attention severity for the STATUS marker when messages of different
    /// levels coexist: the most severe wins, so a problem is never hidden.
    /// Severity order Error > Warning > Info > Success (Success = the all-clear =
    /// least severe).
    fn severity(self) -> u8 {
        match self {
            Self::Error => 3,
            Self::Warning => 2,
            Self::Info => 1,
            Self::Success => 0,
        }
    }
}

/// A transient status message paired with its severity. Private to the module.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StatusMessage {
    /// The whole message: what `p` copies.
    text: String,
    /// What is drawn instead of `text`, when the message is shortened.
    shown: Option<String>,
    level: StatusLevel,
    /// Publication order, so a caller can ask what was published after a
    /// [`StatusStack::mark`].
    seq: u64,
}

impl StatusMessage {
    fn drawn(&self) -> &str {
        self.shown.as_deref().unwrap_or(&self.text)
    }
}

/// How many lines after its first a shortened message draws.
const SHORTENED_DETAIL_LINES: usize = 3;

/// `text` as [`StatusStack::append_shortened`] draws it, or `None` when it is
/// drawn whole.
///
/// A message of up to five lines is drawn whole: hiding one line behind a line
/// that counts it would save nothing. A longer one is drawn as its first four
/// lines and a count of the rest, worded like the config-warning modal's
/// overflow line.
fn shortened(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let kept = 1 + SHORTENED_DETAIL_LINES;
    if lines.len() <= kept + 1 {
        return None;
    }
    let hidden = lines.len() - kept;
    Some(format!(
        "{}\n  ...and {hidden} more (p copies all)",
        lines[..kept].join("\n")
    ))
}

/// The transient status area: a stack of messages that persist until the user
/// clears them. The backing vector is private, so the message/marker color
/// contract lives here.
#[derive(Default)]
pub(crate) struct StatusStack {
    messages: Vec<StatusMessage>,
    next_seq: u64,
}

impl StatusStack {
    /// Replace the stack with a single message.
    pub(crate) fn set(&mut self, text: String, level: StatusLevel) {
        self.messages.clear();
        self.append(text, level);
    }

    /// Append a message, preserving existing ones, e.g. several errors from one
    /// batched op stack until the user clears them.
    pub(crate) fn append(&mut self, text: String, level: StatusLevel) {
        self.push(text, None, level);
    }

    /// [`Self::append`] for a message that may list many lines, such as a
    /// grouped warning's paths: a long one is drawn as its first lines and a
    /// count of the rest, while [`Self::plain_text`] still holds all of it.
    pub(crate) fn append_shortened(&mut self, text: String, level: StatusLevel) {
        let shown = shortened(&text);
        self.push(text, shown, level);
    }

    fn push(&mut self, text: String, shown: Option<String>, level: StatusLevel) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.messages.push(StatusMessage {
            text,
            shown,
            level,
            seq,
        });
    }

    /// A point in the publication order: [`Self::errors_since`] it names
    /// only what is published after this call.
    pub(crate) fn mark(&self) -> u64 {
        self.next_seq
    }

    /// The error-level messages still on the stack that were published
    /// after `mark`, oldest first.
    pub(crate) fn errors_since(&self, mark: u64) -> Vec<String> {
        self.messages
            .iter()
            .filter(|m| m.level == StatusLevel::Error && m.seq >= mark)
            .map(|m| m.text.clone())
            .collect()
    }

    pub(crate) fn clear(&mut self) {
        self.messages.clear();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// The rows [`Self::lines`] draws: what the status area must reserve.
    pub(crate) fn len(&self) -> usize {
        self.messages
            .iter()
            .map(|message| message.drawn().split('\n').count())
            .sum()
    }

    /// Level painting the STATUS marker: the most-severe present, or `None`
    /// when empty. Equals the message level in the common single-message case.
    pub(crate) fn marker_level(&self) -> Option<StatusLevel> {
        self.messages
            .iter()
            .map(|m| m.level)
            .max_by_key(|l| l.severity())
    }

    /// Styled rows, each in its own message's level color: one per drawn line,
    /// cut to `width` display columns with a trailing `…` when it is wider.
    /// The full text stays available through [`Self::plain_text`].
    pub(crate) fn lines(&self, width: u16) -> Vec<Line<'static>> {
        self.messages
            .iter()
            .flat_map(|message| {
                message.drawn().split('\n').map(move |text| {
                    Line::from(Span::styled(
                        crate::text_utils::truncate_end(text, usize::from(width)),
                        Style::default().fg(message.level.color()),
                    ))
                })
            })
            .collect()
    }

    /// Newline-joined message text (for the clipboard copy), whole even where
    /// a message is drawn shortened or cut.
    pub(crate) fn plain_text(&self) -> String {
        self.messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_level_has_its_color() {
        assert_eq!(StatusLevel::Error.color(), Color::Red);
        assert_eq!(StatusLevel::Warning.color(), Color::Yellow);
        assert_eq!(StatusLevel::Info.color(), Color::LightBlue);
        assert_eq!(StatusLevel::Success.color(), Color::LightGreen);
    }

    #[test]
    fn set_replaces_the_stack() {
        let mut s = StatusStack::default();
        s.append("a".into(), StatusLevel::Error);
        s.append("b".into(), StatusLevel::Error);
        s.set("only".into(), StatusLevel::Success);
        assert_eq!(s.len(), 1);
        assert_eq!(s.plain_text(), "only");
        assert_eq!(s.marker_level(), Some(StatusLevel::Success));
    }

    #[test]
    fn clear_empties_the_stack() {
        let mut s = StatusStack::default();
        s.set("x".into(), StatusLevel::Info);
        assert!(!s.is_empty());
        s.clear();
        assert!(s.is_empty());
        assert_eq!(s.marker_level(), None);
    }

    #[test]
    fn append_preserves_prior_messages() {
        let mut s = StatusStack::default();
        s.set("done".into(), StatusLevel::Success);
        s.append("boom".into(), StatusLevel::Error);
        assert_eq!(s.len(), 2);
        assert_eq!(s.plain_text(), "done\nboom");
    }

    #[test]
    fn marker_level_is_most_severe() {
        assert_eq!(StatusStack::default().marker_level(), None);

        let mut single = StatusStack::default();
        single.set("s".into(), StatusLevel::Success);
        assert_eq!(single.marker_level(), Some(StatusLevel::Success));

        let mut success_then_error = StatusStack::default();
        success_then_error.set("ok".into(), StatusLevel::Success);
        success_then_error.append("err".into(), StatusLevel::Error);
        assert_eq!(success_then_error.marker_level(), Some(StatusLevel::Error));

        let mut info_then_warning = StatusStack::default();
        info_then_warning.set("fyi".into(), StatusLevel::Info);
        info_then_warning.append("careful".into(), StatusLevel::Warning);
        assert_eq!(info_then_warning.marker_level(), Some(StatusLevel::Warning));
    }

    #[test]
    fn marker_level_ignores_insertion_order() {
        let mut a = StatusStack::default();
        a.set("s".into(), StatusLevel::Success);
        a.append("i".into(), StatusLevel::Info);
        assert_eq!(a.marker_level(), Some(StatusLevel::Info));

        let mut b = StatusStack::default();
        b.set("i".into(), StatusLevel::Info);
        b.append("s".into(), StatusLevel::Success);
        assert_eq!(b.marker_level(), Some(StatusLevel::Info));
    }

    #[test]
    fn lines_color_each_message_by_its_own_level() {
        let mut s = StatusStack::default();
        s.set("ok".into(), StatusLevel::Success);
        s.append("err".into(), StatusLevel::Error);
        let lines = s.lines(u16::MAX);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::LightGreen));
        assert_eq!(lines[1].spans[0].style.fg, Some(Color::Red));
    }

    #[test]
    fn plain_text_joins_with_newline() {
        let mut s = StatusStack::default();
        s.set("one".into(), StatusLevel::Info);
        s.append("two".into(), StatusLevel::Info);
        assert_eq!(s.plain_text(), "one\ntwo");
    }

    #[test]
    fn multiline_message_uses_one_render_line_per_input_line() {
        let mut s = StatusStack::default();
        s.set("one\ntwo\nthree".into(), StatusLevel::Error);
        assert_eq!(s.len(), 3);
        let lines = s.lines(u16::MAX);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].spans[0].content, "one");
        assert_eq!(lines[1].spans[0].content, "two");
        assert_eq!(lines[2].spans[0].content, "three");
        assert_eq!(s.plain_text(), "one\ntwo\nthree");
    }

    fn drawn(s: &StatusStack, width: u16) -> Vec<String> {
        s.lines(width)
            .iter()
            .map(|line| line.spans[0].content.to_string())
            .collect()
    }

    /// A header and its lines, one per path: what a grouped warning looks like.
    fn listing(paths: usize) -> String {
        std::iter::once("header:".to_string())
            .chain((1..=paths).map(|n| format!("  path{n}")))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_long_shortened_message_draws_its_first_lines_and_copies_whole() {
        let mut s = StatusStack::default();
        let text = listing(27);
        s.append_shortened(text.clone(), StatusLevel::Warning);
        assert_eq!(
            drawn(&s, u16::MAX),
            [
                "header:",
                "  path1",
                "  path2",
                "  path3",
                "  ...and 24 more (p copies all)"
            ]
        );
        assert_eq!(s.len(), 5, "the status area reserves the drawn rows only");
        assert_eq!(s.plain_text(), text, "and `p` copies every line");
    }

    #[test]
    fn a_shortened_message_of_five_lines_draws_whole() {
        let mut s = StatusStack::default();
        s.append_shortened(listing(4), StatusLevel::Warning);
        assert_eq!(drawn(&s, u16::MAX).len(), 5);
        assert_eq!(s.plain_text(), listing(4));

        let mut s = StatusStack::default();
        s.append_shortened(listing(5), StatusLevel::Warning);
        let rows = drawn(&s, u16::MAX);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[4], "  ...and 2 more (p copies all)");
    }

    /// Plain `append` never shortens: an error block is drawn in full.
    #[test]
    fn an_appended_message_is_never_shortened() {
        let mut s = StatusStack::default();
        s.append(listing(27), StatusLevel::Error);
        assert_eq!(s.len(), 28);
    }

    /// A row wider than the status area says so with `…`, counting display
    /// columns rather than characters, and the copy keeps the whole text.
    #[test]
    fn a_row_wider_than_the_area_ends_in_an_ellipsis() {
        let mut s = StatusStack::default();
        s.append("abcdefgh".into(), StatusLevel::Warning);
        s.append("ab漢字cd".into(), StatusLevel::Warning);
        s.append("fits".into(), StatusLevel::Warning);
        assert_eq!(drawn(&s, 5), ["abcd…", "ab漢…", "fits"]);
        assert_eq!(s.plain_text(), "abcdefgh\nab漢字cd\nfits");
    }
}
