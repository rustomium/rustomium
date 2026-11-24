//! EBML (RFC 8794) primitives over byte slices: variable-length integers,
//! element headers, typed values and a child iterator. No I/O; shared by
//! the WebM file driver and (M3) the MSE byte-stream parser.

use super::{DemuxError, corrupt};

/// `EBML` header element.
pub const ID_EBML: u32 = 0x1A45_DFA3;
/// `DocType` (inside `EBML`).
pub const ID_DOC_TYPE: u32 = 0x4282;
/// `Void` (padding, anywhere).
pub const ID_VOID: u32 = 0xEC;
/// `CRC-32` (anywhere).
pub const ID_CRC32: u32 = 0xBF;

/// Longest element ID (Matroska IDs are 1 to 4 bytes).
pub const MAX_ID_LEN: usize = 4;
/// Longest element size field.
pub const MAX_SIZE_LEN: usize = 8;
/// Longest element header.
pub const MAX_HEADER_LEN: usize = MAX_ID_LEN + MAX_SIZE_LEN;

/// An element header: its ID, data size and the header's length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElementHeader {
    /// Element ID, marker bits included (as the specs write IDs).
    pub id: u32,
    /// Data size; `None` for "unknown" (all value bits set: live streams).
    pub size: Option<u64>,
    /// Bytes of ID and size field.
    pub header_len: usize,
}

/// Length of a vint from its first byte (`None` for 0x00: longer than 8).
fn vint_len(first: u8) -> Option<usize> {
    (first != 0).then(|| first.leading_zeros() as usize + 1)
}

/// An element ID at the start of `buf`: `Ok(None)` if more bytes are
/// needed.
pub fn read_id(buf: &[u8]) -> Result<Option<(u32, usize)>, DemuxError> {
    let Some(&first) = buf.first() else {
        return Ok(None);
    };
    let len = vint_len(first)
        .filter(|&l| l <= MAX_ID_LEN)
        .ok_or_else(|| corrupt("invalid element ID"))?;
    let Some(bytes) = buf.get(..len) else {
        return Ok(None);
    };
    let id = bytes.iter().fold(0u32, |v, &b| (v << 8) | u32::from(b));
    Ok(Some((id, len)))
}

/// An unsigned vint (marker stripped) at the start of `buf`, with its
/// length and whether all value bits are set (the "unknown" size).
fn read_vint(buf: &[u8]) -> Result<Option<(u64, usize, bool)>, DemuxError> {
    let Some(&first) = buf.first() else {
        return Ok(None);
    };
    let len = vint_len(first).ok_or_else(|| corrupt("invalid variable-length integer"))?;
    let Some(bytes) = buf.get(..len) else {
        return Ok(None);
    };
    let mask = if len == 8 { 0 } else { 0xFFu8 >> len };
    let value = bytes[1..]
        .iter()
        .fold(u64::from(first & mask), |v, &b| (v << 8) | u64::from(b));
    let all_ones = value == (1u64 << (7 * len)) - 1;
    Ok(Some((value, len, all_ones)))
}

/// An element size at the start of `buf` (`None` inside = unknown size).
pub fn read_size(buf: &[u8]) -> Result<Option<(Option<u64>, usize)>, DemuxError> {
    Ok(read_vint(buf)?.map(|(v, len, unknown)| ((!unknown).then_some(v), len)))
}

/// An unsigned vint value (EBML lacing's first size, Block track number).
pub fn read_uvint(buf: &[u8]) -> Result<Option<(u64, usize)>, DemuxError> {
    Ok(read_vint(buf)?.map(|(v, len, _)| (v, len)))
}

/// A signed vint (EBML lacing size differences): the unsigned value minus
/// `2^(7·len−1) − 1`.
pub fn read_svint(buf: &[u8]) -> Result<Option<(i64, usize)>, DemuxError> {
    Ok(read_vint(buf)?.map(|(v, len, _)| {
        let bias = (1i64 << (7 * len - 1)) - 1;
        // `v` < 2^56, so the subtraction cannot overflow.
        (v as i64 - bias, len)
    }))
}

/// An element header at the start of `buf`: `Ok(None)` if more bytes are
/// needed (at most [`MAX_HEADER_LEN`]).
pub fn element_header(buf: &[u8]) -> Result<Option<ElementHeader>, DemuxError> {
    let Some((id, id_len)) = read_id(buf)? else {
        return Ok(None);
    };
    let Some((size, size_len)) = read_size(&buf[id_len..])? else {
        return Ok(None);
    };
    Ok(Some(ElementHeader {
        id,
        size,
        header_len: id_len + size_len,
    }))
}

/// An unsigned integer element (0 to 8 bytes, big-endian).
pub fn uint(data: &[u8]) -> Result<u64, DemuxError> {
    if data.len() > 8 {
        return Err(corrupt("integer element too long"));
    }
    Ok(data.iter().fold(0u64, |v, &b| (v << 8) | u64::from(b)))
}

/// A signed integer element (0 to 8 bytes, big-endian two's complement).
pub fn int(data: &[u8]) -> Result<i64, DemuxError> {
    let u = uint(data)?;
    if data.is_empty() {
        return Ok(0);
    }
    let shift = 64 - 8 * data.len() as u32;
    // Sign-extend from the element's width.
    Ok(((u << shift) as i64) >> shift)
}

/// A float element (0, 4 or 8 bytes).
pub fn float(data: &[u8]) -> Result<f64, DemuxError> {
    match data.len() {
        0 => Ok(0.0),
        4 => Ok(f64::from(f32::from_be_bytes([
            data[0], data[1], data[2], data[3],
        ]))),
        8 => {
            let mut b = [0u8; 8];
            b.copy_from_slice(data);
            Ok(f64::from_be_bytes(b))
        }
        _ => Err(corrupt("float element of invalid size")),
    }
}

/// A string element (ASCII or UTF-8, NUL-padded).
pub fn string(data: &[u8]) -> String {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    String::from_utf8_lossy(&data[..end]).into_owned()
}

/// The children of a master element whose data is in memory: yields
/// `(id, data)`. Unknown sizes and children running past the parent are
/// errors (after which the iterator ends).
#[derive(Debug, Clone)]
pub struct Children<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Children<'a> {
    /// Iterates the elements in `data`.
    pub fn new(data: &'a [u8]) -> Self {
        Children { data, pos: 0 }
    }
}

impl<'a> Iterator for Children<'a> {
    type Item = Result<(u32, &'a [u8]), DemuxError>;

    fn next(&mut self) -> Option<Self::Item> {
        let rest = self.data.get(self.pos..).filter(|r| !r.is_empty())?;
        let child = (|| {
            let h = element_header(rest)?.ok_or_else(|| corrupt("truncated element header"))?;
            let size = h
                .size
                .ok_or_else(|| corrupt("unknown size inside a sized element"))?;
            let end = usize::try_from(size)
                .ok()
                .and_then(|s| h.header_len.checked_add(s))
                .filter(|&e| e <= rest.len())
                .ok_or_else(|| corrupt("element larger than its parent"))?;
            Ok((h.id, &rest[h.header_len..end], end))
        })();
        match child {
            Ok((id, data, end)) => {
                self.pos += end;
                Some(Ok((id, data)))
            }
            Err(e) => {
                self.pos = self.data.len();
                Some(Err(e))
            }
        }
    }
}

/// The DocType of an `EBML` header element's data, checked to be WebM or
/// Matroska.
pub fn parse_ebml_header(data: &[u8]) -> Result<String, DemuxError> {
    let mut doc_type = None;
    for child in Children::new(data) {
        let (id, d) = child?;
        if id == ID_DOC_TYPE {
            doc_type = Some(string(d));
        }
    }
    // Absent DocType defaults to "matroska" (RFC 8794 §11.2.6).
    let doc_type = doc_type.unwrap_or_else(|| "matroska".into());
    match doc_type.as_str() {
        "webm" | "matroska" => Ok(doc_type),
        other => Err(DemuxError::Unsupported(format!(
            "EBML document type {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vints() {
        assert_eq!(
            read_id(&[0x1A, 0x45, 0xDF, 0xA3]).unwrap(),
            Some((ID_EBML, 4))
        );
        assert_eq!(read_id(&[0x1A, 0x45]).unwrap(), None);
        assert!(read_id(&[0x08, 0, 0, 0, 0]).is_err());
        assert!(read_id(&[0x00]).is_err());
        assert_eq!(read_size(&[0x81]).unwrap(), Some((Some(1), 1)));
        assert_eq!(read_size(&[0xFF]).unwrap(), Some((None, 1)));
        assert_eq!(read_size(&[0x40, 0x02]).unwrap(), Some((Some(2), 2)));
        assert_eq!(
            read_size(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]).unwrap(),
            Some((None, 8))
        );
        assert_eq!(
            read_size(&[0x01, 0, 0, 0, 0, 0, 0, 5]).unwrap(),
            Some((Some(5), 8))
        );
        assert!(read_size(&[0x00, 1]).is_err());
        assert_eq!(read_svint(&[0x80 | 63]).unwrap(), Some((0, 1)));
        assert_eq!(read_svint(&[0x80]).unwrap(), Some((-63, 1)));
        assert_eq!(read_svint(&[0x40, 0x00]).unwrap(), Some((-8191, 2)));
    }

    #[test]
    fn values() {
        assert_eq!(uint(&[]).unwrap(), 0);
        assert_eq!(uint(&[1, 0]).unwrap(), 256);
        assert!(uint(&[0; 9]).is_err());
        assert_eq!(int(&[0xFF]).unwrap(), -1);
        assert_eq!(int(&[0xFF, 0xFE]).unwrap(), -2);
        assert_eq!(int(&[0x7F]).unwrap(), 127);
        assert_eq!(float(&1.5f32.to_be_bytes()).unwrap(), 1.5);
        assert_eq!(float(&2.25f64.to_be_bytes()).unwrap(), 2.25);
        assert!(float(&[0; 3]).is_err());
        assert_eq!(string(b"webm\0\0"), "webm");
    }

    #[test]
    fn children_are_bounded() {
        let data = [0x42, 0x82, 0x84, b'w', b'e', b'b', b'm', 0xEC, 0x80];
        let kids: Vec<_> = Children::new(&data).collect::<Result<_, _>>().unwrap();
        assert_eq!(kids, vec![(ID_DOC_TYPE, &b"webm"[..]), (ID_VOID, &[][..])]);
        // A child claiming more than its parent has.
        let bad = [0x42, 0x82, 0x88, b'w'];
        let mut it = Children::new(&bad);
        assert!(it.next().unwrap().is_err());
        assert!(it.next().is_none());
        // Unknown size inside a sized parent.
        assert!(Children::new(&[0xEC, 0xFF]).next().unwrap().is_err());
        assert_eq!(parse_ebml_header(&data).unwrap(), "webm");
        let mkv = [0x42, 0x82, 0x83, b'a', b'v', b'i'];
        assert!(matches!(
            parse_ebml_header(&mkv),
            Err(DemuxError::Unsupported(_))
        ));
    }
}
