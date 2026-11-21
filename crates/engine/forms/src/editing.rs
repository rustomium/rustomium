//! Text editing of `input` and `textarea` values: insertion (typing, IME
//! commits, paste), deletion by grapheme or word, caret movement and
//! selection. Offsets are byte offsets on grapheme boundaries.

use rustomium_dom::forms::{SelectionDirection, TextSelection};
use rustomium_text::segment;

/// The outcome of an edit, for `beforeinput` / `input` events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    /// `InputEvent.inputType` (`insertText`, `deleteContentBackward`, …).
    pub input_type: &'static str,
    /// `InputEvent.data`.
    pub data: Option<String>,
}

/// A text value being edited, with its selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    /// The text.
    pub text: String,
    /// The selection.
    pub sel: TextSelection,
    /// Whether line breaks are allowed (`textarea`).
    pub multiline: bool,
    /// The maximum length in UTF-16 code units (`maxlength`), if any.
    pub max_length: Option<usize>,
}

fn clamp_boundary(text: &str, mut i: usize) -> usize {
    i = i.min(text.len());
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

impl Editor {
    /// An editor over `text` with selection `sel` (clamped).
    pub fn new(text: String, sel: TextSelection, multiline: bool) -> Editor {
        let start = clamp_boundary(&text, sel.start);
        let end = clamp_boundary(&text, sel.end).max(start);
        Editor {
            sel: TextSelection {
                start,
                end,
                direction: sel.direction,
            },
            text,
            multiline,
            max_length: None,
        }
    }

    /// The selected text.
    pub fn selected_text(&self) -> &str {
        &self.text[self.sel.start..self.sel.end]
    }

    /// The caret (moving end of the selection).
    pub fn caret(&self) -> usize {
        self.sel.focus()
    }

    fn set_caret(&mut self, at: usize) {
        self.sel = TextSelection::caret(clamp_boundary(&self.text, at));
    }

    /// Moves the caret to `to`; with `extend`, extends the selection from
    /// its anchor instead.
    pub fn move_to(&mut self, to: usize, extend: bool) {
        let to = clamp_boundary(&self.text, to);
        if !extend {
            self.set_caret(to);
            return;
        }
        let anchor = self.sel.anchor();
        self.sel = if to < anchor {
            TextSelection {
                start: to,
                end: anchor,
                direction: SelectionDirection::Backward,
            }
        } else {
            TextSelection {
                start: anchor,
                end: to,
                direction: if to == anchor {
                    SelectionDirection::None
                } else {
                    SelectionDirection::Forward
                },
            }
        };
    }

    /// Selects everything.
    pub fn select_all(&mut self) {
        self.sel = TextSelection {
            start: 0,
            end: self.text.len(),
            direction: SelectionDirection::Forward,
        };
    }

    /// Selects the word at `offset` (double click).
    pub fn select_word_at(&mut self, offset: usize) {
        if let Some(w) = segment::word_at(&self.text, offset) {
            self.sel = TextSelection {
                start: w.start,
                end: w.end,
                direction: SelectionDirection::Forward,
            };
        }
    }

    /// Caret left / right by grapheme (or word); a non-empty selection
    /// collapses to its edge first.
    pub fn move_horizontal(&mut self, forward: bool, word: bool, extend: bool) {
        if !extend && !self.sel.is_collapsed() {
            let at = if forward {
                self.sel.end
            } else {
                self.sel.start
            };
            self.set_caret(at);
            return;
        }
        let from = self.caret();
        let to = match (forward, word) {
            (true, false) => segment::next_grapheme_boundary(&self.text, from),
            (false, false) => segment::prev_grapheme_boundary(&self.text, from),
            (true, true) => segment::next_word_boundary(&self.text, from),
            (false, true) => segment::prev_word_boundary(&self.text, from),
        };
        self.move_to(to, extend);
    }

    /// Start / end of the current line (the whole value for single-line).
    pub fn line_edge(&self, end: bool) -> usize {
        let c = self.caret();
        if end {
            self.text[c..].find('\n').map_or(self.text.len(), |i| c + i)
        } else {
            self.text[..c].rfind('\n').map_or(0, |i| i + 1)
        }
    }

    /// Home / End.
    pub fn move_line_edge(&mut self, end: bool, extend: bool) {
        let to = self.line_edge(end);
        self.move_to(to, extend);
    }

    /// Start / end of the whole text (Ctrl+Home / Ctrl+End).
    pub fn move_document_edge(&mut self, end: bool, extend: bool) {
        let to = if end { self.text.len() } else { 0 };
        self.move_to(to, extend);
    }

    fn normalize_insert(&self, s: &str) -> String {
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        let mut s = if self.multiline {
            s
        } else {
            s.chars().filter(|&c| c != '\n').collect()
        };
        if let Some(max) = self.max_length {
            let remaining = max.saturating_sub(
                self.text.encode_utf16().count() - self.selected_text().encode_utf16().count(),
            );
            let mut units = 0;
            let mut cut = s.len();
            for (i, c) in s.char_indices() {
                units += c.len_utf16();
                if units > remaining {
                    cut = i;
                    break;
                }
            }
            s.truncate(cut);
        }
        s
    }

    /// Replaces the selection with `s` (typing, IME commit, paste).
    /// Returns `None` if nothing changed.
    pub fn insert(&mut self, s: &str, input_type: &'static str) -> Option<Edit> {
        let s = self.normalize_insert(s);
        if s.is_empty() && self.sel.is_collapsed() {
            return None;
        }
        let (a, b) = (self.sel.start, self.sel.end);
        self.text.replace_range(a..b, &s);
        self.set_caret(a + s.len());
        Some(Edit {
            input_type,
            data: Some(s),
        })
    }

    /// Inserts a line break (`textarea` Enter).
    pub fn insert_line_break(&mut self) -> Option<Edit> {
        if !self.multiline {
            return None;
        }
        let mut e = self.insert("\n", "insertLineBreak")?;
        e.data = None;
        Some(e)
    }

    /// Deletes the selection, or the grapheme / word before (`forward:
    /// false`) or after the caret.
    pub fn delete(&mut self, forward: bool, word: bool) -> Option<Edit> {
        let (a, b) = if !self.sel.is_collapsed() {
            (self.sel.start, self.sel.end)
        } else {
            let c = self.caret();
            let other = match (forward, word) {
                (true, false) => segment::next_grapheme_boundary(&self.text, c),
                (false, false) => segment::prev_grapheme_boundary(&self.text, c),
                (true, true) => segment::next_word_boundary(&self.text, c),
                (false, true) => segment::prev_word_boundary(&self.text, c),
            };
            (c.min(other), c.max(other))
        };
        if a == b {
            return None;
        }
        self.text.replace_range(a..b, "");
        self.set_caret(a);
        let input_type = match (forward, word) {
            (true, false) => "deleteContentForward",
            (false, false) => "deleteContentBackward",
            (true, true) => "deleteWordForward",
            (false, true) => "deleteWordBackward",
        };
        Some(Edit {
            input_type,
            data: None,
        })
    }

    /// Cuts the selection; returns the removed text.
    pub fn cut(&mut self) -> Option<(String, Edit)> {
        if self.sel.is_collapsed() {
            return None;
        }
        let t = self.selected_text().to_owned();
        let (a, b) = (self.sel.start, self.sel.end);
        self.text.replace_range(a..b, "");
        self.set_caret(a);
        Some((
            t,
            Edit {
                input_type: "deleteByCut",
                data: None,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed(text: &str, at: usize) -> Editor {
        Editor::new(text.into(), TextSelection::caret(at), false)
    }

    #[test]
    fn typing_and_backspace() {
        let mut e = ed("", 0);
        e.insert("h", "insertText");
        e.insert("i", "insertText");
        assert_eq!(e.text, "hi");
        assert_eq!(e.caret(), 2);
        let r = e.delete(false, false).expect("deleted");
        assert_eq!(r.input_type, "deleteContentBackward");
        assert_eq!(e.text, "h");
        assert!(ed("", 0).delete(false, false).is_none());
    }

    #[test]
    fn graphemes_are_atomic() {
        // "e" + combining acute accent, then a flag (two regional indicators).
        let s = "ae\u{301}\u{1F1EB}\u{1F1F7}";
        let mut e = ed(s, s.len());
        e.delete(false, false);
        assert_eq!(e.text, "ae\u{301}");
        e.move_horizontal(false, false, false);
        assert_eq!(e.caret(), 1);
        e.delete(true, false);
        assert_eq!(e.text, "a");
    }

    #[test]
    fn words_and_selection() {
        let mut e = ed("hello brave world", 17);
        e.delete(false, true);
        assert_eq!(e.text, "hello brave ");
        e.move_to(0, false);
        e.move_horizontal(true, true, true);
        assert_eq!(e.selected_text(), "hello");
        e.insert("bye", "insertText");
        assert_eq!(e.text, "bye brave ");
        e.select_all();
        assert_eq!(e.selected_text(), "bye brave ");
        let (cut, _) = e.cut().expect("cut");
        assert_eq!(cut, "bye brave ");
        assert_eq!(e.text, "");
    }

    #[test]
    fn single_line_strips_newlines_and_respects_maxlength() {
        let mut e = ed("", 0);
        e.max_length = Some(4);
        e.insert("ab\ncdef", "insertFromPaste");
        assert_eq!(e.text, "abcd");
        assert!(e.insert("x", "insertText").is_none());
        let mut t = Editor::new("ab".into(), TextSelection::caret(1), true);
        t.insert_line_break();
        assert_eq!(t.text, "a\nb");
        assert_eq!(t.line_edge(true), 3);
        assert_eq!(t.line_edge(false), 2);
    }

    #[test]
    fn backward_extension() {
        let mut e = ed("abc", 2);
        e.move_horizontal(false, false, true);
        e.move_horizontal(false, false, true);
        assert_eq!((e.sel.start, e.sel.end), (0, 2));
        assert_eq!(e.sel.direction, SelectionDirection::Backward);
        e.move_horizontal(true, false, false);
        assert_eq!(e.caret(), 2);
    }
}
