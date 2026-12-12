//! The PDF file: numbered objects, streams (Flate compressed), the
//! cross-reference table and the trailer (PDF 1.7, ISO 32000-1 §7).

use std::fmt::Write as _;
use std::io::Write as _;

/// An object number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Ref(pub(crate) u32);

impl std::fmt::Display for Ref {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} 0 R", self.0)
    }
}

/// The file being written: objects are written as they are made, in any
/// order; [`FileWriter::finish`] adds the cross-reference table.
#[derive(Debug)]
pub(crate) struct FileWriter {
    out: Vec<u8>,
    /// Byte offset of each object (index = number - 1; 0: not written).
    offsets: Vec<usize>,
}

impl FileWriter {
    pub(crate) fn new() -> FileWriter {
        let mut out = Vec::with_capacity(1 << 16);
        // A binary comment so transfer programs treat the file as binary.
        out.extend_from_slice(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n");
        FileWriter {
            out,
            offsets: Vec::new(),
        }
    }

    /// A new object number (written later with [`FileWriter::object`]).
    pub(crate) fn alloc(&mut self) -> Ref {
        self.offsets.push(0);
        Ref(u32::try_from(self.offsets.len()).unwrap_or(u32::MAX))
    }

    /// Writes object `r` with `body` (a PDF value).
    pub(crate) fn object(&mut self, r: Ref, body: &str) {
        self.begin(r);
        self.out.extend_from_slice(body.as_bytes());
        self.out.extend_from_slice(b"\nendobj\n");
    }

    /// Writes stream object `r`: `dict` holds the entries besides
    /// `/Length` and `/Filter` (without `<<` `>>`); `data` is compressed
    /// when that makes it smaller and `compress` is set.
    pub(crate) fn stream(&mut self, r: Ref, dict: &str, data: &[u8], compress: bool) {
        let packed = if compress && data.len() > 32 {
            let mut z = flate2::write::ZlibEncoder::new(
                Vec::with_capacity(data.len() / 2),
                flate2::Compression::new(6),
            );
            // (Writing into a Vec cannot fail.)
            let _ = z.write_all(data);
            z.finish().ok().filter(|z| z.len() < data.len())
        } else {
            None
        };
        self.begin(r);
        let (filter, bytes) = match &packed {
            Some(z) => (" /Filter /FlateDecode", z.as_slice()),
            None => ("", data),
        };
        let head = format!("<< {dict} /Length {}{filter} >>\nstream\n", bytes.len());
        self.out.extend_from_slice(head.as_bytes());
        self.out.extend_from_slice(bytes);
        self.out.extend_from_slice(b"\nendstream\nendobj\n");
    }

    /// Writes stream object `r` whose data is already encoded with
    /// `filter` (e.g. `/DCTDecode`).
    pub(crate) fn stream_filtered(&mut self, r: Ref, dict: &str, filter: &str, data: &[u8]) {
        self.begin(r);
        let head = format!(
            "<< {dict} /Length {} /Filter {filter} >>\nstream\n",
            data.len()
        );
        self.out.extend_from_slice(head.as_bytes());
        self.out.extend_from_slice(data);
        self.out.extend_from_slice(b"\nendstream\nendobj\n");
    }

    fn begin(&mut self, r: Ref) {
        if let Some(o) = self.offsets.get_mut(r.0 as usize - 1) {
            *o = self.out.len();
        }
        self.out
            .extend_from_slice(format!("{} 0 obj\n", r.0).as_bytes());
    }

    /// The finished file, with `root` as the catalog and `info` as the
    /// document information dictionary.
    pub(crate) fn finish(mut self, root: Ref, info: Ref, id: &[u8; 16]) -> Vec<u8> {
        // Objects allocated but never written become free entries.
        let xref = self.out.len();
        let mut table = format!("xref\n0 {}\n0000000000 65535 f \n", self.offsets.len() + 1);
        for o in &self.offsets {
            if *o == 0 {
                table.push_str("0000000000 65535 f \n");
            } else {
                let _ = writeln!(table, "{o:010} 00000 n ");
            }
        }
        let hex: String = id.iter().map(|b| format!("{b:02X}")).collect();
        let _ = write!(
            table,
            "trailer\n<< /Size {} /Root {root} /Info {info} /ID [<{hex}> <{hex}>] >>\nstartxref\n{xref}\n%%EOF\n",
            self.offsets.len() + 1
        );
        self.out.extend_from_slice(table.as_bytes());
        self.out
    }
}

/// A real number for a content stream or a dictionary: at most 4 decimals,
/// no exponent, no trailing zeros; non-finite values become 0.
pub(crate) fn num(v: f32) -> String {
    let mut s = String::new();
    push_num(&mut s, v);
    s
}

/// Appends [`num`]`(v)` to `out`.
pub(crate) fn push_num(out: &mut String, v: f32) {
    let v = if v.is_finite() {
        v.clamp(-32_000_000.0, 32_000_000.0)
    } else {
        0.0
    };
    let r = (f64::from(v) * 10_000.0).round() / 10_000.0;
    if r == r.trunc() {
        let _ = write!(out, "{}", r as i64);
        return;
    }
    let start = out.len();
    let _ = write!(out, "{r:.4}");
    while out.ends_with('0') {
        out.pop();
    }
    if out.ends_with('.') {
        out.pop();
    }
    if &out[start..] == "-0" {
        out.truncate(start);
        out.push('0');
    }
}

/// A PDF text string (UTF-16BE with a byte order mark unless ASCII).
pub(crate) fn text_string(s: &str) -> String {
    let s: String = s.chars().filter(|c| !c.is_control()).take(4096).collect();
    if s.bytes().all(|b| (0x20..0x7F).contains(&b)) {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('(');
        for c in s.chars() {
            if matches!(c, '(' | ')' | '\\') {
                out.push('\\');
            }
            out.push(c);
        }
        out.push(')');
        out
    } else {
        let mut out = String::from("<FEFF");
        for u in s.encode_utf16() {
            let _ = write!(out, "{u:04X}");
        }
        out.push('>');
        out
    }
}

/// A PDF name from arbitrary text (`#xx` escapes for anything but
/// regular ASCII characters).
pub(crate) fn name(s: &str) -> String {
    let mut out = String::from("/");
    for b in s.bytes().take(120) {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'+' {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "#{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(num(1.0), "1");
        assert_eq!(num(-0.00001), "0");
        assert_eq!(num(0.5), "0.5");
        assert_eq!(num(1.23456), "1.2346");
        assert_eq!(num(f32::NAN), "0");
        assert_eq!(num(-3.25), "-3.25");
    }

    #[test]
    fn strings_and_names() {
        assert_eq!(text_string("a(b)"), "(a\\(b\\))");
        assert_eq!(text_string("é"), "<FEFF00E9>");
        assert_eq!(name("Arial Bold"), "/Arial#20Bold");
    }

    #[test]
    fn xref_offsets() {
        let mut w = FileWriter::new();
        let a = w.alloc();
        let b = w.alloc();
        w.object(b, "<< /B 1 >>");
        w.object(a, "<< /A 1 >>");
        let out = w.finish(a, b, &[0; 16]);
        let find = |pat: &[u8]| out.windows(pat.len()).position(|w| w == pat);
        let at = |n: u32| find(format!("\n{n} 0 obj").as_bytes()).unwrap() + 1;
        let entries = format!("{:010} 00000 n \n{:010} 00000 n ", at(1), at(2));
        assert!(find(entries.as_bytes()).is_some());
    }
}
