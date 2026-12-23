//! Display lists across a process boundary.
//!
//! A [`DisplayList`] references shared font and image blobs, so it cannot
//! be serialized as is. [`ListEncoder`] (in the renderer) turns it into a
//! [`WireList`]: plain items whose glyph runs and images refer to their
//! resources by **content hash**, plus the resources the other side has not
//! seen yet. [`ListDecoder`] (in the browser) keeps a per-connection cache
//! keyed by those hashes and rebuilds the list, so each font file and each
//! image crosses the boundary once, however many frames use it. Resources
//! a renderer stops using are released after [`RELEASE_AFTER_FRAMES`]
//! frames (the encoder decides and tells the decoder).
//!
//! The decoder treats its input as hostile (SEC-004): unknown keys,
//! malformed images or fonts, unbalanced stacks, excessive nesting and
//! oversized lists are errors, never panics.
//!
//! Bulk bytes (the encoded list with its new resources) travel through
//! shared memory when the transport has it (see `rustomium-renderer`).

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, PoisonError};

use rustomium_text::{Blob, Font};
use serde::{Deserialize, Serialize};

use crate::display_list::{
    BlendMode, Border, BoxShadow, Brush, DisplayItem, DisplayList, FillRule, Glyph, GlyphRun,
    ImageSmoothing, Shape, StrokeStyle,
};
use crate::geom::{Affine, Point, Rect, Vec2};
use crate::image::{Image, RgbaImage};
use crate::scroll::{ScrollerGroup, ScrollerOffsets};
use crate::sticky::StickyConstraint;

/// Resources unused for this many frames are released.
pub const RELEASE_AFTER_FRAMES: u64 = 120;
/// Most image bytes the decoder holds for one connection beyond those the
/// current frame uses: older unused images are released first (animated
/// images and canvases make a new image per frame).
pub const MAX_UNUSED_IMAGE_BYTES: u64 = 64 << 20;
/// Most bytes of new image pixels one frame carries. Images beyond it
/// are left out of that frame and sent with the next ones
/// ([`ListEncoder::deferred`]): a page with many large images (or the
/// first frame after the caches started over) would otherwise need one
/// message larger than the IPC limit, and no frame would ever be sent
/// again.
pub const MAX_FRAME_IMAGE_BYTES: u64 = 24 << 20;
/// Largest image (pixel bytes) sent at all: the first new image of a frame
/// may exceed [`MAX_FRAME_IMAGE_BYTES`] up to this, leaving room in the
/// message for the frame's items. Larger images are never shown.
pub const MAX_SENT_IMAGE_BYTES: u64 = 56 << 20;
/// Deepest nesting of embedded lists accepted.
pub const MAX_NESTING: usize = 32;
/// Most items (all nesting levels) accepted in one list.
pub const MAX_ITEMS: usize = 4_000_000;
/// Largest image side accepted.
pub const MAX_IMAGE_SIDE: u32 = 32_768;
/// Largest video frame width or height (the decoders' limit).
pub const MAX_VIDEO_SIDE: u32 = 8192;
/// Most pixels in one image.
pub const MAX_IMAGE_PIXELS: u64 = 1 << 28;

/// A content hash identifying a resource on one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ResourceKey(pub u64);

/// One display item with resources replaced by keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum WireItem {
    Fill {
        shape: Shape,
        brush: Brush,
        rule: FillRule,
    },
    Stroke {
        shape: Shape,
        brush: Brush,
        style: StrokeStyle,
    },
    Border(Border),
    BoxShadow(BoxShadow),
    Glyphs {
        font: ResourceKey,
        size: f32,
        origin: Point,
        glyphs: Vec<Glyph>,
        brush: Brush,
    },
    Image {
        image: ResourceKey,
        dest: Rect,
    },
    TiledImage {
        image: ResourceKey,
        tile: Rect,
        area: Rect,
        smoothing: ImageSmoothing,
    },
    Video {
        player: u64,
        dest: Rect,
        src: Rect,
        natural: (u32, u32),
        smoothing: ImageSmoothing,
    },
    RemoteFrame {
        frame: u64,
        rect: Rect,
    },
    PushClip(Shape, FillRule),
    PushMask(Shape),
    PushOpacity(f32),
    PushBlend(BlendMode),
    PushTransform(Affine),
    PushScrollOffset(Vec2),
    PushSticky(Box<StickyConstraint>),
    PushFixed(Vec2),
    PushScroller(ScrollerGroup),
    PushScrollerOffsets(Vec<(u64, Vec2)>),
    Pop,
    List(Vec<WireItem>),
    /// Items `from..from + len` of the same list in the previous frame.
    /// Within a list these ranges (and `Patch`) go forward: no item of the
    /// previous frame is used twice.
    Keep {
        from: u32,
        len: u32,
    },
    /// The list at `from` in the previous frame with changes: `items` may
    /// keep items of it.
    Patch {
        from: u32,
        items: Vec<WireItem>,
    },
}

/// A font face: which font file and how to instance it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireFont {
    /// The face's key (hash of everything below).
    pub key: ResourceKey,
    /// Key of the font file ([`WireList::blobs`] or earlier).
    pub blob: ResourceKey,
    /// Face index in a collection.
    pub index: u32,
    /// Normalized variation coordinates (F2Dot14 bits).
    pub coords: Vec<i16>,
    /// Family name (diagnostics).
    pub family: String,
    /// Synthetic bold.
    pub embolden: bool,
    /// Synthetic oblique angle.
    pub skew: Option<f32>,
}

/// A bitmap.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct WireImage {
    /// Content hash.
    pub key: ResourceKey,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// RGBA8, `width * height * 4` bytes.
    #[serde(with = "rustomium_base::bulk")]
    pub rgba: Vec<u8>,
    /// Whether `rgba` is premultiplied by alpha (canvas bitmaps), else
    /// straight.
    #[serde(default)]
    pub premultiplied: bool,
}

impl fmt::Debug for WireImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireImage")
            .field("key", &self.key)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// A font file.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct WireBlob {
    /// Content hash.
    pub key: ResourceKey,
    /// The bytes.
    #[serde(with = "rustomium_base::bulk")]
    pub data: Vec<u8>,
}

impl fmt::Debug for WireBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireBlob")
            .field("key", &self.key)
            .field("len", &self.data.len())
            .finish()
    }
}

/// An installed font file the decoder already holds instead of receiving
/// its data: the browser's font service handed it to the renderer (see
/// [`rustomium_text::shared_system_font`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireSystemFile {
    /// Key within this connection.
    pub key: ResourceKey,
    /// The file's content key ([`rustomium_text::content_key`]).
    pub file: u64,
}

/// An encoded display list plus the resources it introduces.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WireList {
    /// The items: those of the previous frame are named, not sent
    /// ([`WireItem::Keep`], [`WireItem::Patch`]).
    pub items: Vec<WireItem>,
    /// Font files the decoder has not seen.
    pub blobs: Vec<WireBlob>,
    /// Installed font files the decoder has not seen (named, not sent).
    pub system_files: Vec<WireSystemFile>,
    /// Font faces the decoder has not seen.
    pub fonts: Vec<WireFont>,
    /// Images the decoder has not seen.
    pub images: Vec<WireImage>,
    /// Keys the decoder may forget (fonts, images, then font files).
    pub released: Vec<ResourceKey>,
}

impl WireList {
    /// Whether the list brings no resources and releases none (it only
    /// refers to resources the decoder holds).
    pub fn introduces_nothing(&self) -> bool {
        self.blobs.is_empty()
            && self.system_files.is_empty()
            && self.fonts.is_empty()
            && self.images.is_empty()
            && self.released.is_empty()
    }

    /// Bytes of resource payload carried (font files and pixels).
    pub fn resource_bytes(&self) -> usize {
        self.blobs.iter().map(|b| b.data.len()).sum::<usize>()
            + self.images.iter().map(|i| i.rgba.len()).sum::<usize>()
    }
}

fn hash_bytes(tag: u8, bytes: &[u8]) -> ResourceKey {
    let mut h = DefaultHasher::new();
    tag.hash(&mut h);
    bytes.len().hash(&mut h);
    bytes.hash(&mut h);
    ResourceKey(h.finish())
}

/// What makes a font face distinct in this process: font file (blob id),
/// face index, variation coordinates, synthetic bold and skew bits.
type FaceIdentity = (u64, u32, Vec<i16>, bool, Option<u32>);

/// Turns display lists into [`WireList`]s for one connection.
#[derive(Default)]
pub struct ListEncoder {
    frame: u64,
    /// Font file identity (blob id) -> content key.
    blob_keys: HashMap<u64, ResourceKey>,
    /// Font face identity -> key.
    font_keys: HashMap<FaceIdentity, ResourceKey>,
    /// Image identity (pixel blob id) -> content key.
    image_keys: HashMap<u64, ResourceKey>,
    /// Keys the decoder holds, with the last frame that used them.
    sent: HashMap<ResourceKey, u64>,
    /// Font face key -> its font file key (to release files with faces).
    font_blob: HashMap<ResourceKey, ResourceKey>,
    /// Pixel bytes of the images the decoder holds.
    image_bytes: HashMap<ResourceKey, u64>,
    /// The previous frame (the base of the next delta), if the decoder has
    /// all of it.
    last: Option<Arc<DisplayList>>,
    /// The frame being encoded left out items (images not sent).
    omitted: bool,
    /// Fonts the frame being encoded used already.
    frame_fonts: HashSet<u64>,
    /// The last frame's items equal the previous frame's.
    unchanged: bool,
    /// Bytes of new image pixels the frame being encoded carries.
    frame_image_bytes: u64,
    /// The last frame left out images over its budget.
    deferred: bool,
}

impl fmt::Debug for ListEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListEncoder")
            .field("frame", &self.frame)
            .field("resources", &self.sent.len())
            .finish()
    }
}

impl ListEncoder {
    /// A fresh encoder (its decoder must be fresh too).
    pub fn new() -> ListEncoder {
        ListEncoder::default()
    }

    /// Encodes `list` as the next frame.
    pub fn encode(&mut self, list: &DisplayList) -> WireList {
        self.encode_shared(&Arc::new(list.clone()))
    }

    /// [`ListEncoder::encode`] without copying the list (the encoder keeps
    /// it for the next frame's delta).
    pub fn encode_shared(&mut self, list: &Arc<DisplayList>) -> WireList {
        self.encode_with(list, false)
    }

    /// Encodes `list`, the first frame of a new document: everything the
    /// decoder holds that this frame does not use is released at once (the
    /// previous document's images and fonts).
    pub fn encode_new_document(&mut self, list: &Arc<DisplayList>) -> WireList {
        self.encode_with(list, true)
    }

    fn encode_with(&mut self, list: &Arc<DisplayList>, new_document: bool) -> WireList {
        self.frame += 1;
        self.frame_image_bytes = 0;
        self.deferred = false;
        self.omitted = false;
        self.frame_fonts.clear();
        let mut out = WireList::default();
        // Send only what changed since the previous frame.
        let last = self.last.take();
        out.items = match &last {
            Some(last) => self.changes(last.items(), list.items(), MAX_RESYNCS, &mut out),
            None => self.items(list, &mut out),
        };
        self.unchanged = last.is_some_and(|last| {
            last.len() == list.len()
                && !self.omitted
                && match out.items[..] {
                    [] => true,
                    [WireItem::Keep { from: 0, len }] => len as usize == list.len(),
                    _ => false,
                }
        });
        // (The next frame's positions are those of this list.)
        self.last = (!self.omitted).then(|| list.clone());
        // Release what the decoder holds but recent frames did not use.
        let frame = self.frame;
        let mut stale: HashSet<ResourceKey> = self
            .sent
            .iter()
            .filter(|&(k, &last)| {
                (frame - last > RELEASE_AFTER_FRAMES || new_document && last < frame)
                    && !self.font_blob.values().any(|b| b == k)
            })
            .map(|(&k, _)| k)
            .collect();
        // Over the budget, the least recently used images go too.
        let mut unused: Vec<(u64, ResourceKey, u64)> = self
            .image_bytes
            .iter()
            .filter(|(k, _)| !stale.contains(k))
            .filter_map(|(k, &n)| {
                let last = *self.sent.get(k)?;
                (last < frame).then_some((last, *k, n))
            })
            .collect();
        let mut unused_bytes: u64 = unused.iter().map(|u| u.2).sum();
        if unused_bytes > MAX_UNUSED_IMAGE_BYTES {
            unused.sort_unstable();
            for (_, k, n) in unused {
                if unused_bytes <= MAX_UNUSED_IMAGE_BYTES {
                    break;
                }
                unused_bytes -= n;
                stale.insert(k);
            }
        }
        if !stale.is_empty() {
            for k in &stale {
                self.sent.remove(k);
                self.font_blob.remove(k);
                self.image_bytes.remove(k);
            }
            // Font files no live face uses any more.
            let live: HashSet<ResourceKey> = self.font_blob.values().copied().collect();
            let orphans: Vec<ResourceKey> = self
                .blob_keys
                .values()
                .filter(|k| self.sent.contains_key(k) && !live.contains(k))
                .copied()
                .collect();
            for k in &orphans {
                self.sent.remove(k);
            }
            self.font_keys.retain(|_, k| !stale.contains(k));
            self.image_keys.retain(|_, k| !stale.contains(k));
            self.blob_keys.retain(|_, k| !orphans.contains(k));
            out.released.extend(stale);
            out.released.extend(orphans);
        }
        out
    }

    /// Whether the last encoded frame's items equal the previous frame's
    /// (with [`WireList::introduces_nothing`], it shows the same picture).
    pub fn unchanged(&self) -> bool {
        self.unchanged
    }

    /// Whether the last encoded frame left out images to stay within
    /// [`MAX_FRAME_IMAGE_BYTES`]: the next frame sends more of them, so
    /// the caller should encode another one soon even if nothing changed.
    pub fn deferred(&self) -> bool {
        self.deferred
    }

    /// `new` as changes of `old`, the list in its place in the previous
    /// frame. `searches`: how often to look for where they meet again.
    fn changes(
        &mut self,
        old: &[DisplayItem],
        new: &[DisplayItem],
        mut searches: usize,
        out: &mut WireList,
    ) -> Vec<WireItem> {
        let mut items = Vec::new();
        let (mut i, mut j) = (0, 0);
        let mut suffix = None;
        loop {
            let kept = old[i..]
                .iter()
                .zip(&new[j..])
                .take_while(|(a, b)| self.same(a, b))
                .count();
            if kept > 0 {
                items.push(keep(i, kept));
                for item in &new[j..j + kept] {
                    self.keep_resources(item, out);
                }
                i += kept;
                j += kept;
            }
            if j == new.len() {
                return items;
            }
            // The end that did not change, once: what was inserted or
            // removed before it may be of any length.
            let suffix = *suffix.get_or_insert_with(|| {
                old[i..]
                    .iter()
                    .rev()
                    .zip(new[j..].iter().rev())
                    .take_while(|(a, b)| self.same(a, b))
                    .count()
            });
            let (old_end, new_end) = (old.len() - suffix, new.len() - suffix);
            if i >= old_end || j >= new_end {
                // (Repeated items can match on both sides of a change:
                // the end starts after what was kept.)
                let end = suffix.min(old.len() - i).min(new.len() - j);
                for item in &new[j..new.len() - end] {
                    items.extend(self.item(item, out));
                }
                if end > 0 {
                    items.push(keep(old.len() - end, end));
                    for item in &new[new.len() - end..] {
                        self.keep_resources(item, out);
                    }
                }
                return items;
            }
            if let (DisplayItem::List(a), DisplayItem::List(b)) = (&old[i], &new[j]) {
                // (Lists put in or taken out before others would have each
                // of them sent as changes of its neighbour.)
                let at = |list: &Arc<DisplayList>, among: &[DisplayItem]| {
                    among
                        .iter()
                        .take(RESYNC_REACH)
                        .position(|i| matches!(i, DisplayItem::List(l) if Arc::ptr_eq(l, list)))
                };
                if let Some(added) = at(a, &new[j..new_end]) {
                    for item in &new[j..j + added] {
                        items.extend(self.item(item, out));
                    }
                    j += added;
                    continue;
                }
                if let Some(removed) = at(b, &old[i..old_end]) {
                    i += removed;
                    continue;
                }
                // (A run is short, and often moves as a whole.)
                let searches = if b.is_run() { RUN_RESYNCS } else { MAX_RESYNCS };
                let inner = self.changes(a.items(), b.items(), searches, out);
                items.push(WireItem::Patch {
                    from: position(i),
                    items: inner,
                });
                i += 1;
                j += 1;
                continue;
            }
            let found = if searches > 0 {
                self.resync(&old[i..old_end], &new[j..new_end])
            } else {
                None
            };
            // (Looking in vain costs the most: items that all moved.)
            searches = searches.saturating_sub(if found.is_some() { 1 } else { 8 });
            let (removed, added) = found.unwrap_or((1, 1));
            for item in &new[j..j + added] {
                items.extend(self.item(item, out));
            }
            i += removed;
            j += added;
        }
    }

    /// Where two lists that differ at their start meet again: the number of
    /// items to skip in each (the fewest; `None`: no such place near).
    fn resync(&mut self, old: &[DisplayItem], new: &[DisplayItem]) -> Option<(usize, usize)> {
        for skipped in 1..=2 * RESYNC_REACH {
            // An item changed in place is the usual case: both sides first.
            for d in 0..=skipped / 2 {
                let (less, more) = (skipped / 2 - d, skipped - skipped / 2 + d);
                for (a, b) in [(less, more), (more, less)] {
                    if a > RESYNC_REACH || b > RESYNC_REACH || a > old.len() || b > new.len() {
                        continue;
                    }
                    // Two items in a row, or the end: single ones (`Pop`)
                    // match by chance.
                    let met = (0..2).all(|k| match (old.get(a + k), new.get(b + k)) {
                        (Some(x), Some(y)) => self.same(x, y),
                        (None, None) => true,
                        _ => false,
                    });
                    if met {
                        return Some((a, b));
                    }
                }
            }
        }
        None
    }

    /// Whether two items are drawn the same, images compared by content.
    fn same(&mut self, a: &DisplayItem, b: &DisplayItem) -> bool {
        match (a, b) {
            (DisplayItem::List(a), DisplayItem::List(b)) => {
                Arc::ptr_eq(a, b)
                    || a.len() == b.len()
                        && a.items()
                            .iter()
                            .zip(b.items())
                            .all(|(a, b)| self.same(a, b))
            }
            (
                DisplayItem::Image { image: x, dest: a },
                DisplayItem::Image { image: y, dest: b },
            ) => a == b && self.same_image(x, y),
            (
                DisplayItem::TiledImage {
                    image: x,
                    tile: t,
                    area: a,
                    smoothing: s,
                },
                DisplayItem::TiledImage {
                    image: y,
                    tile: u,
                    area: b,
                    smoothing: r,
                },
            ) => t == u && a == b && s == r && self.same_image(x, y),
            _ => a == b,
        }
    }

    fn same_image(&mut self, a: &Image, b: &Image) -> bool {
        a == b
            || (a.width(), a.height()) == (b.width(), b.height())
                && self.image_key(a) == self.image_key(b)
    }

    /// Marks the fonts and images of an item kept from the previous frame
    /// as used.
    fn keep_resources(&mut self, item: &DisplayItem, out: &mut WireList) {
        match item {
            DisplayItem::Glyphs(run) => {
                if self.frame_fonts.insert(run.font.id()) {
                    self.font(&run.font, out);
                }
            }
            DisplayItem::Image { image, .. } | DisplayItem::TiledImage { image, .. } => {
                self.image(image, out);
            }
            DisplayItem::List(l) => {
                for item in l.run_resources().unwrap_or(l.items()) {
                    self.keep_resources(item, out);
                }
            }
            _ => {}
        }
    }

    fn items(&mut self, list: &DisplayList, out: &mut WireList) -> Vec<WireItem> {
        let items = list.items().iter();
        items.filter_map(|item| self.item(item, out)).collect()
    }

    /// `None`: left out of this frame.
    fn item(&mut self, item: &DisplayItem, out: &mut WireList) -> Option<WireItem> {
        Some(match item {
            DisplayItem::Fill { shape, brush, rule } => WireItem::Fill {
                shape: shape.clone(),
                brush: brush.clone(),
                rule: *rule,
            },
            DisplayItem::Stroke {
                shape,
                brush,
                style,
            } => WireItem::Stroke {
                shape: shape.clone(),
                brush: brush.clone(),
                style: style.clone(),
            },
            DisplayItem::Border(b) => WireItem::Border(b.clone()),
            DisplayItem::BoxShadow(s) => WireItem::BoxShadow(s.clone()),
            DisplayItem::Glyphs(run) => WireItem::Glyphs {
                font: self.font(&run.font, out),
                size: run.size,
                origin: run.origin,
                glyphs: run.glyphs.clone(),
                brush: run.brush.clone(),
            },
            // Images not sent in this frame are left out of it.
            DisplayItem::Image { image, dest } => WireItem::Image {
                image: self.image(image, out)?,
                dest: *dest,
            },
            DisplayItem::TiledImage {
                image,
                tile,
                area,
                smoothing,
            } => WireItem::TiledImage {
                image: self.image(image, out)?,
                tile: *tile,
                area: *area,
                smoothing: *smoothing,
            },
            DisplayItem::Video {
                player,
                dest,
                src,
                natural,
                smoothing,
            } => WireItem::Video {
                player: *player,
                dest: *dest,
                src: *src,
                natural: *natural,
                smoothing: *smoothing,
            },
            DisplayItem::RemoteFrame { frame, rect } => WireItem::RemoteFrame {
                frame: *frame,
                rect: *rect,
            },
            DisplayItem::PushClip(s, r) => WireItem::PushClip(s.clone(), *r),
            DisplayItem::PushMask(s) => WireItem::PushMask(s.clone()),
            DisplayItem::PushOpacity(o) => WireItem::PushOpacity(*o),
            DisplayItem::PushBlend(m) => WireItem::PushBlend(*m),
            DisplayItem::PushTransform(t) => WireItem::PushTransform(*t),
            DisplayItem::PushScrollOffset(v) => WireItem::PushScrollOffset(*v),
            DisplayItem::PushSticky(c) => WireItem::PushSticky(c.clone()),
            DisplayItem::PushFixed(v) => WireItem::PushFixed(*v),
            DisplayItem::PushScroller(g) => WireItem::PushScroller(*g),
            DisplayItem::PushScrollerOffsets(o) => {
                WireItem::PushScrollerOffsets(o.entries().to_vec())
            }
            DisplayItem::Pop => WireItem::Pop,
            DisplayItem::List(inner) => WireItem::List(self.items(inner, out)),
        })
    }

    fn touch(&mut self, key: ResourceKey) -> bool {
        let frame = self.frame;
        self.sent.insert(key, frame).is_some()
    }

    fn font(&mut self, font: &Font, out: &mut WireList) -> ResourceKey {
        let blob = font.blob();
        let identity = (
            blob.id(),
            font.index(),
            font.normalized_coords().to_vec(),
            font.synthetic_bold(),
            font.synthetic_skew().map(f32::to_bits),
        );
        if let Some(&key) = self.font_keys.get(&identity) {
            let file = self.font_blob.get(&key).copied();
            if self.touch(key) {
                if let Some(file) = file {
                    self.touch(file);
                }
                return key;
            }
        }
        // Installed fonts are named (the browser's font service holds the
        // same file); other font data (web fonts) is sent.
        let system = font.system_file();
        let blob_key = *self
            .blob_keys
            .entry(blob.id())
            .or_insert_with(|| match system {
                Some(file) => hash_bytes(b's', &file.to_le_bytes()),
                None => hash_bytes(b'f', blob.as_ref()),
            });
        if !self.touch(blob_key) {
            match system {
                Some(file) => out.system_files.push(WireSystemFile {
                    key: blob_key,
                    file,
                }),
                None => out.blobs.push(WireBlob {
                    key: blob_key,
                    data: blob.as_ref().to_vec(),
                }),
            }
        }
        let mut h = DefaultHasher::new();
        (blob_key, &identity.1, &identity.2, identity.3, identity.4).hash(&mut h);
        let key = ResourceKey(h.finish());
        self.font_keys.insert(identity.clone(), key);
        self.font_blob.insert(key, blob_key);
        if !self.touch(key) {
            out.fonts.push(WireFont {
                key,
                blob: blob_key,
                index: identity.1,
                coords: identity.2,
                family: font.family_name().to_owned(),
                embolden: identity.3,
                skew: font.synthetic_skew(),
            });
        }
        key
    }

    fn image_key(&mut self, image: &Image) -> ResourceKey {
        *self.image_keys.entry(image.id()).or_insert_with(|| {
            let tag = if image.is_premultiplied() { b'p' } else { b'i' };
            hash_bytes(tag, image.data.data.data())
        })
    }

    /// The key of `image`, adding its pixels to `out` if the decoder does
    /// not hold them. `None`: not sent in this frame (over the frame's
    /// budget, or too large to send at all).
    fn image(&mut self, image: &Image, out: &mut WireList) -> Option<ResourceKey> {
        let pixels = image.data.data.data();
        let key = self.image_key(image);
        if self.sent.contains_key(&key) {
            self.touch(key);
            return Some(key);
        }
        let bytes = pixels.len() as u64;
        if bytes > MAX_SENT_IMAGE_BYTES {
            self.omitted = true;
            return None;
        }
        // The first new image of a frame always goes, so every frame makes
        // progress.
        if self.frame_image_bytes > 0 && self.frame_image_bytes + bytes > MAX_FRAME_IMAGE_BYTES {
            self.deferred = true;
            self.omitted = true;
            return None;
        }
        self.frame_image_bytes += bytes;
        self.touch(key);
        self.image_bytes.insert(key, bytes);
        out.images.push(WireImage {
            key,
            width: image.width(),
            height: image.height(),
            rgba: pixels.to_vec(),
            premultiplied: image.is_premultiplied(),
        });
        Some(key)
    }
}

/// How far apart (in items) two frames' lists may meet again after a change
/// ([`ListEncoder::resync`]).
const RESYNC_REACH: usize = 16;
/// Changes in one list after which its items are compared one to one.
const MAX_RESYNCS: usize = 256;
/// [`MAX_RESYNCS`] of a run.
const RUN_RESYNCS: usize = 32;

fn position(i: usize) -> u32 {
    // (Lists have at most `MAX_ITEMS`: the decoder refuses others.)
    u32::try_from(i).unwrap_or(u32::MAX)
}

fn keep(from: usize, len: usize) -> WireItem {
    WireItem::Keep {
        from: position(from),
        len: position(len),
    }
}

/// Appends an item of a previous (valid) list, refusing a `Pop` that has
/// nothing to close here.
fn push_checked(list: &mut DisplayList, item: DisplayItem) -> Result<(), TransferError> {
    if matches!(item, DisplayItem::Pop) && list.depth() == 0 {
        return Err(TransferError::new("unbalanced pop"));
    }
    list.push(item);
    Ok(())
}

fn spend(budget: &mut usize, items: usize) -> Result<(), TransferError> {
    *budget = budget
        .checked_sub(items)
        .ok_or_else(|| TransferError::new("too many items"))?;
    Ok(())
}

/// Why a [`WireList`] was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferError(String);

impl TransferError {
    fn new(reason: impl Into<String>) -> TransferError {
        TransferError(reason.into())
    }
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid display list: {}", self.0)
    }
}

impl std::error::Error for TransferError {}

/// What a [`ListDecoder`] holds and has received.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecoderStats {
    /// Resources held (font files, faces, images).
    pub held: usize,
    /// Bytes of the font files and pixels held.
    pub held_bytes: u64,
    /// Resources received again while still held (a well-behaved encoder
    /// never resends).
    pub resent: u64,
    /// Bytes of those.
    pub resent_bytes: u64,
}

/// The video players a connection's display lists may name (see
/// [`ListDecoder::with_players`]): shared between the browser code that
/// creates players and the thread decoding the connection's lists, and
/// kept when the decoder starts over.
#[derive(Debug, Clone, Default)]
pub struct VideoPlayers(Arc<Mutex<HashSet<u64>>>);

impl VideoPlayers {
    /// Allows `player` (a key the browser allocated for this connection).
    /// Keys are never reused, so they stay allowed: a list still in
    /// flight when the player is destroyed must not be a violation.
    pub fn allow(&self, player: u64) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(player);
    }

    /// Whether `player` is allowed.
    pub fn contains(&self, player: u64) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&player)
    }
}

/// Rebuilds display lists from [`WireList`]s of one connection.
#[derive(Default)]
pub struct ListDecoder {
    blobs: HashMap<ResourceKey, Blob<u8>>,
    fonts: HashMap<ResourceKey, Font>,
    images: HashMap<ResourceKey, Image>,
    next_font_id: u64,
    /// Bytes held per font file / image key (mapped files count 0).
    sizes: HashMap<ResourceKey, u64>,
    held_bytes: u64,
    resent: u64,
    resent_bytes: u64,
    /// The last decoded list (the base of the next delta).
    last: Option<Arc<DisplayList>>,
    /// Font file key -> installed file content key (faces made from those
    /// files are named again, not copied, when the list is encoded once
    /// more: the browser forwards lists to the GPU process).
    system_files: HashMap<ResourceKey, u64>,
    /// Video players the browser created for this connection
    /// ([`ListDecoder::allow_player`]); a `Video` item naming another is
    /// rejected like an unknown resource key (SEC-004).
    players: VideoPlayers,
}

impl fmt::Debug for ListDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListDecoder")
            .field("blobs", &self.blobs.len())
            .field("fonts", &self.fonts.len())
            .field("images", &self.images.len())
            .finish()
    }
}

impl ListDecoder {
    /// Allows `Video` items for `player` (a key the browser allocated for
    /// this connection). Keys are never reused, so they stay allowed: a list
    /// still in flight when the player is destroyed must not be a violation.
    pub fn allow_player(&mut self, player: u64) {
        self.players.allow(player);
    }

    /// A fresh decoder.
    pub fn new() -> ListDecoder {
        ListDecoder {
            next_font_id: 1 << 48,
            ..ListDecoder::default()
        }
    }

    /// A fresh decoder accepting the players in `players` (also those
    /// allowed there later).
    pub fn with_players(players: VideoPlayers) -> ListDecoder {
        ListDecoder {
            players,
            ..ListDecoder::new()
        }
    }

    /// Number of cached resources (font files, faces, images).
    pub fn cached(&self) -> usize {
        self.blobs.len() + self.fonts.len() + self.images.len()
    }

    /// What the decoder holds and has received.
    pub fn stats(&self) -> DecoderStats {
        DecoderStats {
            held: self.cached(),
            held_bytes: self.held_bytes,
            resent: self.resent,
            resent_bytes: self.resent_bytes,
        }
    }

    /// Accounts for a resource received under `key` (`known`: it was
    /// held already).
    fn received(&mut self, key: ResourceKey, known: bool, bytes: usize) {
        if known {
            self.resent += 1;
            self.resent_bytes += bytes as u64;
        }
        self.forget_size(key);
        self.sizes.insert(key, bytes as u64);
        self.held_bytes += bytes as u64;
    }

    fn forget_size(&mut self, key: ResourceKey) {
        if let Some(n) = self.sizes.remove(&key) {
            self.held_bytes -= n;
        }
    }

    /// Decodes one frame's list. On error the caches may hold the
    /// resources of the rejected list; the caller should drop the
    /// connection anyway.
    pub fn decode(&mut self, wire: WireList) -> Result<Arc<DisplayList>, TransferError> {
        // Keys are not re-hashed: they only name resources within this
        // connection, so a renderer that lies about them only confuses
        // its own pictures.
        for blob in wire.blobs {
            let len = blob.data.len();
            self.system_files.remove(&blob.key);
            let old = self.blobs.insert(blob.key, Blob::new(Arc::new(blob.data)));
            self.received(blob.key, old.is_some(), len);
        }
        for file in wire.system_files {
            let blob = rustomium_text::shared_system_font(file.file)
                .ok_or_else(|| TransferError::new("not an installed font file"))?
                .blob;
            // The font service's mapping of the file: not counted.
            self.system_files.insert(file.key, file.file);
            let old = self.blobs.insert(file.key, blob);
            self.received(file.key, old.is_some(), 0);
        }
        for font in wire.fonts {
            let blob = self
                .blobs
                .get(&font.blob)
                .ok_or_else(|| TransferError::new("unknown font file"))?
                .clone();
            if font.coords.len() > 64 || font.family.len() > 1024 {
                return Err(TransferError::new("bad font face"));
            }
            if font.skew.is_some_and(|s| !s.is_finite()) {
                return Err(TransferError::new("bad font skew"));
            }
            self.next_font_id += 1;
            let face = Font::from_parts(
                self.next_font_id,
                blob,
                font.index,
                font.family,
                &font.coords,
                font.embolden,
                font.skew,
            )
            .ok_or_else(|| TransferError::new("not a font"))?
            .with_system_file(self.system_files.get(&font.blob).copied());
            self.fonts.insert(font.key, face);
        }
        for img in wire.images {
            let pixels = u64::from(img.width) * u64::from(img.height);
            if img.width > MAX_IMAGE_SIDE
                || img.height > MAX_IMAGE_SIDE
                || pixels > MAX_IMAGE_PIXELS
                || img.rgba.len() as u64 != pixels * 4
            {
                return Err(TransferError::new("bad image"));
            }
            let len = img.rgba.len();
            let rgba = RgbaImage {
                width: img.width,
                height: img.height,
                data: img.rgba,
            };
            let image = if img.premultiplied {
                Image::from_premultiplied_rgba(rgba)
            } else {
                Image::from_rgba(rgba)
            };
            let old = self.images.insert(img.key, image);
            self.received(img.key, old.is_some(), len);
        }
        let mut budget = MAX_ITEMS;
        let base = self.last.take();
        let list = self.list(wire.items, base.as_deref(), 0, &mut budget)?;
        let list = Arc::new(list);
        self.last = Some(list.clone());
        for key in wire.released {
            self.fonts.remove(&key);
            self.images.remove(&key);
            self.blobs.remove(&key);
            self.system_files.remove(&key);
            self.forget_size(key);
        }
        Ok(list)
    }

    /// `base`: the list in this one's place in the previous frame.
    fn list(
        &self,
        items: Vec<WireItem>,
        base: Option<&DisplayList>,
        depth: usize,
        budget: &mut usize,
    ) -> Result<DisplayList, TransferError> {
        if depth > MAX_NESTING {
            return Err(TransferError::new("lists nested too deeply"));
        }
        spend(budget, items.len())?;
        let old = base.map_or(&[][..], DisplayList::items);
        // Where the unused part of `old` starts.
        let mut next = 0;
        let mut take = |from: u32, len: u32| {
            let (from, len) = (from as usize, len as usize);
            let end = from.saturating_add(len);
            if from < next || end > old.len() {
                return Err(TransferError::new("bad list reuse"));
            }
            next = end;
            Ok(&old[from..end])
        };
        let mut list = DisplayList::new();
        for item in items {
            match item {
                WireItem::Keep { from, len } => {
                    let kept = take(from, len)?;
                    spend(budget, kept.len())?;
                    for item in kept {
                        push_checked(&mut list, item.clone())?;
                    }
                }
                WireItem::Patch { from, items } => {
                    let [DisplayItem::List(base)] = take(from, 1)? else {
                        return Err(TransferError::new("not a list to change"));
                    };
                    let inner = self.list(items, Some(base), depth + 1, budget)?;
                    list.push_list(Arc::new(inner));
                }
                WireItem::List(inner) => {
                    list.push_list(Arc::new(self.list(inner, None, depth + 1, budget)?));
                }
                item => {
                    let item = self.item(item)?;
                    push_checked(&mut list, item)?;
                }
            }
        }
        if list.depth() != 0 {
            return Err(TransferError::new("unbalanced push"));
        }
        Ok(list)
    }

    fn item(&self, item: WireItem) -> Result<DisplayItem, TransferError> {
        let image = |key: ResourceKey| {
            self.images
                .get(&key)
                .cloned()
                .ok_or_else(|| TransferError::new("unknown image"))
        };
        Ok(match item {
            WireItem::Fill { shape, brush, rule } => DisplayItem::Fill { shape, brush, rule },
            WireItem::Stroke {
                shape,
                brush,
                style,
            } => DisplayItem::Stroke {
                shape,
                brush,
                style,
            },
            WireItem::Border(b) => DisplayItem::Border(b),
            WireItem::BoxShadow(s) => DisplayItem::BoxShadow(s),
            WireItem::Glyphs {
                font,
                size,
                origin,
                glyphs,
                brush,
            } => DisplayItem::Glyphs(GlyphRun {
                font: self
                    .fonts
                    .get(&font)
                    .cloned()
                    .ok_or_else(|| TransferError::new("unknown font"))?,
                size,
                origin,
                glyphs,
                brush,
            }),
            WireItem::Image { image: key, dest } => DisplayItem::Image {
                image: image(key)?,
                dest,
            },
            WireItem::TiledImage {
                image: key,
                tile,
                area,
                smoothing,
            } => DisplayItem::TiledImage {
                image: image(key)?,
                tile,
                area,
                smoothing,
            },
            WireItem::Video {
                player,
                dest,
                src,
                natural,
                smoothing,
            } => {
                if !self.players.contains(player) {
                    return Err(TransferError::new("unknown video player"));
                }
                let side = 1..=MAX_VIDEO_SIDE;
                if !side.contains(&natural.0) || !side.contains(&natural.1) {
                    return Err(TransferError::new("bad video size"));
                }
                DisplayItem::Video {
                    player,
                    dest,
                    src,
                    natural,
                    smoothing,
                }
            }
            // Only ids the browser knows for this renderer's frames are
            // ever replaced (see the browser's frame tree): any other id
            // draws nothing.
            WireItem::RemoteFrame { frame, rect } => DisplayItem::RemoteFrame { frame, rect },
            WireItem::PushClip(s, r) => DisplayItem::PushClip(s, r),
            WireItem::PushMask(s) => DisplayItem::PushMask(s),
            WireItem::PushOpacity(o) => DisplayItem::PushOpacity(o),
            WireItem::PushBlend(m) => DisplayItem::PushBlend(m),
            WireItem::PushTransform(t) => DisplayItem::PushTransform(t),
            WireItem::PushScrollOffset(v) => DisplayItem::PushScrollOffset(v),
            WireItem::PushSticky(c) => DisplayItem::PushSticky(c),
            WireItem::PushFixed(v) => DisplayItem::PushFixed(v),
            WireItem::PushScroller(g) => DisplayItem::PushScroller(g),
            WireItem::PushScrollerOffsets(o) => {
                DisplayItem::PushScrollerOffsets(Arc::new(ScrollerOffsets::new(o)))
            }
            WireItem::Pop => DisplayItem::Pop,
            WireItem::List(_) | WireItem::Keep { .. } | WireItem::Patch { .. } => {
                return Err(TransferError::new("misplaced list"));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::Color;

    fn font() -> Font {
        let mut ctx = rustomium_text::FontContext::bundled_only();
        ctx.bundled(&rustomium_text::TextStyle::default())
    }

    fn image() -> Image {
        Image::from_rgba(RgbaImage {
            width: 2,
            height: 2,
            data: vec![9; 16],
        })
    }

    fn sample(font: &Font, image: &Image) -> DisplayList {
        let mut inner = DisplayList::new();
        inner.fill_rect(Rect::new(0.0, 0.0, 5.0, 5.0), Color::BLACK);
        let mut list = DisplayList::new();
        list.push_clip(Shape::Rect(Rect::new(0.0, 0.0, 100.0, 100.0)));
        list.glyph_run(GlyphRun {
            font: font.clone(),
            size: 16.0,
            origin: Point::new(1.0, 20.0),
            glyphs: vec![Glyph {
                id: 3,
                x: 0.0,
                y: 0.0,
            }],
            brush: Brush::Solid(Color::BLACK),
        });
        list.image(image.clone(), Rect::new(0.0, 0.0, 2.0, 2.0));
        list.pop();
        list.push_list(Arc::new(inner));
        list
    }

    /// Serialization round trip with postcard, as across the IPC layer.
    fn round_trip(wire: &WireList) -> WireList {
        let bytes = postcard::to_allocvec(wire).unwrap();
        postcard::from_bytes(&bytes).unwrap()
    }

    #[test]
    fn resources_cross_once_and_lists_round_trip() {
        let (font, image) = (font(), image());
        let list = sample(&font, &image);
        let mut enc = ListEncoder::new();
        let mut dec = ListDecoder::new();
        let first = round_trip(&enc.encode(&list));
        assert_eq!(
            (first.blobs.len(), first.fonts.len(), first.images.len()),
            (1, 1, 1)
        );
        assert!(first.resource_bytes() > 1000);
        let decoded = dec.decode(first).unwrap();
        assert_eq!(decoded.len(), list.len());
        match &decoded.items()[1] {
            DisplayItem::Glyphs(run) => {
                assert_eq!(run.font.blob().as_ref(), font.blob().as_ref());
                assert_eq!(run.glyphs.len(), 1);
                assert_eq!(run.size, 16.0);
            }
            other => panic!("{other:?}"),
        }
        match &decoded.items()[2] {
            DisplayItem::Image { image: i, .. } => {
                assert_eq!(i.width(), 2);
                assert_eq!(i.data.data.data(), image.data.data.data());
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(&decoded.items()[4], DisplayItem::List(l) if l.len() == 1));

        // The second frame refers to the cached resources only.
        let second = round_trip(&enc.encode(&list));
        assert!(second.blobs.is_empty() && second.fonts.is_empty() && second.images.is_empty());
        assert_eq!(dec.decode(second).unwrap().len(), list.len());

        // Unused resources are released after a while, and sent again if needed.
        let empty = DisplayList::new();
        let mut released = Vec::new();
        for _ in 0..=RELEASE_AFTER_FRAMES + 1 {
            let w = enc.encode(&empty);
            released.extend(w.released.iter().copied());
            dec.decode(w).unwrap();
        }
        assert_eq!(released.len(), 3, "{released:?}");
        assert_eq!(dec.cached(), 0);
        let again = enc.encode(&list);
        assert_eq!(
            (again.blobs.len(), again.fonts.len(), again.images.len()),
            (1, 1, 1)
        );
        dec.decode(again).unwrap();
    }

    fn image_list(image: &Image) -> DisplayList {
        let mut list = DisplayList::new();
        list.image(image.clone(), Rect::new(0.0, 0.0, 2.0, 2.0));
        list
    }

    fn sized_image(side: u32, fill: u8) -> Image {
        Image::from_rgba(RgbaImage {
            width: side,
            height: side,
            data: vec![fill; (side * side * 4) as usize],
        })
    }

    #[test]
    fn premultiplied_images_cross_as_premultiplied() {
        let rgba = RgbaImage {
            width: 1,
            height: 1,
            data: vec![64, 0, 0, 128],
        };
        let premultiplied = Image::from_premultiplied_rgba(rgba.clone());
        let straight = Image::from_rgba(rgba);
        let mut enc = ListEncoder::new();
        let mut dec = ListDecoder::new();
        for image in [premultiplied, straight] {
            let wire = round_trip(&enc.encode(&image_list(&image)));
            let list = dec.decode(wire).unwrap();
            let Some(DisplayItem::Image { image: got, .. }) = list.items().first() else {
                panic!("an image item");
            };
            assert_eq!(got.is_premultiplied(), image.is_premultiplied());
            assert_eq!(got.straight_rgba(), image.straight_rgba());
        }
    }

    /// Clip fill rules survive the trip.
    #[test]
    fn clip_fill_rules_cross() {
        let mut list = DisplayList::new();
        let shape = Shape::Rect(Rect::new(0.0, 0.0, 2.0, 2.0));
        list.push_clip_with_rule(shape.clone(), FillRule::EvenOdd);
        list.pop();
        list.push_clip(shape);
        list.pop();
        let mut enc = ListEncoder::new();
        let decoded = ListDecoder::new()
            .decode(round_trip(&enc.encode(&list)))
            .unwrap();
        assert!(matches!(
            decoded.items(),
            [
                DisplayItem::PushClip(_, FillRule::EvenOdd),
                DisplayItem::Pop,
                DisplayItem::PushClip(_, FillRule::NonZero),
                DisplayItem::Pop
            ]
        ));
    }

    #[test]
    fn identical_frames_introduce_nothing() {
        let (font, image) = (font(), image());
        let list = sample(&font, &image);
        let mut enc = ListEncoder::new();
        assert!(!enc.encode(&list).introduces_nothing());
        let again = enc.encode(&list);
        assert!(again.introduces_nothing());
        assert_eq!(again.resource_bytes(), 0);
    }

    #[test]
    fn bulk_bytes_are_encoded_like_any_others() {
        let data: Vec<u8> = (0..300).map(|i| i as u8).collect();
        let key = ResourceKey(7);
        let blob = WireBlob {
            key,
            data: data.clone(),
        };
        let bytes = postcard::to_allocvec(&blob).unwrap();
        assert_eq!(bytes, postcard::to_allocvec(&(key, data)).unwrap());
        assert!(postcard::from_bytes::<WireBlob>(&bytes).unwrap() == blob);
        // A length beyond the message.
        assert!(postcard::from_bytes::<WireBlob>(&bytes[..200]).is_err());
    }

    #[test]
    fn frames_send_only_the_items_that_changed() {
        let page = |middle: Color| {
            let mut list = DisplayList::new();
            list.push_clip(Shape::Rect(Rect::new(0.0, 0.0, 100.0, 100.0)));
            for i in 0..10 {
                let color = if i == 5 { middle } else { Color::BLACK };
                list.fill_rect(Rect::new(0.0, i as f32, 1.0, i as f32 + 1.0), color);
            }
            list.pop();
            list
        };
        let red = Color::rgba(255, 0, 0, 255);
        let mut enc = ListEncoder::new();
        let mut dec = ListDecoder::new();
        let first = round_trip(&enc.encode(&page(Color::BLACK)));
        assert_eq!(first.items.len(), 12);
        dec.decode(first).unwrap();
        let second = round_trip(&enc.encode(&page(red)));
        assert!(
            matches!(
                second.items[..],
                [
                    WireItem::Keep { from: 0, len: 6 },
                    WireItem::Fill { .. },
                    WireItem::Keep { from: 7, len: 5 }
                ]
            ),
            "{second:?}"
        );
        assert!(!enc.unchanged());
        let decoded = dec.decode(second).unwrap();
        assert_eq!(decoded.items(), page(red).items());
        let third = enc.encode(&page(red));
        assert!(enc.unchanged() && third.items.len() == 1);
        assert_eq!(dec.decode(third).unwrap().items(), page(red).items());

        // A delta must fit the previous list, go forward in it and keep it
        // balanced.
        let with = |ranges: &[(u32, u32)]| WireList {
            items: ranges
                .iter()
                .map(|&(from, len)| WireItem::Keep { from, len })
                .collect(),
            ..WireList::default()
        };
        assert!(ListDecoder::new().decode(with(&[(0, 1)])).is_err());
        for bad in [
            &[(0, 13)][..],
            &[(u32::MAX, u32::MAX)],
            &[(0, 12), (0, 12)],
            &[(0, 8), (7, 5)],
            &[(11, 1)],
            &[(0, 1)],
        ] {
            let mut dec = ListDecoder::new();
            dec.decode(ListEncoder::new().encode(&page(red))).unwrap();
            assert!(dec.decode(with(bad)).is_err(), "{bad:?}");
        }
        assert!(dec.decode(with(&[(0, 1), (11, 1)])).is_ok());
    }

    /// Changes in several places, in nested lists too, are sent apart, and
    /// the decoder has the encoder's list after each frame.
    #[test]
    fn deltas_rebuild_every_frame() {
        let (font, image) = (font(), image());
        let mut seed = 7u32;
        let mut random = move |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) % n
        };
        let item = |v: u32| {
            let mut l = DisplayList::new();
            let at = Rect::new(v as f32, 0.0, v as f32 + 1.0, 1.0);
            match v % 5 {
                0 => l.image(image.clone(), at),
                1 => l.append(&sample(&font, &image)),
                2 => {
                    l.push_clip(Shape::Rect(at));
                    l.pop();
                }
                _ => l.fill_rect(at, Color::BLACK),
            }
            l
        };
        let build = |values: &[u32], inner: &[u32]| {
            let mut nested = DisplayList::new();
            for &v in inner {
                nested.append(&item(v));
            }
            let mut l = DisplayList::new();
            l.push_opacity(0.5);
            for (i, &v) in values.iter().enumerate() {
                if i == values.len() / 2 {
                    l.push_list(Arc::new(nested.clone()));
                }
                l.append(&item(v));
            }
            l.pop();
            l
        };
        let mut lists = [(0..200).collect::<Vec<u32>>(), (0..300).collect()];
        let (mut enc, mut dec) = (ListEncoder::new(), ListDecoder::new());
        for frame in 0..200 {
            for values in &mut lists {
                for _ in 0..random(4) {
                    let at = random(values.len() as u32 + 1) as usize;
                    let n = [1, 3, 40][random(3) as usize];
                    match random(3) {
                        0 => values
                            .splice(at..at, (0..n).map(|_| random(1000)))
                            .for_each(drop),
                        1 => drop(values.drain(at..(at + n as usize).min(values.len()))),
                        _ => values
                            .iter_mut()
                            .skip(at)
                            .take(n as usize)
                            .for_each(|v| *v += 1),
                    }
                }
            }
            let list = build(&lists[0], &lists[1]);
            let wire = round_trip(&enc.encode(&list));
            let got = dec.decode(wire).unwrap();
            assert_eq!(got.len(), list.len(), "frame {frame}");
            // (Images and fonts of the two sides have their own ids.)
            let mut check = ListEncoder::new();
            let mut expect = ListEncoder::new();
            assert_eq!(check.encode(&got), expect.encode(&list), "frame {frame}");
        }
        // Two dots far apart in a nested page: two items.
        let mut inner = lists[1].clone();
        inner.extend([3, 3, 3]);
        let page = build(&lists[0], &inner);
        enc.encode(&page);
        inner[1] = 1003;
        let last = inner.len() - 2;
        inner[last] = 1004;
        let wire = enc.encode(&build(&lists[0], &inner));
        assert!(
            postcard::to_allocvec(&wire).unwrap().len() < 400,
            "{wire:?}"
        );
    }

    #[test]
    fn a_new_document_releases_the_previous_documents_resources() {
        let (a, b) = (sized_image(4, 1), sized_image(4, 2));
        let mut enc = ListEncoder::new();
        let mut dec = ListDecoder::new();
        dec.decode(enc.encode(&image_list(&a))).unwrap();
        assert_eq!(dec.stats().held_bytes, 64);
        let next = enc.encode_new_document(&Arc::new(image_list(&b)));
        assert_eq!((next.images.len(), next.released.len()), (1, 1));
        dec.decode(next).unwrap();
        let s = dec.stats();
        assert_eq!((s.held, s.held_bytes, s.resent), (1, 64, 0));
    }

    #[test]
    fn unused_images_beyond_the_budget_are_released() {
        // Each frame shows a new 8 MiB image (an animation, a canvas).
        let mut enc = ListEncoder::new();
        let mut dec = ListDecoder::new();
        for i in 0..20u8 {
            dec.decode(enc.encode(&image_list(&sized_image(1448, i))))
                .unwrap();
            let held = dec.stats().held_bytes;
            assert!(
                held <= MAX_UNUSED_IMAGE_BYTES + 1448 * 1448 * 4,
                "frame {i}: {held} bytes held"
            );
        }
        assert_eq!(dec.stats().resent, 0);
    }

    #[test]
    fn many_large_images_cross_over_several_frames() {
        // A news page: 40 decoded 1280x720 photos (3.5 MiB each, 140 MiB in
        // all) appear at once. One frame carrying all of them exceeds the
        // IPC message limit; the encoder spreads them over frames.
        let images: Vec<Image> = (0..40u8)
            .map(|i| {
                Image::from_rgba(RgbaImage {
                    width: 1280,
                    height: 720,
                    data: vec![i; 1280 * 720 * 4],
                })
            })
            .collect();
        let mut page = DisplayList::new();
        page.fill_rect(Rect::new(0.0, 0.0, 10.0, 10.0), Color::BLACK);
        for (i, image) in images.iter().enumerate() {
            let y = i as f32 * 800.0;
            page.image(image.clone(), Rect::new(0.0, y, 1280.0, y + 720.0));
        }
        let mut enc = ListEncoder::new();
        let mut dec = ListDecoder::new();
        let mut frames = 0;
        let decoded = loop {
            frames += 1;
            let wire = enc.encode(&page);
            let bytes = postcard::to_allocvec(&wire).unwrap();
            assert!(
                bytes.len() as u64 <= MAX_FRAME_IMAGE_BYTES + 4096,
                "frame {frames}: {} bytes",
                bytes.len()
            );
            let list = dec.decode(postcard::from_bytes(&bytes).unwrap()).unwrap();
            // The frame shows the images sent so far, in order.
            let shown = list
                .items()
                .iter()
                .filter(|i| matches!(i, DisplayItem::Image { .. }))
                .count();
            assert!(shown > 0 && shown <= images.len());
            if !enc.deferred() {
                break list;
            }
            assert!(frames < 40, "no progress");
        };
        assert!(frames > 1);
        assert_eq!(decoded.len(), page.len());
        for (got, want) in decoded.items().iter().zip(page.items()) {
            match (got, want) {
                (
                    DisplayItem::Image { image: g, dest: a },
                    DisplayItem::Image { image: w, dest: b },
                ) => {
                    assert_eq!(a, b);
                    assert_eq!(g.data.data.data(), w.data.data.data());
                }
                (DisplayItem::Image { .. }, _) | (_, DisplayItem::Image { .. }) => {
                    panic!("{got:?}")
                }
                _ => {}
            }
        }
        assert_eq!(dec.stats().resent, 0);
        // Then frames are deltas again.
        assert!(enc.encode(&page).introduces_nothing() && enc.unchanged());

        // An image too large to send at all is left out without holding
        // back the others.
        let side = 4096 + 8;
        let huge = Image::from_rgba(RgbaImage {
            width: side,
            height: side,
            data: vec![7; (side * side * 4) as usize],
        });
        let mut list = image_list(&huge);
        list.image(images[0].clone(), Rect::new(0.0, 0.0, 2.0, 2.0));
        let mut enc = ListEncoder::new();
        let wire = enc.encode(&list);
        assert_eq!((wire.images.len(), wire.items.len()), (1, 1));
        assert!(!enc.deferred());
    }

    #[test]
    fn installed_fonts_are_named_not_sent() {
        let mut ctx = rustomium_text::FontContext::with_system_fonts();
        let fonts = ctx.resolve(&rustomium_text::TextStyle::default());
        let Some(font) = fonts.into_iter().find(|f| f.system_file().is_some()) else {
            eprintln!("no installed font: skipped");
            return;
        };
        let list = sample(&font, &image());
        let mut enc = ListEncoder::new();
        let mut dec = ListDecoder::new();
        let wire = round_trip(&enc.encode(&list));
        assert!(wire.blobs.is_empty(), "the font file is not copied");
        assert_eq!(wire.system_files.len(), 1);
        assert_eq!(wire.resource_bytes(), 16, "only the image's pixels travel");
        let decoded = dec.decode(wire).unwrap();
        match &decoded.items()[1] {
            DisplayItem::Glyphs(run) => {
                assert_eq!(run.font.blob().as_ref(), font.blob().as_ref());
                assert_eq!(run.font.system_file(), font.system_file());
            }
            other => panic!("{other:?}"),
        }
        // Encoded once more (the browser forwards lists to the GPU
        // process), the file is still named, not copied.
        let again = ListEncoder::new().encode(&decoded);
        assert!(again.blobs.is_empty());
        assert_eq!(again.system_files.len(), 1);
        // A renderer cannot name files the font service did not hand out.
        let bad = WireList {
            system_files: vec![WireSystemFile {
                key: ResourceKey(9),
                file: font.system_file().unwrap() ^ 1,
            }],
            ..WireList::default()
        };
        assert!(ListDecoder::new().decode(bad).is_err());
    }

    /// Out-of-process iframe placeholders cross unchanged (the browser
    /// replaces them, see docs/design-oopif.md §7).
    #[test]
    fn remote_frame_placeholders_round_trip() {
        let mut list = DisplayList::new();
        list.push_clip(Shape::Rect(Rect::new(0.0, 0.0, 50.0, 50.0)));
        list.remote_frame(7 << 32 | 3, Rect::new(10.0, 20.0, 310.0, 170.0));
        list.pop();
        let mut enc = ListEncoder::new();
        let mut dec = ListDecoder::new();
        let decoded = dec.decode(round_trip(&enc.encode(&list))).unwrap();
        assert_eq!(decoded.items(), list.items());
        assert_eq!(decoded.remote_frames(), vec![7 << 32 | 3]);
    }

    /// The deepest lists accepted are within the nesting limit of messages.
    #[test]
    fn nested_lists_cross_in_messages() {
        let nested = |lists: usize| {
            let mut list = DisplayList::new();
            list.push_clip(Shape::Path(crate::Path::rect(Rect::new(
                0.0, 0.0, 9.0, 9.0,
            ))));
            list.pop();
            for _ in 0..lists {
                let mut outer = DisplayList::new();
                outer.push_list(Arc::new(list));
                list = outer;
            }
            list
        };
        let send = |list: &DisplayList, dec: &mut ListDecoder| {
            let wire = ListEncoder::new().encode(list);
            // (Within a message's own levels.)
            let bytes = rustomium_ipc::wire::encode(&Some(Some(Some((wire,))))).unwrap();
            let wire: Option<Option<Option<(WireList,)>>> =
                rustomium_ipc::wire::decode(&bytes).unwrap();
            dec.decode(wire.unwrap().unwrap().unwrap().0)
        };
        let mut dec = ListDecoder::new();
        let deepest = nested(MAX_NESTING);
        assert_eq!(send(&deepest, &mut dec).unwrap().items(), deepest.items());
        assert!(send(&nested(MAX_NESTING + 1), &mut dec).is_err());
    }

    #[test]
    fn hostile_lists_are_rejected() {
        let mut dec = ListDecoder::new();
        let bad = |items: Vec<WireItem>| WireList {
            items,
            ..WireList::default()
        };
        assert!(dec.decode(bad(vec![WireItem::Pop])).is_err());
        assert!(dec.decode(bad(vec![WireItem::PushOpacity(0.5)])).is_err());
        assert!(
            dec.decode(bad(vec![WireItem::Image {
                image: ResourceKey(1),
                dest: Rect::new(0.0, 0.0, 1.0, 1.0)
            }]))
            .is_err()
        );
        let mut deep = WireItem::Pop;
        for _ in 0..100 {
            deep = WireItem::List(vec![deep]);
        }
        assert!(dec.decode(bad(vec![deep])).is_err());
        // Changes of what is no list, or was never sent.
        let patch = |from| WireItem::Patch {
            from,
            items: Vec::new(),
        };
        assert!(dec.decode(bad(vec![patch(0)])).is_err());
        let mut opacity = DisplayList::new();
        opacity.push_opacity(0.5);
        opacity.pop();
        dec.decode(ListEncoder::new().encode(&opacity)).unwrap();
        assert!(dec.decode(bad(vec![patch(0)])).is_err());
        let wrong_size = WireList {
            images: vec![WireImage {
                key: ResourceKey(1),
                width: 4,
                height: 4,
                rgba: vec![0; 3],
                premultiplied: false,
            }],
            ..WireList::default()
        };
        assert!(dec.decode(wrong_size).is_err());
        let not_a_font = WireList {
            blobs: vec![WireBlob {
                key: ResourceKey(2),
                data: b"not a font".to_vec(),
            }],
            fonts: vec![WireFont {
                key: ResourceKey(3),
                blob: ResourceKey(2),
                index: 0,
                coords: Vec::new(),
                family: "x".into(),
                embolden: false,
                skew: None,
            }],
            ..WireList::default()
        };
        assert!(dec.decode(not_a_font).is_err());
        // Balanced nesting within the limits is fine.
        assert!(
            dec.decode(bad(vec![
                WireItem::PushOpacity(0.5),
                WireItem::List(vec![]),
                WireItem::Pop
            ]))
            .is_ok()
        );
    }

    /// Runs put in, taken out and changed among others are sent as such,
    /// and the lists decoded are those encoded.
    #[test]
    fn lists_of_runs_send_what_changed() {
        let font = font();
        let run = |k: u16| {
            let mut l = DisplayList::new();
            for i in 0..32u16 {
                l.fill_rect(
                    Rect::new(f32::from(k), f32::from(i), 5.0, 5.0),
                    Color::BLACK,
                );
            }
            l.glyph_run(GlyphRun {
                font: font.clone(),
                size: 16.0,
                origin: Point::new(f32::from(k), 20.0),
                glyphs: vec![Glyph {
                    id: u32::from(k),
                    x: 0.0,
                    y: 0.0,
                }],
                brush: Color::BLACK.into(),
            });
            l.fold_run(0..33)
        };
        let of = |runs: &[Arc<DisplayList>]| {
            let mut l = DisplayList::new();
            for r in runs {
                l.push(DisplayItem::List(r.clone()));
            }
            l
        };
        let mut runs: Vec<_> = (0..60).map(run).collect();
        let mut enc = ListEncoder::new();
        let mut dec = ListDecoder::new();
        let send = |enc: &mut ListEncoder, dec: &mut ListDecoder, runs: &[Arc<DisplayList>]| {
            let list = of(runs);
            let wire = enc.encode(&list);
            let size = format!("{:?}", wire.items).len();
            let back = dec.decode(wire).expect("decoded");
            // (The fonts are the same in another allocation.)
            let what = |l: &DisplayList| -> Vec<(usize, DisplayItem, u32)> {
                l.items()
                    .iter()
                    .map(|i| match i {
                        DisplayItem::List(l) => match &l.items()[32] {
                            DisplayItem::Glyphs(g) => {
                                (l.len(), l.items()[0].clone(), g.glyphs[0].id)
                            }
                            other => panic!("{other:?}"),
                        },
                        other => panic!("{other:?}"),
                    })
                    .collect()
            };
            assert_eq!(what(&back), what(&list));
            size
        };
        let full = send(&mut enc, &mut dec, &runs);
        assert!(send(&mut enc, &mut dec, &runs) * 100 < full);
        // One in, one out, one changed, far from each other.
        runs.insert(5, run(100));
        runs.remove(40);
        runs[50] = run(101);
        let some = send(&mut enc, &mut dec, &runs);
        assert!(some * 10 < full, "{some} of {full}");
    }
}
