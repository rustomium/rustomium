//! The serialized form of IndexedDB values (the structured clone of a
//! JavaScript value, produced by `storage.js` in `rustomium-bindings`).
//!
//! The storage service never runs script, but it must evaluate index key
//! paths on stored values (<https://w3c.github.io/IndexedDB/#evaluate-a-key-path-on-a-value>)
//! and turn the results into keys. This module parses the format into an
//! arena of nodes for that. Values come from untrusted renderers: parsing is
//! bounded (depth, sizes) and never panics.
//!
//! Format: a version byte (`1`), then one value. Little endian.
//!
//! | Tag | Value | Payload |
//! |---|---|---|
//! | `00`..`03` | `undefined`, `null`, `false`, `true` | |
//! | `04` | number | f64 |
//! | `05` | string | u32 code units, then that many u16 |
//! | `06` | bigint | string payload (decimal) |
//! | `07` | back reference | u32 object id |
//! | `10` | object | u32 n, n × (string payload, value) |
//! | `11` | array | u32 length, u32 n, n × (string payload, value) |
//! | `12` | `Date` | f64 |
//! | `13` | `RegExp` | source, flags (string payloads) |
//! | `14` | `ArrayBuffer` | u32 length, bytes |
//! | `15` | typed array | u8 kind, value (the buffer), u32 byte offset, u32 length |
//! | `16` | `DataView` | value (the buffer), u32 byte offset, u32 byte length |
//! | `17` | `Map` | u32 n, n × (value, value) |
//! | `18` | `Set` | u32 n, n × value |
//! | `19` | `Boolean` object | u8 |
//! | `1A` | `Number` object | f64 |
//! | `1B` | `String` object | string payload |
//! | `1C` | `Error` | name, message (string payloads) |
//! | `1D` | `Blob` | type (string payload), u32 length, bytes |
//! | `1E` | `File` | name, type (string payloads), f64 lastModified, u32 length, bytes |
//! | `1F` | `BigInt` object | string payload |
//! | `20` | `DOMException` | message, name (string payloads) |
//! | `21` | `ImageData` | u32 width, u32 height, colour space (string payload), u32 length, bytes |
//! | `22` | `ImageBitmap` | u32 width, u32 height, u32 length, bytes |
//! | `23` | `FileList` | u32 n, n × value (its `File`s) |
//! | `24` | `CryptoKey` | u32 length, bytes (its internal slots, opaque here) |
//! | `25` | `FileSystemHandle` | string (kind, name, root, path and origin; checked on use) |
//!
//! Every value with a tag of `10` or more gets the next object id when its
//! tag is read (before its children), so back references can describe
//! cycles and shared objects.

use super::key::Key;

/// Format version byte.
pub const VERSION: u8 = 1;
/// Deepest nesting accepted.
pub const MAX_DEPTH: usize = 256;
/// Most nodes accepted in one value.
pub const MAX_NODES: usize = 4_000_000;

/// Element sizes of typed array kinds (`Int8Array` = 0 … `BigUint64Array` = 10).
const TYPED_SIZES: [usize; 11] = [1, 1, 1, 2, 2, 4, 4, 4, 8, 8, 8];

/// One node of a parsed value.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    /// `undefined`.
    Undefined,
    /// `null`.
    Null,
    /// A boolean.
    Bool(bool),
    /// A number.
    Number(f64),
    /// A string (UTF-16).
    String(Vec<u16>),
    /// A primitive bigint, or other values without key semantics.
    Other,
    /// A plain object: own enumerable properties (name, node index).
    Object(Vec<(Vec<u16>, usize)>),
    /// An array: `length` and own properties.
    Array(u32, Vec<(Vec<u16>, usize)>),
    /// A `Date` (time value).
    Date(f64),
    /// An `ArrayBuffer`'s bytes.
    Buffer(Vec<u8>),
    /// A typed array or `DataView`: the buffer node, byte offset, byte length.
    View(usize, usize, usize),
    /// A `Blob`: type and size.
    Blob(Vec<u16>, u64),
    /// A `File`: name, type, lastModified, size.
    File(Vec<u16>, Vec<u16>, f64, u64),
}

/// A parsed value: an arena of nodes, the root first.
#[derive(Debug, Clone, PartialEq)]
pub struct Value {
    nodes: Vec<Node>,
}

/// Why a value could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed;

struct Parser<'a> {
    b: &'a [u8],
    pos: usize,
    nodes: Vec<Node>,
    /// Node index of each object id.
    objects: Vec<usize>,
}

impl Parser<'_> {
    fn u8(&mut self) -> Result<u8, Malformed> {
        let v = *self.b.get(self.pos).ok_or(Malformed)?;
        self.pos += 1;
        Ok(v)
    }

    fn u32(&mut self) -> Result<u32, Malformed> {
        let s = self.b.get(self.pos..self.pos + 4).ok_or(Malformed)?;
        self.pos += 4;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn f64(&mut self) -> Result<f64, Malformed> {
        let s = self.b.get(self.pos..self.pos + 8).ok_or(Malformed)?;
        self.pos += 8;
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        Ok(f64::from_le_bytes(a))
    }

    fn string(&mut self) -> Result<Vec<u16>, Malformed> {
        let n = self.u32()? as usize;
        let bytes = n.checked_mul(2).ok_or(Malformed)?;
        let s = self.b.get(self.pos..self.pos + bytes).ok_or(Malformed)?;
        self.pos += bytes;
        Ok(s.as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect())
    }

    fn bytes(&mut self) -> Result<Vec<u8>, Malformed> {
        let n = self.u32()? as usize;
        let s = self.b.get(self.pos..self.pos + n).ok_or(Malformed)?;
        self.pos += n;
        Ok(s.to_vec())
    }

    fn push(&mut self, n: Node) -> Result<usize, Malformed> {
        if self.nodes.len() >= MAX_NODES {
            return Err(Malformed);
        }
        self.nodes.push(n);
        Ok(self.nodes.len() - 1)
    }

    /// Reserves a node for an object (so its id resolves to it).
    fn object(&mut self) -> Result<usize, Malformed> {
        let i = self.push(Node::Other)?;
        self.objects.push(i);
        Ok(i)
    }

    /// The count of an `n ×` list, bounded by the remaining input.
    fn count(&mut self, min_item: usize) -> Result<usize, Malformed> {
        let n = self.u32()? as usize;
        if n.saturating_mul(min_item) > self.b.len() - self.pos {
            return Err(Malformed);
        }
        Ok(n)
    }

    fn value(&mut self, depth: usize) -> Result<usize, Malformed> {
        if depth > MAX_DEPTH {
            return Err(Malformed);
        }
        let tag = self.u8()?;
        let node = match tag {
            0x00 => Node::Undefined,
            0x01 => Node::Null,
            0x02 => Node::Bool(false),
            0x03 => Node::Bool(true),
            0x04 => Node::Number(self.f64()?),
            0x05 => Node::String(self.string()?),
            0x06 => {
                self.string()?;
                Node::Other
            }
            0x07 => {
                let id = self.u32()? as usize;
                return self.objects.get(id).copied().ok_or(Malformed);
            }
            _ => return self.object_value(tag, depth),
        };
        self.push(node)
    }

    fn props(&mut self, depth: usize) -> Result<Vec<(Vec<u16>, usize)>, Malformed> {
        let n = self.count(5)?;
        let mut props = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            let k = self.string()?;
            let v = self.value(depth + 1)?;
            props.push((k, v));
        }
        Ok(props)
    }

    fn object_value(&mut self, tag: u8, depth: usize) -> Result<usize, Malformed> {
        let me = self.object()?;
        let node = match tag {
            0x10 => Node::Object(self.props(depth)?),
            0x11 => {
                let len = self.u32()?;
                Node::Array(len, self.props(depth)?)
            }
            0x12 => Node::Date(self.f64()?),
            0x13 => {
                self.string()?;
                self.string()?;
                Node::Other
            }
            0x14 => Node::Buffer(self.bytes()?),
            0x15 => {
                let kind = self.u8()? as usize;
                let size = *TYPED_SIZES.get(kind).ok_or(Malformed)?;
                let buf = self.value(depth + 1)?;
                let offset = self.u32()? as usize;
                let len = self.u32()? as usize;
                let byte_len = len.checked_mul(size).ok_or(Malformed)?;
                self.view(buf, offset, byte_len)?
            }
            0x16 => {
                let buf = self.value(depth + 1)?;
                let offset = self.u32()? as usize;
                let len = self.u32()? as usize;
                self.view(buf, offset, len)?
            }
            0x17 => {
                let n = self.count(2)?;
                for _ in 0..n {
                    self.value(depth + 1)?;
                    self.value(depth + 1)?;
                }
                Node::Other
            }
            0x18 => {
                let n = self.count(1)?;
                for _ in 0..n {
                    self.value(depth + 1)?;
                }
                Node::Other
            }
            0x19 => {
                self.u8()?;
                Node::Other
            }
            0x1A => {
                self.f64()?;
                Node::Other
            }
            0x1B | 0x1F => {
                self.string()?;
                Node::Other
            }
            0x1C | 0x20 => {
                self.string()?;
                self.string()?;
                Node::Other
            }
            0x1D => {
                let ty = self.string()?;
                let data = self.bytes()?;
                Node::Blob(ty, data.len() as u64)
            }
            0x1E => {
                let name = self.string()?;
                let ty = self.string()?;
                let modified = self.f64()?;
                let data = self.bytes()?;
                Node::File(name, ty, modified, data.len() as u64)
            }
            // `ImageData`: width, height, colour space, pixels.
            0x21 => {
                self.u32()?;
                self.u32()?;
                self.string()?;
                self.bytes()?;
                Node::Other
            }
            // `ImageBitmap`: width, height, pixels.
            0x22 => {
                self.u32()?;
                self.u32()?;
                self.bytes()?;
                Node::Other
            }
            // `CryptoKey`: its slots, opaque to the storage service.
            0x24 => {
                self.bytes()?;
                Node::Other
            }
            // `FileSystemHandle`: names an entry (every use is checked).
            0x25 => {
                self.string()?;
                Node::Other
            }
            // A point, rectangle, quad or matrix: its interface's name and
            // its numbers.
            0x26 => {
                self.string()?;
                for _ in 0..self.count(8)? {
                    self.f64()?;
                }
                Node::Other
            }
            // `FileList`: its files.
            0x23 => {
                let n = self.count(1)?;
                for _ in 0..n {
                    self.value(depth + 1)?;
                }
                Node::Other
            }
            _ => return Err(Malformed),
        };
        self.nodes[me] = node;
        Ok(me)
    }

    fn view(&self, buf: usize, offset: usize, len: usize) -> Result<Node, Malformed> {
        match &self.nodes[buf] {
            Node::Buffer(b) if offset.checked_add(len).is_some_and(|e| e <= b.len()) => {
                Ok(Node::View(buf, offset, len))
            }
            _ => Err(Malformed),
        }
    }
}

const fn ascii(s: &str) -> [u16; 16] {
    let b = s.as_bytes();
    let mut out = [0u16; 16];
    let mut i = 0;
    while i < b.len() {
        out[i] = b[i] as u16;
        i += 1;
    }
    out
}

fn is(name: &[u16], s: &str) -> bool {
    s.len() <= 16 && name.len() == s.len() && name == &ascii(s)[..s.len()]
}

impl Value {
    /// Parses serialized bytes.
    pub fn parse(bytes: &[u8]) -> Result<Value, Malformed> {
        if bytes.first() != Some(&VERSION) {
            return Err(Malformed);
        }
        let mut p = Parser {
            b: bytes,
            pos: 1,
            nodes: Vec::new(),
            objects: Vec::new(),
        };
        let root = p.value(0)?;
        if p.pos != bytes.len() {
            return Err(Malformed);
        }
        // The root is the first node pushed (objects reserve their node
        // before their children).
        if root != 0 {
            return Err(Malformed);
        }
        Ok(Value { nodes: p.nodes })
    }

    fn root(&self) -> usize {
        0
    }

    fn get(&self, node: usize, name: &[u16]) -> Option<usize> {
        match &self.nodes[node] {
            Node::Object(props) | Node::Array(_, props) => {
                props.iter().find(|(k, _)| k == name).map(|(_, v)| *v)
            }
            _ => None,
        }
    }

    /// Evaluates one identifier step; may produce a synthesized number or
    /// string (`length`, `size`, `type`, `name`, `lastModified`).
    fn step(&self, node: usize, name: &[u16]) -> Option<Step> {
        match &self.nodes[node] {
            Node::String(s) if is(name, "length") => Some(Step::Number(s.len() as f64)),
            Node::Array(len, _) if is(name, "length") => Some(Step::Number(f64::from(*len))),
            Node::Blob(ty, size) | Node::File(_, ty, _, size)
                if is(name, "size") || is(name, "type") =>
            {
                Some(if is(name, "size") {
                    Step::Number(*size as f64)
                } else {
                    Step::String(ty.clone())
                })
            }
            Node::File(fname, _, _, _) if is(name, "name") => Some(Step::String(fname.clone())),
            Node::File(_, _, modified, _) if is(name, "lastModified") => {
                Some(Step::Number(*modified))
            }
            Node::Object(_) | Node::Array(_, _) => self.get(node, name).map(Step::Node),
            _ => None,
        }
    }

    /// Evaluates a key path string (<https://w3c.github.io/IndexedDB/#evaluate-a-key-path-on-a-value>).
    fn evaluate_path(&self, path: &str) -> Option<Step> {
        let mut cur = Step::Node(self.root());
        if path.is_empty() {
            return Some(cur);
        }
        for ident in path.split('.') {
            let name: Vec<u16> = ident.encode_utf16().collect();
            cur = match cur {
                Step::Node(n) => self.step(n, &name)?,
                // Synthesized values are primitives without properties,
                // except a string's length.
                Step::String(s) if ident == "length" => Step::Number(s.len() as f64),
                _ => return None,
            };
        }
        Some(cur)
    }

    /// Converts a node to a key (<https://w3c.github.io/IndexedDB/#convert-a-value-to-a-key>).
    fn node_key(&self, node: usize, seen: &mut Vec<usize>) -> Option<Key> {
        match &self.nodes[node] {
            Node::Number(n) if !n.is_nan() => Some(Key::Number(*n)),
            Node::Date(t) if !t.is_nan() => Some(Key::Date(*t)),
            Node::String(s) => Some(Key::String(s.clone())),
            Node::Buffer(b) => Some(Key::Binary(b.clone())),
            Node::View(buf, off, len) => match &self.nodes[*buf] {
                Node::Buffer(b) => Some(Key::Binary(b.get(*off..*off + *len)?.to_vec())),
                _ => None,
            },
            Node::Array(len, _) => {
                if seen.contains(&node) || seen.len() > super::key::MAX_DEPTH {
                    return None;
                }
                seen.push(node);
                let mut items = Vec::new();
                for i in 0..*len {
                    let name: Vec<u16> = i.to_string().encode_utf16().collect();
                    let child = self.get(node, &name)?;
                    items.push(self.node_key(child, seen)?);
                }
                seen.pop();
                Some(Key::Array(items))
            }
            _ => None,
        }
    }

    fn step_key(&self, step: &Step) -> Option<Key> {
        match step {
            Step::Node(n) => self.node_key(*n, &mut Vec::new()),
            Step::Number(n) if !n.is_nan() => Some(Key::Number(*n)),
            Step::Number(_) => None,
            Step::String(s) => Some(Key::String(s.clone())),
        }
    }

    /// The key at `path` (`None`: no valid key).
    pub fn key_at(&self, path: &super::KeyPath) -> Option<Key> {
        match path {
            super::KeyPath::String(p) => self.step_key(&self.evaluate_path(p)?),
            super::KeyPath::Array(paths) => {
                let mut items = Vec::new();
                for p in paths {
                    items.push(self.step_key(&self.evaluate_path(p)?)?);
                }
                Some(Key::Array(items))
            }
        }
    }

    /// The index keys of a value: one key, or for `multiEntry` indexes on
    /// an array value each valid, distinct element
    /// (<https://w3c.github.io/IndexedDB/#extract-a-key-from-a-value-using-a-key-path>).
    pub fn index_keys(&self, path: &super::KeyPath, multi_entry: bool) -> Vec<Vec<u8>> {
        if multi_entry && let super::KeyPath::String(p) = path {
            let Some(step) = self.evaluate_path(p) else {
                return Vec::new();
            };
            if let Step::Node(n) = step
                && let Node::Array(len, _) = &self.nodes[n]
            {
                let mut out: Vec<Vec<u8>> = Vec::new();
                for i in 0..*len {
                    let name: Vec<u16> = i.to_string().encode_utf16().collect();
                    let Some(child) = self.get(n, &name) else {
                        continue;
                    };
                    if let Some(k) = self.node_key(child, &mut vec![n]) {
                        let e = k.encode();
                        if !out.contains(&e) {
                            out.push(e);
                        }
                    }
                }
                return out;
            }
            return self
                .step_key(&step)
                .map(|k| k.encode())
                .into_iter()
                .collect();
        }
        self.key_at(path).map(|k| k.encode()).into_iter().collect()
    }

    /// Injects `key` (a number key generated by a key generator) at `path`
    /// (<https://w3c.github.io/IndexedDB/#inject-a-key-into-a-value-using-a-key-path>),
    /// creating intermediate objects. Does nothing where that is impossible.
    pub fn inject(&mut self, path: &str, key: f64) {
        let idents: Vec<Vec<u16>> = path
            .split('.')
            .map(|s| s.encode_utf16().collect())
            .collect();
        let Some((last, init)) = idents.split_last() else {
            return;
        };
        let mut cur = self.root();
        for ident in init {
            cur = match self.get(cur, ident) {
                Some(n) => n,
                None => {
                    if !matches!(self.nodes[cur], Node::Object(_) | Node::Array(..)) {
                        return;
                    }
                    self.nodes.push(Node::Object(Vec::new()));
                    let n = self.nodes.len() - 1;
                    self.set(cur, ident.clone(), n);
                    n
                }
            };
        }
        if !matches!(self.nodes[cur], Node::Object(_) | Node::Array(..)) {
            return;
        }
        self.nodes.push(Node::Number(key));
        let n = self.nodes.len() - 1;
        self.set(cur, last.clone(), n);
    }

    fn set(&mut self, node: usize, name: Vec<u16>, child: usize) {
        if let Node::Object(props) | Node::Array(_, props) = &mut self.nodes[node] {
            match props.iter_mut().find(|(k, _)| *k == name) {
                Some(p) => p.1 = child,
                None => props.push((name, child)),
            }
        }
    }
}

enum Step {
    Node(usize),
    Number(f64),
    String(Vec<u16>),
}

/// Encodes values in the wire format (tests and tools; the renderer has
/// its own encoder in JavaScript).
#[derive(Debug, Default)]
pub struct Writer {
    out: Vec<u8>,
}

impl Writer {
    /// A writer with the version byte written.
    pub fn new() -> Writer {
        Writer { out: vec![VERSION] }
    }
    /// Writes a raw tag.
    pub fn tag(&mut self, t: u8) -> &mut Self {
        self.out.push(t);
        self
    }
    /// Writes a number value.
    pub fn number(&mut self, n: f64) -> &mut Self {
        self.out.push(0x04);
        self.out.extend_from_slice(&n.to_le_bytes());
        self
    }
    /// Writes a string payload (no tag).
    pub fn str_payload(&mut self, s: &str) -> &mut Self {
        let units: Vec<u16> = s.encode_utf16().collect();
        self.out
            .extend_from_slice(&(units.len() as u32).to_le_bytes());
        for u in units {
            self.out.extend_from_slice(&u.to_le_bytes());
        }
        self
    }
    /// Writes a string value.
    pub fn string(&mut self, s: &str) -> &mut Self {
        self.out.push(0x05);
        self.str_payload(s)
    }
    /// Writes a u32.
    pub fn u32(&mut self, n: u32) -> &mut Self {
        self.out.extend_from_slice(&n.to_le_bytes());
        self
    }
    /// Starts an object with `n` properties (write key payloads and values next).
    pub fn object(&mut self, n: u32) -> &mut Self {
        self.out.push(0x10);
        self.u32(n)
    }
    /// Starts an array of `len` with `n` properties.
    pub fn array(&mut self, len: u32, n: u32) -> &mut Self {
        self.out.push(0x11);
        self.u32(len).u32(n)
    }
    /// The bytes.
    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::super::KeyPath;
    use super::*;

    fn obj_ab() -> Vec<u8> {
        // { a: 1, b: { c: "x" }, list: [1, "y", 1] }
        let mut w = Writer::new();
        w.object(3)
            .str_payload("a")
            .number(1.0)
            .str_payload("b")
            .object(1)
            .str_payload("c")
            .string("x")
            .str_payload("list")
            .array(3, 3)
            .str_payload("0")
            .number(1.0)
            .str_payload("1")
            .string("y")
            .str_payload("2")
            .number(1.0);
        w.finish()
    }

    #[test]
    fn key_paths() {
        let v = Value::parse(&obj_ab()).unwrap();
        let p = |s: &str| KeyPath::String(s.into());
        assert_eq!(v.key_at(&p("a")), Some(Key::Number(1.0)));
        assert_eq!(v.key_at(&p("b.c")), Some(Key::String(vec![b'x' as u16])));
        assert_eq!(v.key_at(&p("b.c.length")), Some(Key::Number(1.0)));
        assert_eq!(v.key_at(&p("list.length")), Some(Key::Number(3.0)));
        assert_eq!(v.key_at(&p("missing")), None);
        assert_eq!(v.key_at(&p("b")), None);
        assert_eq!(
            v.key_at(&KeyPath::Array(vec!["a".into(), "b.c".into()])),
            Some(Key::Array(vec![
                Key::Number(1.0),
                Key::String(vec![b'x' as u16])
            ]))
        );
        assert_eq!(v.index_keys(&p("list"), true).len(), 2);
        assert_eq!(v.index_keys(&p("list"), false).len(), 1);
    }

    #[test]
    fn injection() {
        let mut v = Value::parse(&obj_ab()).unwrap();
        v.inject("id", 7.0);
        v.inject("x.y", 8.0);
        let p = |s: &str| KeyPath::String(s.into());
        assert_eq!(v.key_at(&p("id")), Some(Key::Number(7.0)));
        assert_eq!(v.key_at(&p("x.y")), Some(Key::Number(8.0)));
    }

    #[test]
    fn primitive_root() {
        let mut w = Writer::new();
        w.number(5.0);
        let v = Value::parse(&w.finish()).unwrap();
        assert_eq!(
            v.key_at(&KeyPath::String(String::new())),
            Some(Key::Number(5.0))
        );
    }

    #[test]
    fn cycles_and_garbage() {
        // [ <ref 0> ]: a self-containing array is not a valid key.
        let mut w = Writer::new();
        w.array(1, 1).str_payload("0").tag(0x07).u32(0);
        let v = Value::parse(&w.finish()).unwrap();
        assert_eq!(v.key_at(&KeyPath::String(String::new())), None);
        assert!(Value::parse(&[]).is_err());
        assert!(Value::parse(&[1, 0x07, 9, 0, 0, 0]).is_err());
        assert!(Value::parse(&[1, 0x10, 255, 255, 255, 255]).is_err());
        assert!(Value::parse(&[1, 0x05, 255, 255, 255, 127]).is_err());
        let mut deep = vec![1];
        for _ in 0..10_000 {
            deep.extend_from_slice(&[0x11, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, b'0', 0]);
        }
        assert!(Value::parse(&deep).is_err());
        // Typed array views past the end of their buffer are rejected.
        let bad = [1, 0x15, 1, 0x14, 2, 0, 0, 0, 1, 2, 0, 0, 0, 0, 9, 0, 0, 0];
        assert!(Value::parse(&bad).is_err());
    }

    #[test]
    fn canvas_objects_and_file_lists() {
        // { n: 1, files: FileList [File "a" (type "", 2 bytes)], img: ImageData 1x1, bmp: ImageBitmap 1x1 }
        let mut w = Writer::new();
        w.object(4).str_payload("n").number(1.0);
        w.str_payload("files").tag(0x23).u32(1);
        w.tag(0x1E).str_payload("a").str_payload("");
        let mut bytes = w.finish();
        bytes.extend_from_slice(&0f64.to_le_bytes());
        bytes.extend_from_slice(&[2, 0, 0, 0, b'h', b'i']);
        let mut w = Writer::new();
        w.str_payload("img")
            .tag(0x21)
            .u32(1)
            .u32(1)
            .str_payload("srgb")
            .u32(4);
        let tail = w.finish();
        bytes.extend_from_slice(&tail[1..]);
        bytes.extend_from_slice(&[0, 0, 0, 255]);
        let mut w = Writer::new();
        w.str_payload("bmp").tag(0x22).u32(1).u32(1).u32(4);
        let tail = w.finish();
        bytes.extend_from_slice(&tail[1..]);
        bytes.extend_from_slice(&[0, 0, 0, 255]);
        let v = Value::parse(&bytes).unwrap();
        assert_eq!(
            v.key_at(&KeyPath::String("n".into())),
            Some(Key::Number(1.0))
        );
        // A FileList whose files are cut off is rejected.
        let cut = [1, 0x23, 2, 0, 0, 0, 0x01];
        assert!(Value::parse(&cut).is_err());
    }
}
