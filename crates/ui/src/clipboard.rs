//! The clipboard as the toolkit sees it: text fields copy, cut and paste
//! through a [`Clipboard`] owned by the [`crate::Ui`]. The application
//! installs the system clipboard ([`crate::Ui::set_clipboard`]); without
//! one, an in-memory clipboard keeps copies inside the window (tests,
//! headless shells).

/// Plain-text clipboard access.
pub trait Clipboard: 'static {
    /// The clipboard text (`None`: empty, not text or unavailable).
    fn read_text(&mut self) -> Option<String>;
    /// Replaces the clipboard content with `text`.
    fn write_text(&mut self, text: &str);
}

/// A clipboard that lives in memory (the default).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MemoryClipboard {
    /// The current text.
    pub text: Option<String>,
}

impl Clipboard for MemoryClipboard {
    fn read_text(&mut self) -> Option<String> {
        self.text.clone()
    }

    fn write_text(&mut self, text: &str) {
        self.text = Some(text.to_owned());
    }
}

/// Text pasted into a single-line field, as Chrome cleans it: line breaks
/// (with the blanks around them) and tabs become one space, other control
/// characters are dropped, and leading and trailing white space is
/// trimmed.
pub fn sanitize_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for line in text.split(['\n', '\r']) {
        if line.trim().is_empty() {
            pending_space |= !out.is_empty();
            continue;
        }
        if pending_space && !out.is_empty() {
            // The line break between two lines: one space.
            while out.ends_with(char::is_whitespace) {
                out.pop();
            }
            out.push(' ');
            out.push_str(line.trim_start());
        } else {
            out.push_str(line);
        }
        pending_space = true;
    }
    let out: String = out
        .chars()
        .filter_map(|c| match c {
            '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizing() {
        assert_eq!(sanitize_single_line("  example.com \n"), "example.com");
        assert_eq!(sanitize_single_line("a\nb"), "a b");
        assert_eq!(sanitize_single_line("a  \r\n  b\n\nc"), "a b c");
        assert_eq!(sanitize_single_line("a\tb\u{7}"), "a b");
        assert_eq!(sanitize_single_line("\n\n"), "");
        assert_eq!(sanitize_single_line("one two"), "one two");
    }
}
