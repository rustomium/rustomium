//! Size classes: 76 block sizes from 16 bytes to 512 KiB.
//!
//! Classes 0-7 step by 16 bytes (16..=128). Up to 4 KiB, where most blocks
//! are, every power of two is split into eight classes (144, 160, ..., 256,
//! 288, ...: a block wastes at most an eighth of its size, about 6% on
//! average); above, into four (5120, 6144, 7168, 8192, 10240, ...: at most
//! a quarter), so fewer half-used pages of rarely used sizes stay around.
//! Every block size is a multiple of 16, so every block is 16-byte aligned.

#![forbid(unsafe_code)]

/// Number of size classes.
pub(crate) const CLASSES: usize = 76;

/// The first class with four classes per power of two (blocks over 4 KiB).
const COARSE: usize = 48;

/// The largest block size (class `CLASSES - 1`).
pub(crate) const MAX_SIZE: usize = 512 << 10;

/// The largest alignment the classes serve; larger alignments go to the
/// huge path. Page areas start at multiples of this.
pub(crate) const MAX_CLASS_ALIGN: usize = 4096;

/// The largest block size served from small (64 KiB) pages; larger
/// classes use medium (512 KiB) pages.
pub(crate) const MAX_SMALL_PAGE_BLOCK: usize = 4096;

/// The largest block size served from medium pages; larger classes use a
/// whole segment as their page.
pub(crate) const MAX_MEDIUM_PAGE_BLOCK: usize = 32 << 10;

/// The block size of class `c` (`c < CLASSES`).
pub(crate) const fn block_size(c: usize) -> usize {
    if c < 8 {
        16 * (c + 1)
    } else if c < COARSE {
        let b = 7 + (c - 8) / 8;
        let k = (c - 8) % 8 + 1;
        (1 << b) + k * (1 << (b - 3))
    } else {
        let b = 12 + (c - COARSE) / 4;
        let k = (c - COARSE) % 4 + 1;
        (1 << b) + k * (1 << (b - 2))
    }
}

/// The smallest class whose blocks hold `size` bytes (`size <= MAX_SIZE`;
/// 0 is treated as 1).
#[inline]
pub(crate) fn class_of(size: usize) -> usize {
    if size <= 128 {
        size.max(1).div_ceil(16) - 1
    } else {
        // size is in (2^b, 2^(b+1)], b >= 7.
        let b = (usize::BITS - 1 - (size - 1).leading_zeros()) as usize;
        if b < 12 {
            let k = (size - (1 << b)).div_ceil(1 << (b - 3));
            8 + (b - 7) * 8 + k - 1
        } else {
            let k = (size - (1 << b)).div_ceil(1 << (b - 2));
            COARSE + (b - 12) * 4 + k - 1
        }
    }
}

/// The class for an allocation of `size` bytes aligned to `align` (a power
/// of two), or `None` when it needs the huge path.
#[inline]
pub(crate) fn class_for(size: usize, align: usize) -> Option<usize> {
    if align <= 16 {
        return (size <= MAX_SIZE).then(|| class_of(size));
    }
    if align > MAX_CLASS_ALIGN {
        return None;
    }
    let s = size.max(align);
    if s > MAX_SIZE {
        return None;
    }
    // Page areas are MAX_CLASS_ALIGN-aligned, so a block size that is a
    // multiple of `align` keeps every block aligned. The powers of two are
    // classes, so the search always succeeds.
    (class_of(s)..CLASSES).find(|&c| block_size(c).is_multiple_of(align))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_are_increasing_multiples_of_16() {
        assert_eq!(block_size(0), 16);
        assert_eq!(block_size(7), 128);
        assert_eq!(block_size(8), 144);
        assert_eq!(block_size(CLASSES - 1), MAX_SIZE);
        for c in 1..CLASSES {
            assert!(block_size(c) > block_size(c - 1));
            assert_eq!(block_size(c) % 16, 0);
        }
    }

    #[test]
    fn class_of_is_the_tightest_fit() {
        for size in 0..=MAX_SIZE {
            let c = class_of(size);
            assert!(c < CLASSES, "{size}");
            assert!(block_size(c) >= size, "{size}");
            if c > 0 {
                assert!(block_size(c - 1) < size.max(1), "{size}");
            }
        }
    }

    #[test]
    fn aligned_classes() {
        for shift in 0..=13 {
            let align = 1usize << shift;
            for size in (0..=MAX_SIZE + 1).step_by(7) {
                match class_for(size, align) {
                    Some(c) => {
                        let bs = block_size(c);
                        assert!(bs >= size && bs.is_multiple_of(align));
                        assert!(align <= MAX_CLASS_ALIGN);
                    }
                    None => assert!(size.max(align) > MAX_SIZE || align > MAX_CLASS_ALIGN),
                }
            }
        }
    }
}
