//! Out-of-process renderers: what replaces the in-process side channel.
//!
//! A renderer process gets, in [`ToRenderer::Init`], transfer tokens for
//! ([`RemoteResources`]):
//!
//! - its own **site-locked network connection** (an OS link the browser
//!   opened with [`NetClient::connect_link`] and moved into the network
//!   service and into the renderer), and
//! - a **shared memory frame buffer** created by the browser, and
//! - a link to the browser's **font service** ([`crate::fonts`]).
//!
//! Frames are encoded with [`ListEncoder`] (fonts and images by content
//! hash, each crossing once per renderer) into a [`FramePacket`], written
//! into the frame buffer and announced with
//! [`FromRenderer::Frame`]`(`[`FrameData::Shared`]`)`; the browser copies the
//! bytes out, acknowledges with [`ToRenderer::FrameAck`] (the buffer is free
//! again), validates and decodes them ([`ListDecoder`]) and puts the
//! [`Frame`] into the handle's [`crate::FrameSlot`]. A frame that arrives
//! while the buffer is still busy, or that is larger than the buffer,
//! travels inline in the message instead. The `FrameReady` message that
//! follows reaches the tab exactly as in single-process mode.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Instant;

use rustomium_gfx::transfer::{ListDecoder, ListEncoder, VideoPlayers, WireList};
use rustomium_gfx::{Color, Rect, ScrollNode, Vec2};
use rustomium_ipc::os::{LinkEnd, SharedMemory, TransferToken};
use rustomium_ipc::{Killer, Receiver, Sender};
use rustomium_net::NetClient;
use serde::{Deserialize, Serialize};

use crate::protocol::{FromRenderer, NavigationId, ToRenderer, Viewport};
use crate::{Frame, FrameSlot, Resources, Waker};

/// Size of the shared frame buffer of one renderer process.
pub const FRAME_BUFFER_SIZE: usize = 32 * 1024 * 1024;

/// Resources of a renderer process (see the module documentation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteResources {
    /// The renderer's site-locked network connection.
    pub net: TransferToken,
    /// The shared frame buffer.
    pub frames: TransferToken,
    /// The renderer's site-locked storage connection and its lock.
    pub storage: Option<(TransferToken, rustomium_net::SiteLock)>,
    /// The site lock of the network connection (see
    /// [`NetClient::set_site_lock`]).
    pub lock: rustomium_net::SiteLock,
    /// The link to the browser's font service (`None`: the renderer uses
    /// the bundled font only), see [`crate::fonts`].
    pub fonts: Option<TransferToken>,
}

/// How a frame's bytes travel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameData {
    /// In the shared frame buffer, at offset 0.
    Shared {
        /// The frame number.
        frame: u64,
        /// Length of the encoded [`FramePacket`].
        len: u64,
    },
    /// In the message.
    Inline(#[serde(with = "rustomium_base::bulk")] Vec<u8>),
    /// A frame could not be sent; resource caches start over.
    Reset,
}

/// A frame as it crosses the process boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FramePacket {
    /// Frame number.
    pub id: u64,
    /// The navigation that produced the document.
    pub navigation: NavigationId,
    /// The encoded display list.
    pub list: WireList,
    /// Scrollable width.
    pub document_width: f32,
    /// Scrollable height.
    pub document_height: f32,
    /// The viewport the frame was laid out for.
    pub viewport: Viewport,
    /// Background colour.
    pub background: Color,
    /// Nested scroll areas.
    pub scroll_regions: Vec<Rect>,
    /// The scroll tree of `overflow` scrollers.
    pub scrollers: Vec<ScrollNode>,
    /// The last scroller update applied.
    pub scroll_seq: u64,
    /// Time the renderer spent encoding the list, in µs.
    pub encode_micros: u64,
}

/// The scroll tree of a frame from a renderer, made safe for the
/// compositor: at most [`crate::protocol::MAX_SCROLLERS`] nodes, with
/// finite, non-negative ranges and offsets.
fn sanitized_scrollers(mut nodes: Vec<ScrollNode>) -> Vec<ScrollNode> {
    nodes.truncate(crate::protocol::MAX_SCROLLERS);
    let fix = |v: f32| if v.is_finite() { v.max(0.0) } else { 0.0 };
    for n in &mut nodes {
        n.max = Vec2::new(fix(n.max.x), fix(n.max.y));
        n.offset = Vec2::new(fix(n.offset.x).min(n.max.x), fix(n.offset.y).min(n.max.y));
    }
    nodes
}

/// The renderer side: encodes frames and sends them.
pub(crate) struct RemoteFrames {
    shm: SharedMemory,
    out: Sender<FromRenderer>,
    encoder: Mutex<ListEncoder>,
    /// Last frame written to the shared buffer, and the last acknowledged.
    in_buffer: AtomicU64,
    acked: Arc<AtomicU64>,
    /// The navigation of the last frame sent (a new one releases the
    /// previous document's resources).
    navigation: Mutex<Option<NavigationId>>,
    /// What the last frame sent showed besides its list (see
    /// [`RemoteFrames::put`]).
    last_shown: Mutex<Option<Shown>>,
    /// The last frame given to [`RemoteFrames::put`] (see
    /// [`RemoteFrames::release_images`]).
    last: Mutex<Option<Arc<Frame>>>,
}

/// A frame's picture apart from its display list.
#[derive(PartialEq)]
struct Shown {
    navigation: NavigationId,
    size: (f32, f32),
    viewport: Viewport,
    background: Color,
    scroll_regions: Vec<Rect>,
    scrollers: Vec<ScrollNode>,
    scroll_seq: u64,
}

impl RemoteFrames {
    pub(crate) fn acks(&self) -> Arc<AtomicU64> {
        self.acked.clone()
    }

    /// Encodes and sends `frame`; returns `false` if it was not sent
    /// because it shows exactly what the last frame showed (a page whose
    /// DOM keeps changing without visible effect: a timer touching hidden
    /// elements). The browser would only decode and repaint the same
    /// picture.
    pub(crate) fn put(&self, frame: &Arc<Frame>) -> bool {
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(frame.clone());
        let start = Instant::now();
        let mut encoder = self.encoder.lock().unwrap_or_else(PoisonError::into_inner);
        let new_document = {
            let mut last = self
                .navigation
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            last.replace(frame.navigation)
                .is_some_and(|n| n != frame.navigation)
        };
        let list = if new_document {
            encoder.encode_new_document(&frame.list)
        } else {
            encoder.encode_shared(&frame.list)
        };
        {
            let shown = Shown {
                navigation: frame.navigation,
                size: (frame.document_width, frame.document_height),
                viewport: frame.viewport,
                background: frame.background,
                scroll_regions: frame.scroll_regions.clone(),
                scrollers: frame.scrollers.clone(),
                scroll_seq: frame.scroll_seq,
            };
            let mut last = self
                .last_shown
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if encoder.unchanged() && list.introduces_nothing() && last.as_ref() == Some(&shown) {
                return false;
            }
            *last = Some(shown);
        }
        let size = list.resource_bytes() + 64 * 1024;
        let packet = FramePacket {
            id: frame.id,
            navigation: frame.navigation,
            list,
            document_width: frame.document_width,
            document_height: frame.document_height,
            viewport: frame.viewport,
            background: frame.background,
            scroll_regions: frame.scroll_regions.clone(),
            scrollers: frame.scrollers.clone(),
            scroll_seq: frame.scroll_seq,
            encode_micros: start.elapsed().as_micros() as u64,
        };
        let Ok(bytes) = rustomium_ipc::wire::encode_sized(&packet, size) else {
            // Too large for any message: start the caches over.
            *encoder = ListEncoder::new();
            let _ = self.out.send(FromRenderer::Frame(FrameData::Reset));
            *self
                .last_shown
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
            return false;
        };
        let free = self.acked.load(Ordering::Acquire) >= self.in_buffer.load(Ordering::Acquire);
        let data = if free && bytes.len() <= self.shm.len() && self.shm.write(0, &bytes).is_ok() {
            self.in_buffer.store(frame.id, Ordering::Release);
            FrameData::Shared {
                frame: frame.id,
                len: bytes.len() as u64,
            }
        } else {
            FrameData::Inline(bytes)
        };
        // `false` when the browser is gone (the main loop notices).
        self.out.send(FromRenderer::Frame(data)).is_ok()
    }
}

impl RemoteFrames {
    /// See [`crate::FrameSink::images_pending`].
    pub(crate) fn images_pending(&self) -> bool {
        self.encoder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .deferred()
    }

    /// Lets the browser release the fonts and images it holds for this
    /// renderer (a page hidden for a while): the caches start over
    /// ([`FrameData::Reset`]) and the last frame is sent again without its
    /// images, as frame `id`. The next frame carries every resource again.
    /// Returns whether a frame was sent (the caller announces it with
    /// [`FromRenderer::FrameReady`]).
    pub(crate) fn release_images(&self, id: u64) -> bool {
        let Some(last) = self
            .last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return false;
        };
        *self.encoder.lock().unwrap_or_else(PoisonError::into_inner) = ListEncoder::new();
        *self
            .last_shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        if self
            .out
            .send(FromRenderer::Frame(FrameData::Reset))
            .is_err()
        {
            return false;
        }
        let stripped = Arc::new(Frame {
            id,
            list: last.list.without_images(),
            ..(*last).clone()
        });
        self.put(&stripped)
    }
}

/// Builds a renderer process's resources from its [`RemoteResources`].
pub(crate) fn claim(r: RemoteResources, out: Sender<FromRenderer>) -> std::io::Result<Resources> {
    let net = NetClient::from_endpoint(LinkEnd::claim(r.net)?.into_endpoint()?)?;
    net.set_site_lock(r.lock);
    let shm = SharedMemory::claim(r.frames)?;
    let storage = match r.storage {
        Some((token, lock)) => Some(rustomium_storage::StorageClient::from_endpoint(
            LinkEnd::claim(token)?.into_endpoint()?,
            lock,
        )?),
        None => None,
    };
    Ok(Resources {
        net,
        frames: crate::FrameSink::Remote(Arc::new(RemoteFrames {
            shm,
            out,
            encoder: Mutex::new(ListEncoder::new()),
            in_buffer: AtomicU64::new(0),
            acked: Arc::new(AtomicU64::new(0)),
            navigation: Mutex::new(None),
            last_shown: Mutex::new(None),
            last: Mutex::new(None),
        })),
        waker: None,
        storage,
        fonts: match r.fonts {
            Some(token) => Some(crate::fonts::FontServiceClient::connect(token)?),
            None => None,
        },
    })
}

/// Frame transfer measurements of one renderer, kept by the browser.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FrameStats {
    /// Frames received.
    pub frames: u64,
    /// Frames that came through the shared buffer.
    pub shared: u64,
    /// Encoded bytes received (lists and resources).
    pub bytes: u64,
    /// Font file and pixel bytes among them.
    pub resource_bytes: u64,
    /// Largest encoded frame.
    pub max_bytes: u64,
    /// Total renderer-side encoding time, µs.
    pub encode_micros: u64,
    /// Total browser-side copy + decode time, µs.
    pub decode_micros: u64,
    /// Font file and pixel bytes the browser holds for this renderer
    /// (installed fonts it maps itself are not counted).
    pub held_bytes: u64,
    /// Resources received again while the browser still held them (0
    /// unless the encoder misbehaves).
    pub resent: u64,
}

impl std::fmt::Display for FrameStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let per = |v: u64| v.checked_div(self.frames).unwrap_or(0);
        write!(
            f,
            "{} frames ({} via shared memory), {:.1} KiB total ({:.1} KiB fonts/images), \
             largest {:.1} KiB, encode {:.2} ms/frame, copy+decode {:.2} ms/frame, \
             {:.1} KiB of fonts/images held, {} resent",
            self.frames,
            self.shared,
            self.bytes as f64 / 1024.0,
            self.resource_bytes as f64 / 1024.0,
            self.max_bytes as f64 / 1024.0,
            per(self.encode_micros) as f64 / 1000.0,
            per(self.decode_micros) as f64 / 1000.0,
            self.held_bytes as f64 / 1024.0,
            self.resent,
        )
    }
}

/// The browser side of one renderer process: reads its messages, turns
/// frames into [`Frame`]s and forwards everything else.
pub(crate) struct Pump {
    pub(crate) receiver: Receiver<FromRenderer>,
    pub(crate) acks: Sender<ToRenderer>,
    pub(crate) forward: mpsc::Sender<FromRenderer>,
    pub(crate) slot: FrameSlot,
    pub(crate) shm: SharedMemory,
    pub(crate) waker: Option<Waker>,
    pub(crate) killer: Killer,
    pub(crate) stats: Arc<Mutex<FrameStats>>,
    pub(crate) broken: Arc<AtomicBool>,
    /// The video players the browser created for this renderer.
    pub(crate) players: VideoPlayers,
    /// The renderer's process id (trace chunks are attributed to it).
    pub(crate) pid: Option<u32>,
}

impl Pump {
    pub(crate) fn run(self) {
        let mut decoder = ListDecoder::with_players(self.players.clone());
        let trace = std::env::var_os("RUSTOMIUM_TRACE_FRAMES").is_some();
        while let Ok(msg) = self.receiver.recv() {
            // Trace chunks go to the browser's tracing session, not to the tab.
            let msg = match msg {
                FromRenderer::Trace(chunk) => {
                    rustomium_base::trace::deliver_from(*chunk, self.pid);
                    continue;
                }
                msg => msg,
            };
            let FromRenderer::Frame(data) = msg else {
                if self.forward.send(msg).is_err() {
                    return;
                }
                if let Some(w) = &self.waker {
                    w();
                }
                continue;
            };
            let start = Instant::now();
            let mut span =
                rustomium_base::trace::span(rustomium_base::trace::Category::Ipc, "Receive frame");
            let (bytes, shared) = match data {
                FrameData::Shared { frame, len } => {
                    let bytes = usize::try_from(len)
                        .ok()
                        .and_then(|len| self.shm.read(0, len).ok());
                    // The buffer is ours to read until we acknowledge.
                    let _ = self.acks.send(ToRenderer::FrameAck { frame });
                    (bytes, true)
                }
                FrameData::Inline(bytes) => (Some(bytes), false),
                FrameData::Reset => {
                    decoder = ListDecoder::with_players(self.players.clone());
                    continue;
                }
            };
            let mut why = "the frame bytes could not be read".to_owned();
            let frame = bytes.as_deref().and_then(|b| {
                let packet: FramePacket = match rustomium_ipc::wire::decode(b) {
                    Ok(p) => p,
                    Err(e) => {
                        why = format!("undecodable frame packet ({} bytes): {e}", b.len());
                        return None;
                    }
                };
                let resource_bytes = packet.list.resource_bytes();
                let encode = packet.encode_micros;
                let counts = (
                    packet.list.blobs.len(),
                    packet.list.images.len(),
                    packet.list.released.len(),
                    packet.list.system_files.len(),
                );
                let list = match decoder.decode(packet.list) {
                    Ok(l) => l,
                    Err(e) => {
                        why = format!("invalid display list: {e}");
                        return None;
                    }
                };
                if trace {
                    let d = decoder.stats();
                    eprintln!(
                        "rustomium: frame {} from renderer: {:.1} KiB ({:.1} KiB in {} font files, {} images, {} installed fonts named), \
                         {} released; browser holds {} resources ({:.1} MiB), {} resent ({:.1} KiB)",
                        packet.id,
                        b.len() as f64 / 1024.0,
                        resource_bytes as f64 / 1024.0,
                        counts.0,
                        counts.1,
                        counts.3,
                        counts.2,
                        d.held,
                        d.held_bytes as f64 / 1048576.0,
                        d.resent,
                        d.resent_bytes as f64 / 1024.0,
                    );
                }
                Some((
                    Frame {
                        id: packet.id,
                        navigation: packet.navigation,
                        list,
                        document_width: packet.document_width,
                        document_height: packet.document_height,
                        viewport: packet.viewport.sanitized(),
                        background: packet.background,
                        scroll_regions: packet.scroll_regions,
                        scrollers: sanitized_scrollers(packet.scrollers),
                        scroll_seq: packet.scroll_seq,
                    },
                    b.len() as u64,
                    resource_bytes as u64,
                    encode,
                ))
            });
            let Some((frame, len, resource_bytes, encode)) = frame else {
                // A renderer that sends broken frames is compromised or
                // buggy: terminate it (the tab shows the crash page).
                eprintln!("rustomium: renderer terminated: {why}");
                self.broken.store(true, Ordering::Release);
                self.killer.kill();
                return;
            };
            {
                let mut s = self.stats.lock().unwrap_or_else(PoisonError::into_inner);
                s.frames += 1;
                s.shared += u64::from(shared);
                s.bytes += len;
                s.resource_bytes += resource_bytes;
                s.max_bytes = s.max_bytes.max(len);
                s.encode_micros += encode;
                s.decode_micros += start.elapsed().as_micros() as u64;
                let d = decoder.stats();
                s.held_bytes = d.held_bytes;
                s.resent = d.resent;
            }
            span.arg("frame", frame.id).arg("bytes", len);
            drop(span);
            self.slot.put(Arc::new(frame));
        }
    }
}
