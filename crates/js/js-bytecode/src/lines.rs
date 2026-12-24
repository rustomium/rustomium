//! Lines and columns of positions in source texts.
//!
//! Scripts read `error.stack` in earnest (React describes a component by
//! throwing in it, loggers and bot checks ask who called them), and each
//! frame of a trace is a position in a bundle of megabytes, often on one
//! line. An index of the last sources asked about has the line and column
//! at every [`BLOCK`] bytes, so a position costs the scan of one block and
//! not of all the text before it. It grows as far as positions are asked
//! for.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

/// Bytes between two marks of an index (shorter texts have none).
const BLOCK: usize = 4 << 10;
/// Sources with an index.
const MAX_SOURCES: usize = 32;

/// Line and column (UTF-16 code units), both 0-based.
#[derive(Clone, Copy, Default)]
struct Mark {
    line: u32,
    col: u32,
}

impl Mark {
    /// The position `text` further on.
    fn after(self, text: &[u8]) -> Mark {
        let (line, col, rest) = match text.iter().rposition(|&b| b == b'\n') {
            Some(i) => {
                let lines = text[..=i].iter().filter(|&&b| b == b'\n').count();
                (self.line + lines as u32, 0, &text[i + 1..])
            }
            None => (self.line, self.col, text),
        };
        Mark {
            line,
            col: col + utf16_len(rest),
        }
    }
}

/// UTF-16 code units of UTF-8 `text`: one per character, two for those of
/// four bytes.
fn utf16_len(text: &[u8]) -> u32 {
    let chars = text.iter().filter(|&&b| b & 0xc0 != 0x80).count();
    let pairs = text.iter().filter(|&&b| b >= 0xf0).count();
    (chars + pairs) as u32
}

struct Index {
    source: Weak<str>,
    /// `marks[i]` is the position of byte `i * BLOCK`.
    marks: Vec<Mark>,
}

thread_local! {
    /// The most recently used last.
    static INDEXES: RefCell<Vec<Index>> = const { RefCell::new(Vec::new()) };
}

/// 1-based line and column (UTF-16 code units) of byte `offset` in
/// `source`.
pub(crate) fn line_col(source: &Rc<str>, offset: u32) -> (u32, u32) {
    let text = source.as_bytes();
    let end = (offset as usize).min(text.len());
    let block = end / BLOCK;
    let from = if block == 0 {
        Mark::default()
    } else {
        INDEXES.with_borrow_mut(|all| {
            match all
                .iter()
                .rposition(|i| std::ptr::addr_eq(i.source.as_ptr(), Rc::as_ptr(source)))
            {
                Some(i) => all[i..].rotate_left(1),
                None => {
                    all.retain(|i| i.source.strong_count() > 0);
                    if all.len() == MAX_SOURCES {
                        all.remove(0);
                    }
                    all.push(Index {
                        source: Rc::downgrade(source),
                        marks: vec![Mark::default()],
                    });
                }
            }
            let marks = &mut all.last_mut().expect("just added").marks;
            while marks.len() <= block {
                let i = marks.len();
                marks.push(marks[i - 1].after(&text[(i - 1) * BLOCK..i * BLOCK]));
            }
            marks[block]
        })
    };
    let at = from.after(&text[block * BLOCK..end]);
    (at.line + 1, at.col + 1)
}

/// Forgets the indexes of sources that are gone (which hold their memory).
pub(crate) fn release_dead() {
    INDEXES.with_borrow_mut(|all| all.retain(|i| i.source.strong_count() > 0));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As the definition says, a character at a time.
    fn slow(source: &str, offset: usize) -> (u32, u32) {
        let before = &source[..offset];
        let line = before.matches('\n').count() as u32 + 1;
        let start = before.rfind('\n').map_or(0, |i| i + 1);
        (line, before[start..].encode_utf16().count() as u32 + 1)
    }

    #[test]
    fn positions_agree_with_a_scan() {
        let mut texts = vec![String::new(), "a\nb".into(), "x".repeat(3 * BLOCK)];
        // Lines of growing lengths with characters of one to four bytes
        // across the blocks' ends.
        let mut s = String::new();
        for i in 0..400 {
            s.push_str(&"aé€😀".repeat(i % 37));
            s.push_str(if i % 5 == 0 { "\r\n" } else { "\n" });
        }
        s.push_str(&"é😀".repeat(2 * BLOCK));
        texts.push(s);
        for t in &texts {
            let source: Rc<str> = Rc::from(&**t);
            let at: Vec<usize> = (0..=t.len()).filter(|&i| t.is_char_boundary(i)).collect();
            // From the end, then all over: indexes grow and are reused.
            for &i in at.iter().rev().step_by(997).chain(at.iter().step_by(61)) {
                assert_eq!(line_col(&source, i as u32), slow(t, i), "byte {i}");
            }
            // Past the end is the end.
            assert_eq!(line_col(&source, u32::MAX), slow(t, t.len()));
        }
    }

    #[test]
    fn indexes_are_few_and_go_with_their_sources() {
        let text = "y\n".repeat(BLOCK);
        let sources: Vec<Rc<str>> = (0..MAX_SOURCES + 5).map(|_| Rc::from(&*text)).collect();
        for _ in 0..2 {
            for s in &sources {
                assert_eq!(line_col(s, 2 * BLOCK as u32), (BLOCK as u32 + 1, 1));
            }
        }
        assert_eq!(INDEXES.with_borrow(Vec::len), MAX_SOURCES);
        drop(sources);
        release_dead();
        assert_eq!(INDEXES.with_borrow(Vec::len), 0);
    }
}
