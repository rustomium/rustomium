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
use std::sync::Arc;

use rustomium_text::{Blob, Font};
use serde::{Deserialize, Serialize};

use crate::display_list::{
    Border, BoxShadow, Brush, DisplayItem, DisplayList, FillRule, Glyph, GlyphRun, ImageSmoothing,
    Shape, StrokeStyle,
};
use crate::geom::{Affine, Point, Rect};
use crate::image::{Image, RgbaImage};

/// Resources unused for this many frames are released.
pub const RELEASE_AFTER_FRAMES: u64 = 120;
/// Deepest nesting of embedded lists accepted.
pub const MAX_NESTING: usize = 32;
/// Most items (all nesting levels) accepted in one list.
pub const MAX_ITEMS: usize = 4_000_000;
/// Largest image side accepted.
pub const MAX_IMAGE_SIDE: u32 = 32_768;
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
    PushClip(Shape),
    PushMask(Shape),
    PushOpacity(f32),
    PushTransform(Affine),
    Pop,
    List(Vec<WireItem>),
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
    /// Non-premultiplied RGBA8, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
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

/// An encoded display list plus the resources it introduces.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WireList {
    /// The items.
    pub items: Vec<WireItem>,
    /// Font files the decoder has not seen.
    pub blobs: Vec<WireBlob>,
    /// Font faces the decoder has not seen.
    pub fonts: Vec<WireFont>,
    /// Images the decoder has not seen.
    pub images: Vec<WireImage>,
    /// Keys the decoder may forget (fonts, images, then font files).
    pub released: Vec<ResourceKey>,
}

impl WireList {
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
        self.frame += 1;
        let mut out = WireList::default();
        let items = self.items(list, &mut out);
        out.items = items;
        // Release what the decoder holds but recent frames did not use.
        let frame = self.frame;
        let stale: HashSet<ResourceKey> = self
            .sent
            .iter()
            .filter(|&(k, &last)| {
                frame - last > RELEASE_AFTER_FRAMES && !self.font_blob.values().any(|b| b == k)
            })
            .map(|(&k, _)| k)
            .collect();
        if !stale.is_empty() {
            for k in &stale {
                self.sent.remove(k);
                self.font_blob.remove(k);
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

    fn items(&mut self, list: &DisplayList, out: &mut WireList) -> Vec<WireItem> {
        list.items()
            .iter()
            .map(|item| match item {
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
                DisplayItem::Image { image, dest } => WireItem::Image {
                    image: self.image(image, out),
                    dest: *dest,
                },
                DisplayItem::TiledImage {
                    image,
                    tile,
                    area,
                    smoothing,
                } => WireItem::TiledImage {
                    image: self.image(image, out),
                    tile: *tile,
                    area: *area,
                    smoothing: *smoothing,
                },
                DisplayItem::PushClip(s) => WireItem::PushClip(s.clone()),
                DisplayItem::PushMask(s) => WireItem::PushMask(s.clone()),
                DisplayItem::PushOpacity(o) => WireItem::PushOpacity(*o),
                DisplayItem::PushTransform(t) => WireItem::PushTransform(*t),
                DisplayItem::Pop => WireItem::Pop,
                DisplayItem::List(inner) => WireItem::List(self.items(inner, out)),
            })
            .collect()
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
        let blob_key = *self
            .blob_keys
            .entry(blob.id())
            .or_insert_with(|| hash_bytes(b'f', blob.as_ref()));
        if !self.touch(blob_key) {
            out.blobs.push(WireBlob {
                key: blob_key,
                data: blob.as_ref().to_vec(),
            });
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

    fn image(&mut self, image: &Image, out: &mut WireList) -> ResourceKey {
        let pixels = image.data.data.data();
        let key = *self
            .image_keys
            .entry(image.id())
            .or_insert_with(|| hash_bytes(b'i', pixels));
        if !self.touch(key) {
            out.images.push(WireImage {
                key,
                width: image.width(),
                height: image.height(),
                rgba: pixels.to_vec(),
            });
        }
        key
    }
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

/// Rebuilds display lists from [`WireList`]s of one connection.
#[derive(Default)]
pub struct ListDecoder {
    blobs: HashMap<ResourceKey, Blob<u8>>,
    fonts: HashMap<ResourceKey, Font>,
    images: HashMap<ResourceKey, Image>,
    next_font_id: u64,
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
    /// A fresh decoder.
    pub fn new() -> ListDecoder {
        ListDecoder {
            next_font_id: 1 << 48,
            ..ListDecoder::default()
        }
    }

    /// Number of cached resources (font files, faces, images).
    pub fn cached(&self) -> usize {
        self.blobs.len() + self.fonts.len() + self.images.len()
    }

    /// Decodes one frame's list. On error the caches may hold the
    /// resources of the rejected list; the caller should drop the
    /// connection anyway.
    pub fn decode(&mut self, wire: WireList) -> Result<DisplayList, TransferError> {
        // Keys are not re-hashed: they only name resources within this
        // connection, so a renderer that lies about them only confuses
        // its own pictures.
        for blob in wire.blobs {
            self.blobs.insert(blob.key, Blob::new(Arc::new(blob.data)));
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
            .ok_or_else(|| TransferError::new("not a font"))?;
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
            let image = Image::from_rgba(RgbaImage {
                width: img.width,
                height: img.height,
                data: img.rgba,
            });
            self.images.insert(img.key, image);
        }
        let mut budget = MAX_ITEMS;
        let list = self.list(wire.items, 0, &mut budget)?;
        for key in wire.released {
            self.fonts.remove(&key);
            self.images.remove(&key);
            self.blobs.remove(&key);
        }
        Ok(list)
    }

    fn list(
        &self,
        items: Vec<WireItem>,
        depth: usize,
        budget: &mut usize,
    ) -> Result<DisplayList, TransferError> {
        if depth > MAX_NESTING {
            return Err(TransferError::new("lists nested too deeply"));
        }
        if items.len() > *budget {
            return Err(TransferError::new("too many items"));
        }
        *budget -= items.len();
        let mut list = DisplayList::new();
        for item in items {
            match item {
                WireItem::Pop if list.depth() == 0 => {
                    return Err(TransferError::new("unbalanced pop"));
                }
                WireItem::List(inner) => {
                    list.push_list(Arc::new(self.list(inner, depth + 1, budget)?));
                }
                item => list.push(self.item(item)?),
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
            WireItem::PushClip(s) => DisplayItem::PushClip(s),
            WireItem::PushMask(s) => DisplayItem::PushMask(s),
            WireItem::PushOpacity(o) => DisplayItem::PushOpacity(o),
            WireItem::PushTransform(t) => DisplayItem::PushTransform(t),
            WireItem::Pop => DisplayItem::Pop,
            WireItem::List(_) => return Err(TransferError::new("misplaced list")),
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
        let wrong_size = WireList {
            images: vec![WireImage {
                key: ResourceKey(1),
                width: 4,
                height: 4,
                rgba: vec![0; 3],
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
}
