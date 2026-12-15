//! The compact space: a second, non-moving heap space for *compact
//! objects* (`docs/design-nursery.md` §3.3, option C, and §4.1).
//!
//! A compact cell is a run of plain `u64` words: a header word, a second
//! word (the owner's: the VM stores the prototype there) and `capacity`
//! slot words. It owns no Rust memory, so a dead cell is never visited:
//! the space keeps one bit per word in two bitmaps, *live* (cells that
//! survived the last collection, which are exactly the old cells because
//! every survivor is promoted) and *mark* (the collection in progress),
//! and a cell is free when its live bit is clear.
//!
//! * **Chunks and blocks.** Words live in chunks of [`CHUNK_WORDS`]
//!   (`Box<[u64]>`, never moved or resized), divided into blocks of
//!   [`BLOCK_WORDS`]; each block holds cells of one size class
//!   ([`CLASS_WORDS`]). A cell never spans blocks.
//! * **References.** A cell is named by the global index of its first
//!   word (chunk × [`CHUNK_WORDS`] + offset) with [`COMPACT_BIT`] set, as
//!   the index of a [`Handle`](crate::Handle); the handle's generation is
//!   the cell's *allocation epoch* (stored in the header), so a reference
//!   keeps the shape of a slot-table handle and a stale one is detected
//!   once the cell is reused with another epoch.
//! * **Allocation** bumps a cursor through the free runs of the blocks of
//!   a class, visiting each block at most once between two collections
//!   (cells allocated since the last collection have no live bit, so the
//!   cursor must not come back to them); a block with no room left sends
//!   the cursor to the next block of the class, then to a block from the
//!   pool of empty blocks, then to a new chunk. It never collects.
//! * **Collections.** Marking sets mark bits (in a minor collection old
//!   cells count as marked); a minor collection ends with
//!   `live |= mark`, a full one with `live = mark`, after which blocks
//!   without a live cell go back to the pool (and may change class).
//! * **Header** (see [`header`]): shape id (bits 0..32), epoch (32..48),
//!   flags (48..56: [`header::OLD`], [`header::REMEMBERED`]), capacity in
//!   slots (56..64). The write barrier tests the flags: an old cell that
//!   receives a young reference (or anything the owner wants traced) is
//!   recorded once per cycle in a remembered list.
//!
//! In stress and verification modes ([`CompactSpace::set_poison`]) the
//! headers of dead cells are overwritten with [`header::POISON`]; in stress
//! mode freed cells are also never reused, so a stale reference is caught
//! exactly, as it is for slot-table cells; otherwise it is caught once the
//! cell is reused with another epoch (design-nursery.md Q4).

/// Bit 31 of a handle index: the handle names a compact cell.
pub const COMPACT_BIT: u32 = 1 << 31;

/// Log2 of the words per chunk (1 MiB).
pub const CHUNK_SHIFT: u32 = 17;
/// Words per chunk.
pub const CHUNK_WORDS: usize = 1 << CHUNK_SHIFT;
/// Words per block (16 KiB).
pub(crate) const BLOCK_SHIFT: u32 = 11;
/// Words per block.
pub const BLOCK_WORDS: usize = 1 << BLOCK_SHIFT;
const BLOCKS_PER_CHUNK: usize = CHUNK_WORDS / BLOCK_WORDS;

/// Total words of a cell of each size class (header and second word
/// included); the capacity of a class is two less.
pub const CLASS_WORDS: [u32; 9] = [4, 6, 8, 10, 12, 16, 20, 24, 32];
/// The largest capacity in slots.
pub const MAX_CAPACITY: usize = 30;
/// No class: a block in the pool.
const NO_CLASS: u8 = u8::MAX;

/// The size class for `capacity` slots (`None` above [`MAX_CAPACITY`]).
pub fn class_for(capacity: usize) -> Option<usize> {
    CLASS_WORDS.iter().position(|&w| w as usize - 2 >= capacity)
}

/// The capacity of size class `class`.
pub fn class_capacity(class: usize) -> usize {
    CLASS_WORDS[class] as usize - 2
}

/// The header word of a compact cell.
pub mod header {
    /// Mask of the shape id.
    pub const SHAPE_MASK: u64 = 0xFFFF_FFFF;
    /// Shift of the allocation epoch (16 bits).
    pub const EPOCH_SHIFT: u32 = 32;
    /// Shift of the flag byte.
    pub const FLAGS_SHIFT: u32 = 48;
    /// Shift of the capacity byte.
    pub const CAP_SHIFT: u32 = 56;
    /// Flag: the cell survived a collection.
    pub const OLD: u8 = 1;
    /// Flag: the (old) cell is in the remembered list.
    pub const REMEMBERED: u8 = 2;
    /// The shape id of a dead cell in poison mode (never a real shape).
    pub const POISON: u32 = u32::MAX;

    /// A header.
    #[inline]
    pub fn make(shape: u32, epoch: u32, flags: u8, capacity: usize) -> u64 {
        u64::from(shape)
            | (u64::from(epoch & 0xFFFF) << EPOCH_SHIFT)
            | (u64::from(flags) << FLAGS_SHIFT)
            | ((capacity as u64) << CAP_SHIFT)
    }

    /// The shape id.
    #[inline]
    pub fn shape(h: u64) -> u32 {
        (h & SHAPE_MASK) as u32
    }

    /// The epoch.
    #[inline]
    pub fn epoch(h: u64) -> u32 {
        ((h >> EPOCH_SHIFT) & 0xFFFF) as u32
    }

    /// The flags.
    #[inline]
    pub fn flags(h: u64) -> u8 {
        (h >> FLAGS_SHIFT) as u8
    }

    /// The capacity in slots.
    #[inline]
    pub fn capacity(h: u64) -> usize {
        (h >> CAP_SHIFT) as usize
    }

    /// `h` with shape `shape`.
    #[inline]
    pub fn with_shape(h: u64, shape: u32) -> u64 {
        (h & !SHAPE_MASK) | u64::from(shape)
    }
}

/// Counters of the compact space.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompactStats {
    /// Cells allocated, in all.
    pub allocated: u64,
    /// Words allocated, in all.
    pub allocated_words: u64,
    /// Cells allocated since the last collection.
    pub allocated_since_gc: usize,
    /// Cursor refills (a new free run), in all.
    pub refills: u64,
    /// Refills that took a block from the pool or a new chunk.
    pub fresh_blocks: u64,
    /// Chunks.
    pub chunks: usize,
    /// Blocks holding cells (not in the pool).
    pub blocks_in_use: usize,
    /// Live cells after the last collection.
    pub live_cells: usize,
    /// Live words after the last collection.
    pub live_words: usize,
    /// Cells promoted by the last collection (young survivors).
    pub last_promoted: usize,
    /// Old cells in the remembered list now.
    pub remembered: usize,
    /// Blocks returned to the pool by full collections, in all.
    pub blocks_freed: u64,
}

/// The allocation cursor of one size class.
#[derive(Debug, Default, Clone, Copy)]
struct Cursor {
    /// The next free cell's word index.
    top: usize,
    /// The end of the current free run.
    limit: usize,
    /// The position in the class's block list of the block the run is
    /// in (`usize::MAX`: none yet this cycle).
    block: usize,
}

/// The compact space (see the module docs).
#[derive(Debug)]
pub struct CompactSpace {
    chunks: Vec<Box<[u64]>>,
    /// The chunks' addresses, for compiled code (see
    /// [`CompactSpace::table_offsets`]): `table[c]` is the address of chunk
    /// `c`'s first word. It only grows while the space lives (chunks never
    /// move or go away before [`CompactSpace::clear`]).
    table: Vec<usize>,
    /// The address of `table`'s buffer (re-published when it grows).
    table_base: usize,
    /// The number of entries of `table`.
    table_len: usize,
    /// Size class of every block (`NO_CLASS`: in the pool).
    block_class: Vec<u8>,
    /// Per class, the blocks holding its cells.
    class_blocks: Vec<Vec<u32>>,
    /// Empty blocks (never used ones are taken last, so that no-reuse
    /// mode can keep to fresh blocks).
    pool: Vec<u32>,
    /// Blocks never used since their chunk was created.
    fresh: Vec<u32>,
    cursors: Vec<Cursor>,
    /// Bit per word: cells that survived the last collection.
    pub(crate) live: Vec<u64>,
    /// Bit per word: cells allocated and not found dead (the live ones
    /// plus those allocated since the last collection).
    pub(crate) alloc: Vec<u64>,
    /// Bit per word: marked by the collection in progress (moved into the
    /// tracer during a collection).
    pub(crate) mark: Vec<u64>,
    /// Old cells written since the last collection (word indices).
    pub(crate) remembered: Vec<u32>,
    /// Poison mode: dead cells are poisoned.
    poison: bool,
    /// Freed cells (and freed blocks) are never reused.
    no_reuse: bool,
    stats: CompactStats,
    /// An incremental marking runs (see `Heap::start_marking`): new cells
    /// are marked, old (their header's `OLD` flag) and listed in
    /// `new_cells` for the next slice to trace.
    pub(crate) marking: bool,
    /// Cells allocated while marking runs, not traced yet.
    pub(crate) new_cells: Vec<u32>,
}

impl Default for CompactSpace {
    fn default() -> Self {
        CompactSpace::new()
    }
}

impl CompactSpace {
    /// An empty space (no chunk is allocated before the first cell).
    pub fn new() -> CompactSpace {
        CompactSpace {
            chunks: Vec::new(),
            table: Vec::new(),
            table_base: 0,
            table_len: 0,
            block_class: Vec::new(),
            class_blocks: vec![Vec::new(); CLASS_WORDS.len()],
            pool: Vec::new(),
            fresh: Vec::new(),
            cursors: vec![
                Cursor {
                    block: usize::MAX,
                    ..Cursor::default()
                };
                CLASS_WORDS.len()
            ],
            live: Vec::new(),
            alloc: Vec::new(),
            mark: Vec::new(),
            remembered: Vec::new(),
            poison: false,
            no_reuse: false,
            stats: CompactStats::default(),
            marking: false,
            new_cells: Vec::new(),
        }
    }

    /// Poison mode (see the module docs): set by the heap in stress and
    /// verification modes.
    pub fn set_poison(&mut self, on: bool) {
        self.poison = on;
    }

    /// No-reuse mode: freed cells and blocks are never handed out again
    /// (set by the heap in stress mode).
    pub fn set_no_reuse(&mut self, on: bool) {
        self.no_reuse = on;
    }

    /// Whether poison mode is on.
    pub fn poison(&self) -> bool {
        self.poison
    }

    /// The counters.
    pub fn stats(&self) -> CompactStats {
        let mut s = self.stats;
        s.chunks = self.chunks.len();
        s.blocks_in_use = self.class_blocks.iter().map(Vec::len).sum();
        s.remembered = self.remembered.len();
        s
    }

    /// Bytes of the chunks.
    pub fn bytes(&self) -> usize {
        self.chunks.len() * CHUNK_WORDS * 8
    }

    /// Words in all chunks (one past the largest word index).
    pub fn words_len(&self) -> usize {
        self.chunks.len() * CHUNK_WORDS
    }

    /// Allocates a cell of size class `class`: returns the index of its
    /// first word (without [`COMPACT_BIT`]). The words hold whatever the
    /// last cell there left; the caller writes all of them. Never
    /// collects.
    #[inline]
    pub fn alloc(&mut self, class: usize) -> usize {
        let size = CLASS_WORDS[class] as usize;
        let c = &mut self.cursors[class];
        if c.top + size > c.limit {
            self.refill(class);
        }
        let c = &mut self.cursors[class];
        let w = c.top;
        c.top += size;
        self.stats.allocated += 1;
        self.stats.allocated_words += size as u64;
        self.stats.allocated_since_gc += 1;
        self.alloc[w >> 6] |= 1 << (w & 63);
        if self.marking {
            self.mark[w >> 6] |= 1 << (w & 63);
            self.new_cells.push(w as u32);
        }
        w
    }

    /// The header flags of a cell [`CompactSpace::alloc`] just returned:
    /// none, or [`header::OLD`] while an incremental marking runs (the
    /// cell is gray, and stores into it once it is traced need the write
    /// barrier).
    #[inline]
    pub fn alloc_flags(&self) -> u8 {
        if self.marking { header::OLD } else { 0 }
    }

    /// Whether cell `w` is marked by the incremental marking in progress
    /// (meaningful only while one runs).
    #[inline]
    pub(crate) fn is_marked(&self, w: usize) -> bool {
        self.mark
            .get(w >> 6)
            .is_some_and(|x| x >> (w & 63) & 1 != 0)
    }

    /// Empties the remembered list (clearing the cells' remembered flags),
    /// so that the write barrier records stores into them again.
    pub(crate) fn forget_remembered(&mut self) {
        let remembered = std::mem::take(&mut self.remembered);
        for &w in &remembered {
            let w = w as usize;
            let h = self.word(w);
            self.set_word(
                w,
                h & !(u64::from(header::REMEMBERED) << header::FLAGS_SHIFT),
            );
        }
        self.remembered = remembered;
        self.remembered.clear();
    }

    /// Moves the cursor of `class` to its next free run.
    #[cold]
    fn refill(&mut self, class: usize) {
        self.stats.refills += 1;
        let size = CLASS_WORDS[class] as usize;
        let per_block = BLOCK_WORDS / size;
        loop {
            let c = self.cursors[class];
            // The rest of the current block, from the cursor on.
            if c.block != usize::MAX && c.block < self.class_blocks[class].len() {
                let b = self.class_blocks[class][c.block] as usize;
                let start = b * BLOCK_WORDS;
                let end = start + per_block * size;
                let mut w = c.top.max(start);
                if !self.no_reuse {
                    // Skip live cells, then take the run of free ones.
                    while w < end && self.live_bit(w) {
                        w += size;
                    }
                    if w < end {
                        let mut e = w;
                        while e < end && !self.live_bit(e) {
                            e += size;
                        }
                        self.cursors[class].top = w;
                        self.cursors[class].limit = e;
                        return;
                    }
                }
                self.cursors[class].block += 1;
                self.cursors[class].top = 0;
                self.cursors[class].limit = 0;
                if self.cursors[class].block < self.class_blocks[class].len() {
                    continue;
                }
            } else if c.block == usize::MAX && !self.class_blocks[class].is_empty() {
                self.cursors[class].block = 0;
                continue;
            }
            // A new block for the class.
            let b = self.take_block();
            self.stats.fresh_blocks += 1;
            self.block_class[b] = class as u8;
            self.class_blocks[class].push(b as u32);
            let start = b * BLOCK_WORDS;
            self.cursors[class] = Cursor {
                top: start,
                limit: start + per_block * size,
                block: self.class_blocks[class].len() - 1,
            };
            return;
        }
    }

    /// An empty block: from the pool (not in no-reuse mode), else a fresh
    /// one, else from a new chunk.
    fn take_block(&mut self) -> usize {
        if !self.no_reuse
            && let Some(b) = self.pool.pop()
        {
            return b as usize;
        }
        if self.fresh.is_empty() {
            let c = self.chunks.len();
            assert!(
                (c + 1) * CHUNK_WORDS <= COMPACT_BIT as usize,
                "oxide-js-gc: compact space exhausted"
            );
            self.chunks.push(vec![0u64; CHUNK_WORDS].into_boxed_slice());
            self.table.push(self.chunks[c].as_ptr() as usize);
            self.table_base = self.table.as_ptr() as usize;
            self.table_len = self.table.len();
            self.block_class
                .resize((c + 1) * BLOCKS_PER_CHUNK, NO_CLASS);
            let words = (c + 1) * CHUNK_WORDS / 64;
            self.live.resize(words, 0);
            self.alloc.resize(words, 0);
            self.mark.resize(words, 0);
            // Lowest block first.
            self.fresh
                .extend(((c * BLOCKS_PER_CHUNK) as u32..((c + 1) * BLOCKS_PER_CHUNK) as u32).rev());
        }
        self.fresh.pop().expect("a fresh block") as usize
    }

    #[inline]
    fn live_bit(&self, w: usize) -> bool {
        self.live[w >> 6] >> (w & 63) & 1 != 0
    }

    /// Whether word `w` starts a cell that survived the last collection
    /// (an old cell).
    pub fn is_old(&self, w: usize) -> bool {
        self.live
            .get(w >> 6)
            .is_some_and(|x| x >> (w & 63) & 1 != 0)
    }

    /// Whether word `w` starts a cell that is allocated and not known to
    /// be dead (old, or allocated since the last collection).
    pub fn is_allocated(&self, w: usize) -> bool {
        self.alloc
            .get(w >> 6)
            .is_some_and(|x| x >> (w & 63) & 1 != 0)
    }

    /// Word `w`.
    ///
    /// # Panics
    /// If `w` is past the space.
    #[inline]
    pub fn word(&self, w: usize) -> u64 {
        self.chunks[w >> CHUNK_SHIFT][w & (CHUNK_WORDS - 1)]
    }

    /// Word `w`, or `None` past the space.
    #[inline]
    pub fn try_word(&self, w: usize) -> Option<u64> {
        self.chunks
            .get(w >> CHUNK_SHIFT)
            .map(|c| c[w & (CHUNK_WORDS - 1)])
    }

    /// Sets word `w`. Stores of references must go through the barrier
    /// ([`CompactSpace::barrier`]).
    #[inline]
    pub fn set_word(&mut self, w: usize, v: u64) {
        self.chunks[w >> CHUNK_SHIFT][w & (CHUNK_WORDS - 1)] = v;
    }

    /// The `n` words from `w` (a cell never spans chunks).
    #[inline]
    pub fn words(&self, w: usize, n: usize) -> &[u64] {
        let o = w & (CHUNK_WORDS - 1);
        &self.chunks[w >> CHUNK_SHIFT][o..o + n]
    }

    /// The `n` words from `w`, mutably.
    #[inline]
    pub fn words_mut(&mut self, w: usize, n: usize) -> &mut [u64] {
        let o = w & (CHUNK_WORDS - 1);
        &mut self.chunks[w >> CHUNK_SHIFT][o..o + n]
    }

    /// The write barrier of cell `w`: if it is old and not remembered yet,
    /// records it (the caller stores something the next minor collection
    /// must see). Returns whether it was recorded.
    #[inline]
    pub fn barrier(&mut self, w: usize) -> bool {
        let h = self.word(w);
        if header::flags(h) & (header::OLD | header::REMEMBERED) == header::OLD {
            self.set_word(
                w,
                h | (u64::from(header::REMEMBERED) << header::FLAGS_SHIFT),
            );
            self.remembered.push(w as u32);
            true
        } else {
            false
        }
    }

    /// The addresses of the chunks (for compiled code, which reads cells in
    /// place; they never move).
    pub fn chunk_addresses(&self) -> Vec<usize> {
        self.chunks.iter().map(|c| c.as_ptr() as usize).collect()
    }

    /// Offsets within the space of the chunk table's address and of its
    /// number of entries (two `usize`s), for compiled code: the cell at
    /// word `w` (a handle index without [`COMPACT_BIT`]) starts at
    /// `table[w >> 17] + (w & 0x1FFFF) * 8`, where `table` is the address
    /// stored at the first offset (it changes when a chunk is added, so it
    /// must be re-read after anything that may allocate) and `w >> 17` is
    /// below the number stored at the second (always true for a live
    /// handle; it falls to 0 when the heap is reset).
    pub fn table_offsets() -> (usize, usize) {
        (
            std::mem::offset_of!(CompactSpace, table_base),
            std::mem::offset_of!(CompactSpace, table_len),
        )
    }

    /// The address of the chunk table and its length (see
    /// [`CompactSpace::table_offsets`]).
    pub fn table_raw(&self) -> (usize, usize) {
        (self.table_base, self.table_len)
    }

    /// Ends a collection whose marks are in `mark` (given back by the
    /// tracer): promotes (minor) or replaces (full) the live bits, clears
    /// the remembered flags, poisons dead cells in poison mode, gives empty
    /// blocks back to the pool after a full collection and resets the
    /// cursors. `marked` is the number of cells marked. Returns the number
    /// of young cells that survived.
    pub(crate) fn finish(&mut self, full: bool, mut mark: Vec<u64>, marked: usize) -> usize {
        mark.resize(self.live.len(), 0);
        self.marking = false;
        self.new_cells.clear();
        self.forget_remembered();
        // Dead cells: allocated and not marked (in a minor collection old
        // cells count as marked). Poisoned in poison mode.
        if self.poison {
            for (i, &m) in mark.iter().enumerate().take(self.alloc.len()) {
                let keep = if full { m } else { m | self.live[i] };
                let mut dead = self.alloc[i] & !keep;
                while dead != 0 {
                    let w = i * 64 + dead.trailing_zeros() as usize;
                    dead &= dead - 1;
                    let h = self.word(w);
                    self.set_word(w, header::with_shape(h, header::POISON));
                }
            }
        }
        let promoted;
        if full {
            let old_alive: usize = self
                .live
                .iter()
                .zip(&mark)
                .map(|(l, m)| (l & m).count_ones() as usize)
                .sum();
            promoted = marked.saturating_sub(old_alive);
            std::mem::swap(&mut self.live, &mut mark);
            self.free_empty_blocks();
        } else {
            promoted = marked;
            for (l, m) in self.live.iter_mut().zip(&mark) {
                *l |= m;
            }
        }
        self.alloc.copy_from_slice(&self.live);
        mark.fill(0);
        self.mark = mark;
        self.reset_cursors();
        let (cells, words) = self.count_live();
        self.stats.live_cells = cells;
        self.stats.live_words = words;
        self.stats.last_promoted = promoted;
        self.stats.allocated_since_gc = 0;
        promoted
    }

    /// Gives blocks without a live cell back to the pool.
    fn free_empty_blocks(&mut self) {
        let per = BLOCK_WORDS / 64;
        for class in 0..CLASS_WORDS.len() {
            let mut keep = Vec::with_capacity(self.class_blocks[class].len());
            for &b in &self.class_blocks[class] {
                let bu = b as usize;
                if self.live[bu * per..(bu + 1) * per].iter().all(|&x| x == 0) {
                    self.block_class[bu] = NO_CLASS;
                    self.stats.blocks_freed += 1;
                    if !self.no_reuse {
                        self.pool.push(b);
                    }
                } else {
                    keep.push(b);
                }
            }
            self.class_blocks[class] = keep;
        }
    }

    fn reset_cursors(&mut self) {
        for c in &mut self.cursors {
            *c = Cursor {
                block: usize::MAX,
                ..Cursor::default()
            };
        }
    }

    /// Live cells and their words (from the live bits and the blocks'
    /// classes).
    fn count_live(&self) -> (usize, usize) {
        let per = BLOCK_WORDS / 64;
        let mut cells = 0;
        let mut words = 0;
        for (class, blocks) in self.class_blocks.iter().enumerate() {
            let size = CLASS_WORDS[class] as usize;
            for &b in blocks {
                let b = b as usize;
                let n: usize = self.live[b * per..(b + 1) * per]
                    .iter()
                    .map(|x| x.count_ones() as usize)
                    .sum();
                cells += n;
                words += n * size;
            }
        }
        (cells, words)
    }

    /// The size class of the block holding word `w` (`None`: a block in
    /// the pool, or past the space).
    pub fn class_of(&self, w: usize) -> Option<usize> {
        match self.block_class.get(w >> BLOCK_SHIFT) {
            Some(&c) if c != NO_CLASS => Some(c as usize),
            _ => None,
        }
    }

    /// Whether `w` is the first word of a cell of a block in use (a
    /// reference to anything else is corrupt).
    pub fn is_cell_start(&self, w: usize) -> bool {
        match self.class_of(w) {
            Some(c) => {
                let size = CLASS_WORDS[c] as usize;
                (w & (BLOCK_WORDS - 1)).is_multiple_of(size)
                    && (w & (BLOCK_WORDS - 1)) + size <= BLOCK_WORDS
            }
            None => false,
        }
    }

    /// Calls `f` with the first word of every live cell (cells that
    /// survived the last collection), for statistics and diagnostics.
    pub fn for_each_live(&self, mut f: impl FnMut(usize)) {
        for (i, &x) in self.live.iter().enumerate() {
            let mut x = x;
            while x != 0 {
                f(i * 64 + x.trailing_zeros() as usize);
                x &= x - 1;
            }
        }
    }

    /// Releases every chunk (the heap is being reset).
    pub fn clear(&mut self) {
        let (poison, no_reuse) = (self.poison, self.no_reuse);
        *self = CompactSpace::new();
        self.poison = poison;
        self.no_reuse = no_reuse;
    }
}
