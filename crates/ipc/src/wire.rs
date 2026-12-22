//! Wire format for messages that cross a process boundary.
//!
//! Messages are encoded with [`postcard`]. Decoding is the first line of
//! defence against a compromised child process, so it is strict: limited in
//! size and nesting, and trailing bytes are rejected. It is fuzzed (`fuzz/fuzz_targets/ipc_decode.rs`).

use std::fmt;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::depth::Limited;

/// Largest encoded message accepted. Bulk data (display lists, images) goes
/// through shared memory, not through messages.
pub const MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// Most levels of values within values accepted (structs, lists, options,
/// enum variants with data). Display lists nest the most: 32 lists
/// (`rustomium_gfx::transfer::MAX_NESTING`), two levels each, in a message.
pub const MAX_DEPTH: u32 = 128;

/// A message could not be encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeError(String);

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot encode message: {}", self.0)
    }
}

impl std::error::Error for EncodeError {}

/// A received byte buffer is not a valid message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The buffer exceeds [`MAX_MESSAGE_SIZE`].
    TooLarge(usize),
    /// The bytes do not decode to the expected type.
    Malformed(String),
    /// The message decoded but bytes were left over.
    TrailingBytes(usize),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::TooLarge(n) => write!(f, "message of {n} bytes exceeds the size limit"),
            DecodeError::Malformed(e) => write!(f, "malformed message: {e}"),
            DecodeError::TrailingBytes(n) => write!(f, "{n} unexpected trailing bytes"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Encodes `msg` for transmission.
pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, EncodeError> {
    encode_sized(msg, 0)
}

/// [`encode`] for a message of about `size` bytes: a large one is not
/// copied from buffer to buffer as it grows.
pub fn encode_sized<T: Serialize>(msg: &T, size: usize) -> Result<Vec<u8>, EncodeError> {
    let buffer = Buffer(Vec::with_capacity(size.min(MAX_MESSAGE_SIZE)));
    let bytes =
        postcard::serialize_with_flavor(msg, buffer).map_err(|e| EncodeError(e.to_string()))?;
    if bytes.len() > MAX_MESSAGE_SIZE {
        return Err(EncodeError(format!(
            "{} bytes exceeds the size limit",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Where an encoded message is written.
struct Buffer(Vec<u8>);

impl postcard::ser_flavors::Flavor for Buffer {
    type Output = Vec<u8>;

    #[inline]
    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        self.0.push(byte);
        Ok(())
    }

    #[inline]
    fn try_extend(&mut self, bytes: &[u8]) -> postcard::Result<()> {
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<Vec<u8>> {
        Ok(self.0)
    }
}

/// Decodes a message received from another process.
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, DecodeError> {
    if bytes.len() > MAX_MESSAGE_SIZE {
        return Err(DecodeError::TooLarge(bytes.len()));
    }
    let malformed = |e: postcard::Error| DecodeError::Malformed(e.to_string());
    let mut d = postcard::Deserializer::from_bytes(bytes);
    let msg = T::deserialize(Limited::new(&mut d, MAX_DEPTH)).map_err(malformed)?;
    let rest = d.finalize().map_err(malformed)?;
    if rest.is_empty() {
        Ok(msg)
    } else {
        Err(DecodeError::TrailingBytes(rest.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Sample {
        Unit,
        Navigate {
            frame: u64,
            url: String,
            headers: Vec<(String, String)>,
        },
        Nested(Option<Box<Sample>>),
        Blob(Vec<u8>),
    }

    /// A cheap stand-in for the `ipc_decode` fuzz target that runs on stable:
    /// random buffers must never panic, and whatever decodes must round-trip.
    #[test]
    fn random_bytes_never_panic() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let len = (next() % 64) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| next() as u8 % 8).collect();
            if let Ok(msg) = decode::<Sample>(&bytes) {
                assert_eq!(decode::<Sample>(&encode(&msg).unwrap()).unwrap(), msg);
            }
        }
    }

    /// A message nested without end is refused, not followed until the stack
    /// is exhausted.
    #[test]
    fn deep_messages_are_refused() {
        let nested = |levels: usize| {
            let mut m = Sample::Unit;
            for _ in 0..levels {
                m = Sample::Nested(Some(Box::new(m)));
            }
            m
        };
        let ok = nested(MAX_DEPTH as usize / 2 - 1);
        assert_eq!(decode::<Sample>(&encode(&ok).unwrap()).unwrap(), ok);
        let deep = encode(&nested(MAX_DEPTH as usize / 2)).unwrap();
        assert!(matches!(
            decode::<Sample>(&deep),
            Err(DecodeError::Malformed(_))
        ));
        // `Nested`, `Some`, `Nested`, ...: what the fuzzer found.
        let endless = [2u8, 1].repeat(4 << 20);
        assert!(matches!(
            decode::<Sample>(&endless),
            Err(DecodeError::Malformed(_))
        ));
    }

    #[test]
    fn round_trips_and_rejects_trailing_bytes() {
        let bytes = encode(&(7u32, String::from("hi"))).unwrap();
        assert_eq!(bytes, postcard::to_allocvec(&(7u32, "hi")).unwrap());
        assert_eq!(encode_sized(&(7u32, "hi"), 100).unwrap(), bytes);
        assert_eq!(decode::<(u32, String)>(&bytes).unwrap(), (7, "hi".into()));

        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(
            decode::<(u32, String)>(&longer),
            Err(DecodeError::TrailingBytes(1))
        );
        assert!(matches!(
            decode::<(u32, String)>(&[0xff]),
            Err(DecodeError::Malformed(_))
        ));
    }
}
