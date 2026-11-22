//! A fast, seeded hasher for the engine's internal hash tables (property
//! names, shapes, Map/Set keys).
//!
//! The standard library's SipHash is robust but slow for the short keys a
//! JavaScript engine hashes constantly. [`FastHasher`] mixes 8 bytes per
//! step with a multiply-rotate round (in the style of FxHash) and finishes
//! with a folded 128-bit multiply, so every output bit depends on every
//! input bit. Each thread draws a random seed once (from the standard
//! library's random keys), so hash values are not predictable across
//! processes; it is not a cryptographic hash.

use std::cell::Cell;
use std::hash::{BuildHasher, Hasher};

const K: u64 = 0x9E37_79B9_7F4A_7C15;
const M: u64 = 0xA076_1D64_78BD_642F;

thread_local! {
    static SEED: Cell<u64> = const { Cell::new(0) };
}

fn thread_seed() -> u64 {
    SEED.with(|s| {
        let v = s.get();
        if v != 0 {
            return v;
        }
        let r = std::collections::hash_map::RandomState::new().hash_one(0x5EED_u64) | 1;
        s.set(r);
        r
    })
}

/// The hasher (see the module docs).
#[derive(Debug, Clone, Copy)]
pub struct FastHasher {
    h: u64,
}

impl FastHasher {
    #[inline(always)]
    fn round(&mut self, v: u64) {
        self.h = (self.h.rotate_left(5) ^ v).wrapping_mul(K);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for c in chunks {
            self.round(u64::from_le_bytes(*c));
        }
        if !rest.is_empty() {
            let mut a = [0u8; 8];
            a[..rest.len()].copy_from_slice(rest);
            self.round(u64::from_le_bytes(a) ^ ((rest.len() as u64) << 59));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.round(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.round(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.round(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.round(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.round(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        let r = u128::from(self.h) * u128::from(M);
        (r as u64) ^ ((r >> 64) as u64)
    }
}

/// Builds [`FastHasher`]s seeded per thread.
#[derive(Debug, Clone, Copy)]
pub struct FastBuildHasher {
    seed: u64,
}

impl Default for FastBuildHasher {
    #[inline]
    fn default() -> Self {
        FastBuildHasher {
            seed: thread_seed(),
        }
    }
}

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline]
    fn build_hasher(&self) -> FastHasher {
        FastHasher { h: self.seed }
    }
}

/// A `HashMap` using [`FastBuildHasher`].
pub type FastHashMap<K, V> = std::collections::HashMap<K, V, FastBuildHasher>;
/// A `HashSet` using [`FastBuildHasher`].
pub type FastHashSet<K> = std::collections::HashSet<K, FastBuildHasher>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_keys() {
        let b = FastBuildHasher::default();
        let a = b.hash_one("length");
        assert_eq!(a, b.hash_one("length"));
        assert_ne!(a, b.hash_one("lengtH"));
        assert_ne!(b.hash_one(1u32), b.hash_one(2u32));
        let mut m: FastHashMap<String, u32> = FastHashMap::default();
        for i in 0..1000 {
            m.insert(format!("k{i}"), i);
        }
        assert_eq!(m.get("k500"), Some(&500));
        assert_eq!(m.len(), 1000);
    }
}
