//! A horizontal view onto one single-line value.
//!
//! A field narrower than its value shows a window of it. [`FieldView`] is that
//! window: the display column it starts at and the width it was laid out for.
//! It is pure and `Copy`, so a dialog keeps it in a `Cell`, resolves it while
//! drawing (where the width is known), and hit-tests a click against the same
//! layout the screen shows.
//!
//! Layout is grapheme- and display-width-aware. A grapheme of display width 0
//! takes one column and draws as `·`, so a caret on it stays visible. A clipped
//! side shows `…`, except when the field is under four columns or the caret's
//! grapheme is too wide to sit between two markers.

use std::ops::Range;

use ratatui::style::{Color, Style};
use ratatui::text::Span;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Drawn on a clipped side.
const MARKER: &str = "\u{2026}";
/// Drawn for a grapheme whose display width is 0.
const ZERO_WIDTH_GLYPH: &str = "\u{b7}";

/// The window a single-line field shows of its value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FieldView {
    /// Display column of the first visible cell.
    first_col: usize,
    /// Columns available to the value.
    width: usize,
}

/// How a field's parts are drawn.
pub(crate) struct FieldStyles {
    pub(crate) value: Style,
    pub(crate) selection: Style,
    pub(crate) caret: Style,
    pub(crate) marker: Style,
}

impl FieldStyles {
    /// The styles dialog fields share: a focused field in the default style,
    /// an unfocused one dim; a white caret cell, a gray selection, dim markers.
    pub(crate) fn dialog(focused: bool) -> Self {
        Self {
            value: if focused {
                Style::default()
            } else {
                Style::default().dim()
            },
            selection: Style::default().bg(Color::DarkGray).fg(Color::White),
            caret: Style::default().bg(Color::White).fg(Color::Black),
            marker: Style::default().dim(),
        }
    }
}

/// One grapheme as laid out: where it starts in bytes and columns, and how
/// many columns it takes.
struct Glyph<'t> {
    byte: usize,
    text: &'t str,
    col: usize,
    width: usize,
}

fn layout(text: &str) -> (Vec<Glyph<'_>>, usize) {
    let mut col = 0;
    let glyphs = text
        .grapheme_indices(true)
        .map(|(byte, g)| {
            let width = UnicodeWidthStr::width(g).max(1);
            let glyph = Glyph {
                byte,
                text: g,
                col,
                width,
            };
            col += width;
            glyph
        })
        .collect();
    (glyphs, col)
}

/// The caret's cell: its first column and width. At the end of the text the
/// caret has a one-column cell of its own; a byte offset inside a grapheme is
/// taken as that grapheme.
fn caret_cell(glyphs: &[Glyph<'_>], total: usize, caret: usize) -> (usize, usize) {
    glyphs
        .iter()
        .find(|g| caret < g.byte + g.text.len())
        .map_or((total, 1), |g| (g.col, g.width))
}

/// A resolved window.
struct Placement {
    first_col: usize,
    markers: bool,
    /// The caret's grapheme is wider than the field: only the caret is drawn.
    oversized: bool,
}

impl FieldView {
    /// The window at the start of the value.
    pub(crate) const fn start() -> Self {
        Self {
            first_col: 0,
            width: 0,
        }
    }

    /// The window at the end of the value; resolving clamps it.
    pub(crate) const fn end() -> Self {
        Self {
            first_col: usize::MAX,
            width: 0,
        }
    }

    pub(crate) fn with_width(self, width: usize) -> Self {
        Self { width, ..self }
    }

    pub(crate) fn scrolled(self, delta: isize) -> Self {
        Self {
            first_col: self.first_col.saturating_add_signed(delta),
            ..self
        }
    }

    #[cfg(test)]
    pub(crate) fn first_col(self) -> usize {
        self.first_col
    }

    /// The window as it will be drawn: clamped to the value, then moved the
    /// least distance that shows the caret's cell whole. `caret` is a byte
    /// offset, given when the field is editable and focused.
    pub(crate) fn resolve(self, text: &str, caret: Option<usize>) -> Self {
        let (glyphs, total) = layout(text);
        Self {
            first_col: self.place(&glyphs, total, caret).first_col,
            ..self
        }
    }

    fn place(self, glyphs: &[Glyph<'_>], total: usize, caret: Option<usize>) -> Placement {
        let width = self.width;
        if width == 0 {
            return Placement {
                first_col: 0,
                markers: false,
                oversized: false,
            };
        }
        let cell = caret.map(|c| caret_cell(glyphs, total, c));
        // Decided per resolution, never from the offset, so resolving twice
        // gives the same window.
        let markers = width >= 4 && cell.is_none_or(|(_, cw)| cw + 2 <= width);
        let left = |f: usize| usize::from(markers && f > 0);
        let right = |f: usize| usize::from(markers && total > f + width);
        let f_max = (total + usize::from(caret.is_some())).saturating_sub(width);
        let mut f = self.first_col.min(f_max);
        let mut oversized = false;
        if let Some((cc, cw)) = cell {
            if cw > width {
                f = cc;
                oversized = true;
            } else if cc < f + left(f) {
                f = cc.saturating_sub(usize::from(markers));
            } else if cc + cw > f + width - right(f) {
                f = cc + cw - width;
                f += right(f);
            }
        }
        Placement {
            first_col: f,
            markers,
            oversized,
        }
    }

    /// The window's spans, at most `width` columns. `selection` is a byte
    /// range of `text`.
    pub(crate) fn spans<'t>(
        self,
        text: &'t str,
        caret: Option<usize>,
        selection: Option<Range<usize>>,
        styles: &FieldStyles,
    ) -> Vec<Span<'t>> {
        let width = self.width;
        if width == 0 {
            return Vec::new();
        }
        let (glyphs, total) = layout(text);
        let placed = self.place(&glyphs, total, caret);
        if placed.oversized {
            return vec![Span::styled(" ", styles.caret)];
        }
        let f = placed.first_col;
        let left = placed.markers && f > 0;
        let right = placed.markers && total > f + width;
        let start = f + usize::from(left);
        let end = f + width - usize::from(right);
        let caret_glyph = caret.map(|c| caret_cell(&glyphs, total, c).0);

        let mut spans = Vec::new();
        if left {
            spans.push(Span::styled(MARKER, styles.marker));
        }
        for g in &glyphs {
            let (g_start, g_end) = (g.col, g.col + g.width);
            if g_end <= start || g_start >= end {
                continue;
            }
            if g_start < start || g_end > end {
                let shown = g_end.min(end) - g_start.max(start);
                spans.push(Span::styled(" ".repeat(shown), styles.value));
                continue;
            }
            let zero_width = UnicodeWidthStr::width(g.text) == 0;
            let style = if caret_glyph == Some(g.col) {
                styles.caret
            } else if selection.as_ref().is_some_and(|s| s.contains(&g.byte)) {
                styles.selection
            } else if zero_width {
                styles.marker
            } else {
                styles.value
            };
            let content = if zero_width { ZERO_WIDTH_GLYPH } else { g.text };
            spans.push(Span::styled(content, style));
        }
        if caret_glyph == Some(total) && (start..end).contains(&total) {
            spans.push(Span::styled(" ", styles.caret));
        }
        if right {
            spans.push(Span::styled(MARKER, styles.marker));
        }
        spans
    }

    /// The byte offset (a grapheme boundary) a click `col` columns into the
    /// value area lands on: the start of the grapheme drawn there, so both
    /// halves of a wide grapheme select it. A marker column selects the
    /// grapheme hidden under it; a column past the text, the end.
    pub(crate) fn offset_at(self, text: &str, caret: Option<usize>, col: usize) -> usize {
        let width = self.width;
        if width == 0 {
            return text.len();
        }
        let (glyphs, total) = layout(text);
        let placed = self.place(&glyphs, total, caret);
        if placed.oversized {
            return caret.map_or(text.len(), |c| {
                glyphs
                    .iter()
                    .find(|g| c < g.byte + g.text.len())
                    .map_or(text.len(), |g| g.byte)
            });
        }
        let col = col.min(width - 1);
        let f = placed.first_col;
        let target = f + col;
        glyphs
            .iter()
            .find(|g| g.col <= target && target < g.col + g.width)
            .map_or(text.len(), |g| g.byte)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::Span;
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    const ALPHABET: &str = "abcdefghijklmnopqrst";
    const JAPANESE: &str = "日本語テキスト";

    fn styles() -> FieldStyles {
        FieldStyles {
            value: Style::default(),
            selection: Style::default().bg(Color::DarkGray),
            caret: Style::default().bg(Color::White).fg(Color::Black),
            marker: Style::default().add_modifier(Modifier::DIM),
        }
    }

    fn view(width: usize) -> FieldView {
        FieldView::start().with_width(width)
    }

    fn drawn(view: FieldView, text: &str, caret: Option<usize>) -> String {
        view.spans(text, caret, None, &styles())
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    /// Every drawn grapheme with the style it was drawn in.
    fn cells(spans: &[Span<'_>]) -> Vec<(String, Style)> {
        spans
            .iter()
            .flat_map(|span| {
                span.content
                    .graphemes(true)
                    .map(move |g| (g.to_string(), span.style))
            })
            .collect()
    }

    #[test]
    fn fits_without_scrolling() {
        let resolved = view(10).resolve("hello", Some(5));
        assert_eq!(resolved.first_col(), 0);
        assert_eq!(drawn(resolved, "hello", Some(5)), "hello ");
    }

    #[test]
    fn exact_fit_needs_no_marker_until_the_caret_reaches_the_end() {
        let text = "abcdefghij";
        let inside = view(10).resolve(text, Some(3));
        assert_eq!(inside.first_col(), 0);
        assert_eq!(drawn(inside, text, Some(3)), "abcdefghij");

        let at_end = inside.resolve(text, Some(10));
        assert_eq!(at_end.first_col(), 1);
        assert_eq!(drawn(at_end, text, Some(10)), "…cdefghij ");

        // Moving off the end keeps a view that still shows the caret.
        let back = at_end.resolve(text, Some(3));
        assert_eq!(back.first_col(), 1);
        let home = back.resolve(text, Some(1));
        assert_eq!(home.first_col(), 0);
    }

    #[test]
    fn caret_at_end_shows_the_tail() {
        let tail = view(10).resolve(ALPHABET, Some(20));
        assert_eq!(tail.first_col(), 11);
        assert_eq!(drawn(tail, ALPHABET, Some(20)), "…mnopqrst ");
    }

    #[test]
    fn caret_at_start_shows_the_head() {
        let head = view(10).resolve(ALPHABET, Some(0));
        assert_eq!(head.first_col(), 0);
        assert_eq!(drawn(head, ALPHABET, Some(0)), "abcdefghi…");
    }

    #[test]
    fn moving_left_scrolls_only_at_the_marker() {
        let tail = view(10).resolve(ALPHABET, Some(20));
        let still = tail.resolve(ALPHABET, Some(12));
        assert_eq!(still.first_col(), 11, "the caret is still visible");
        let moved = still.resolve(ALPHABET, Some(11));
        assert_eq!(moved.first_col(), 10, "the caret reached the marker");
        assert_eq!(moved.resolve(ALPHABET, Some(0)).first_col(), 0);
    }

    #[test]
    fn moving_right_reserves_the_right_marker() {
        let moved = view(10).resolve(ALPHABET, Some(9));
        assert_eq!(moved.first_col(), 1);
        assert_eq!(drawn(moved, ALPHABET, Some(9)), "…cdefghij…");
    }

    #[test]
    fn shrinking_the_value_clamps_the_view() {
        let tail = view(10).resolve(ALPHABET, Some(20));
        let short = "abcdefghijkl";
        assert_eq!(tail.resolve(short, Some(12)).first_col(), 3);
    }

    #[test]
    fn end_without_caret_shows_the_tail() {
        let end = FieldView::end().with_width(10);
        assert_eq!(drawn(end, ALPHABET, None), "…lmnopqrst");
    }

    #[test]
    fn wide_graphemes_never_split() {
        let caret = Some(JAPANESE.len());
        let tail = view(6).resolve(JAPANESE, caret);
        assert_eq!(tail.first_col(), 9);
        let text = drawn(tail, JAPANESE, caret);
        assert_eq!(text, "…スト ");
        assert_eq!(UnicodeWidthStr::width(text.as_str()), 6);

        // Half of `キ` would be visible: it is drawn as a space instead.
        let straddling = view(6).scrolled(8);
        assert_eq!(drawn(straddling, JAPANESE, None), "… スト");
    }

    #[test]
    fn a_click_on_either_half_of_a_wide_grapheme_selects_it() {
        let caret = Some(JAPANESE.len());
        let tail = view(6).resolve(JAPANESE, caret);
        assert_eq!(tail.offset_at(JAPANESE, caret, 0), 12, "marker: キ");
        assert_eq!(tail.offset_at(JAPANESE, caret, 1), 15, "ス, left half");
        assert_eq!(tail.offset_at(JAPANESE, caret, 2), 15, "ス, right half");
        assert_eq!(tail.offset_at(JAPANESE, caret, 3), 18, "ト");

        let emoji = "a👍b";
        let fits = view(10);
        assert_eq!(fits.offset_at(emoji, None, 1), 1);
        assert_eq!(fits.offset_at(emoji, None, 2), 1);
        assert_eq!(fits.offset_at(emoji, None, 3), 5);

        let ascii_tail = view(10).resolve(ALPHABET, Some(20));
        assert_eq!(ascii_tail.offset_at(ALPHABET, Some(20), 0), 11);
        assert_eq!(ascii_tail.offset_at(ALPHABET, Some(20), 1), 12);
        assert_eq!(ascii_tail.offset_at(ALPHABET, Some(20), 9), 20);

        let head = view(10).resolve(ALPHABET, Some(0));
        assert_eq!(head.offset_at(ALPHABET, Some(0), 9), 9, "marker: j");
        assert_eq!(head.offset_at(ALPHABET, Some(0), 15), 9, "past the field");
    }

    #[test]
    fn tiny_widths_keep_a_visible_caret() {
        assert_eq!(
            view(0).spans(ALPHABET, Some(3), None, &styles()),
            Vec::<Span>::new()
        );
        assert_eq!(view(0).offset_at(ALPHABET, Some(3), 0), ALPHABET.len());

        let one = view(1).spans("日本", Some(0), None, &styles());
        assert_eq!(cells(&one), vec![(" ".to_string(), styles().caret)]);

        for (width, expected) in [(2, "t "), (3, "st ")] {
            let resolved = view(width).resolve(ALPHABET, Some(20));
            let spans = resolved.spans(ALPHABET, Some(20), None, &styles());
            let drawn = cells(&spans);
            let text: String = drawn.iter().map(|(g, _)| g.as_str()).collect();
            assert_eq!(text, expected, "width {width}");
            assert_eq!(drawn.last().unwrap().1, styles().caret, "width {width}");
        }
    }

    #[test]
    fn zero_width_graphemes_take_a_column() {
        let text = "a\u{200B}b";
        assert_eq!(drawn(view(10), text, None), "a·b");
        let on_it = cells(&view(10).spans(text, Some(1), None, &styles()));
        assert_eq!(on_it[1], ("·".to_string(), styles().caret));

        // A combining mark belongs to its base letter's grapheme.
        let combined = "e\u{301}x";
        assert_eq!(drawn(view(10), combined, None), combined);
    }

    #[test]
    fn a_caret_grapheme_too_wide_for_two_markers_draws_without_them() {
        let text = "ab\u{17D8}cdef";
        assert_eq!(
            UnicodeWidthStr::width("\u{17D8}"),
            3,
            "fixture assumption: unicode-width gives U+17D8 three columns"
        );
        let resolved = view(4).resolve(text, Some(2));
        assert_eq!(resolved.first_col(), 1);
        assert_eq!(resolved.resolve(text, Some(2)), resolved, "stable");
        let drawn = cells(&resolved.spans(text, Some(2), None, &styles()));
        assert_eq!(
            drawn,
            vec![
                ("b".to_string(), styles().value),
                ("\u{17D8}".to_string(), styles().caret),
            ]
        );
    }

    /// Byte offset, first column and column width of each grapheme, laid out
    /// independently of `FieldView`: a zero-width grapheme takes one column.
    fn glyphs(text: &str) -> Vec<(usize, usize, usize)> {
        let mut col = 0;
        text.grapheme_indices(true)
            .map(|(byte, g)| {
                let width = UnicodeWidthStr::width(g).max(1);
                let glyph = (byte, col, width);
                col += width;
                glyph
            })
            .collect()
    }

    #[test]
    fn resolve_is_idempotent_and_keeps_the_caret_visible() {
        let corpus = [
            ALPHABET,
            JAPANESE,
            "a👍b🇯🇵c",
            "ab\u{17D8}cdef",
            "a\u{200B}b",
        ];
        for text in corpus {
            let laid_out = glyphs(text);
            let total: usize = laid_out.iter().map(|g| g.2).sum();
            let mut carets: Vec<Option<usize>> = laid_out.iter().map(|g| Some(g.0)).collect();
            carets.push(Some(text.len()));
            carets.push(None);
            let mut starts = vec![FieldView::start(), FieldView::end()];
            starts.extend((0..=total + 1).map(|f| FieldView::start().scrolled(f as isize)));
            for width in 0..=12 {
                for start in &starts {
                    for &caret in &carets {
                        let case = format!("{text:?} w{width} {start:?} caret {caret:?}");
                        let once = start.with_width(width).resolve(text, caret);
                        assert_eq!(once.resolve(text, caret), once, "idempotent: {case}");
                        let spans = once.spans(text, caret, None, &styles());
                        let drawn_width: usize = spans
                            .iter()
                            .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                            .sum();
                        assert!(drawn_width <= width, "fits: {case}");
                        let Some(caret) = caret else { continue };
                        let (cc, cw, expected) = match laid_out.iter().find(|g| g.0 == caret) {
                            Some(&(byte, col, w)) => {
                                let end = laid_out
                                    .iter()
                                    .find(|g| g.0 > byte)
                                    .map_or(text.len(), |g| g.0);
                                let g = &text[byte..end];
                                let shown = if UnicodeWidthStr::width(g) == 0 {
                                    "·"
                                } else {
                                    g
                                };
                                (col, w, shown.to_string())
                            }
                            None => (total, 1, " ".to_string()),
                        };
                        if width == 0 || cw > width {
                            continue;
                        }
                        assert!(
                            cells(&spans).contains(&(expected, styles().caret)),
                            "caret drawn whole: {case}"
                        );
                        let col = cc - once.first_col();
                        assert_eq!(once.offset_at(text, Some(caret), col), caret, "hit: {case}");
                    }
                }
            }
        }
    }

    #[test]
    fn selection_and_caret_styles() {
        let spans = view(10).spans("abcdef", Some(3), Some(1..3), &styles());
        let s = styles();
        assert_eq!(
            cells(&spans),
            vec![
                ("a".to_string(), s.value),
                ("b".to_string(), s.selection),
                ("c".to_string(), s.selection),
                ("d".to_string(), s.caret),
                ("e".to_string(), s.value),
                ("f".to_string(), s.value),
            ]
        );
    }

    #[test]
    fn scrolled_saturates() {
        assert_eq!(FieldView::start().scrolled(-1), FieldView::start());
        assert_eq!(FieldView::end().scrolled(1), FieldView::end());
    }
}
