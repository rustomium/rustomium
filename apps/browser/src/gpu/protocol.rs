//! Messages between the browser and the GPU process
//! (docs/design-gpu-process.md §3).

use rustomium_gfx::transfer::WireList;
use rustomium_gfx::{Color, GfxError, VideoFrame, YuvFormat, YuvPlane, YuvToRgb};
use rustomium_ipc::os::TransferToken;
use rustomium_renderer::fonts::FontFileGrant;
use serde::{Deserialize, Serialize};

/// Largest window side the GPU process accepts (device pixels).
#[cfg_attr(not(windows), allow(dead_code))] // the GPU process runs on Windows only
pub(crate) const MAX_SURFACE_SIDE: u32 = 16_384;

/// Size of a surface's first frame buffer (see [`ToGpu::FrameBuffer`]).
pub(crate) const MIN_FRAME_BUFFER: usize = 8 * 1024 * 1024;
/// Largest frame buffer: an encoded frame cannot be larger anyway
/// ([`rustomium_ipc::wire::MAX_MESSAGE_SIZE`]).
pub(crate) const MAX_FRAME_BUFFER: usize = rustomium_ipc::wire::MAX_MESSAGE_SIZE;

/// The browser's message to the GPU process.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum ToGpu {
    /// First message: how to render (`path`: a `RustOMIUM_GPU` value).
    Init {
        /// `auto`, `gpu`, `warp` or `cpu`.
        path: String,
        /// The crash guard allows D3D12 only.
        d3d12_only: bool,
    },
    /// Create a child window for surface `id` and answer
    /// [`FromGpu::SurfaceWindow`].
    CreateSurface {
        /// Chosen by the browser.
        id: u64,
        /// Device pixels.
        width: u32,
        /// Device pixels.
        height: u32,
    },
    /// The browser re-parented the window of surface `id` into its own:
    /// the GPU process may present into it now.
    SurfaceAttached {
        /// The surface.
        id: u64,
    },
    /// The shared buffer that frames of surface `id` are written to from
    /// now on (replaces the previous one; a new process gets new ones).
    FrameBuffer {
        /// The surface.
        id: u64,
        /// A [`rustomium_ipc::os::SharedMemory`] section.
        buffer: TransferToken,
    },
    /// A frame for surface `id`: an encoded [`GpuFrame`]. With one frame
    /// in flight per surface, the buffer is the browser's again once the
    /// frame was presented ([`FromGpu::Presented`]).
    Frame {
        /// The surface.
        id: u64,
        /// Where the bytes are.
        data: FrameData,
    },
    /// Send [`FromGpu::BeginFrame`] once per display frame (`true`) or
    /// stop (`false`).
    BeginFrames {
        /// On or off.
        on: bool,
    },
    /// The window of surface `id` goes away.
    DestroySurface {
        /// The surface.
        id: u64,
    },
}

/// Where the bytes of a [`GpuFrame`] are.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum FrameData {
    /// At offset 0 of the surface's frame buffer ([`ToGpu::FrameBuffer`]).
    Shared {
        /// Length in bytes.
        len: u64,
    },
    /// In the message (a frame larger than any buffer the browser could
    /// make).
    Inline(#[serde(with = "rustomium_base::bulk")] Vec<u8>),
}

/// One frame of a window: its composited display list and what the list
/// refers to that the GPU process has not received yet.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct GpuFrame {
    /// The surface.
    pub(crate) id: u64,
    /// Echoed in [`FromGpu::Presented`].
    pub(crate) seq: u64,
    /// Device pixels.
    pub(crate) width: u32,
    /// Device pixels.
    pub(crate) height: u32,
    /// Device pixels per logical pixel.
    pub(crate) scale: f32,
    /// Window background.
    pub(crate) background: Color,
    /// The list (resources by content hash, per surface).
    pub(crate) list: WireList,
    /// Installed font files the list names for the first time.
    pub(crate) fonts: Vec<FontFileGrant>,
    /// Every `Video` key the list names (players and WebGL surfaces).
    pub(crate) players: Vec<u64>,
    /// Video frames that changed since the surface's last frame.
    pub(crate) videos: Vec<WireVideoFrame>,
    /// WebGL surfaces that presented since the surface's last frame.
    pub(crate) gl: Vec<WireGlImage>,
}

/// A decoded video frame (YUV planes).
#[derive(Serialize, Deserialize)]
pub(crate) struct WireVideoFrame {
    pub(crate) key: u64,
    pub(crate) id: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// [`YuvFormat`] as [`format_code`] numbers it.
    pub(crate) format: u8,
    pub(crate) matrix: [[f32; 3]; 3],
    pub(crate) offset: [f32; 3],
    /// `(offset, stride)` per plane.
    pub(crate) planes: Vec<(u64, u64)>,
    #[serde(with = "rustomium_base::bulk")]
    pub(crate) data: Vec<u8>,
}

impl std::fmt::Debug for WireVideoFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireVideoFrame")
            .field("key", &self.key)
            .field("id", &self.id)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

fn format_code(f: YuvFormat) -> u8 {
    match f {
        YuvFormat::I420 => 0,
        YuvFormat::Nv12 => 1,
        YuvFormat::I420P10 => 2,
        YuvFormat::P010 => 3,
    }
}

#[cfg_attr(not(windows), allow(dead_code))] // see into_frame
fn format_of(code: u8) -> Option<YuvFormat> {
    Some(match code {
        0 => YuvFormat::I420,
        1 => YuvFormat::Nv12,
        2 => YuvFormat::I420P10,
        3 => YuvFormat::P010,
        _ => return None,
    })
}

impl WireVideoFrame {
    /// `frame`, shown by `key`.
    pub(crate) fn new(key: u64, frame: &VideoFrame) -> WireVideoFrame {
        let format = frame.format();
        let color = frame.color();
        WireVideoFrame {
            key,
            id: frame.id(),
            width: frame.width(),
            height: frame.height(),
            format: format_code(format),
            matrix: color.matrix,
            offset: color.offset,
            planes: (0..format.planes())
                .map(|p| {
                    let plane = frame.plane(p);
                    (plane.offset as u64, plane.stride as u64)
                })
                .collect(),
            data: frame.data().to_vec(),
        }
    }

    /// The frame, validated again ([`VideoFrame::new`]). Only the GPU
    /// process (Windows) decodes frames.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn into_frame(self) -> Result<VideoFrame, GfxError> {
        let format =
            format_of(self.format).ok_or_else(|| GfxError::Gpu("unknown video format".into()))?;
        let planes: Vec<YuvPlane> = self
            .planes
            .iter()
            .map(|&(offset, stride)| YuvPlane {
                offset: usize::try_from(offset).unwrap_or(usize::MAX),
                stride: usize::try_from(stride).unwrap_or(usize::MAX),
            })
            .collect();
        VideoFrame::new(
            self.id,
            (self.width, self.height),
            format,
            YuvToRgb {
                matrix: self.matrix,
                offset: self.offset,
            },
            &planes,
            self.data,
        )
    }
}

/// A presented WebGL image, read back by the browser (stage 1).
#[derive(Serialize, Deserialize)]
pub(crate) struct WireGlImage {
    /// The surface key (with `GL_SURFACE_BIT`).
    pub(crate) key: u64,
    /// Changes with every present.
    pub(crate) generation: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Premultiplied RGBA8, top row first.
    #[serde(with = "rustomium_base::bulk")]
    pub(crate) rgba: Vec<u8>,
}

impl std::fmt::Debug for WireGlImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireGlImage")
            .field("key", &self.key)
            .field("generation", &self.generation)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// The GPU process's message to the browser.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum FromGpu {
    /// The window of surface `id` (an `HWND` on Windows), to re-parent.
    SurfaceWindow {
        /// The surface.
        id: u64,
        /// The native window.
        window: u64,
    },
    /// The GPU process made a presentation target (after
    /// [`ToGpu::SurfaceAttached`]): what it renders with. Sent before the
    /// first frame, so a driver crash in that frame is held against the
    /// right backend by the crash guard.
    Device {
        /// As in [`FromGpu::Presented`].
        backend: Option<String>,
        /// As in [`FromGpu::Presented`].
        description: String,
    },
    /// Surface `id` could not be created or presented to.
    SurfaceFailed {
        /// The surface.
        id: u64,
        /// Why.
        error: String,
    },
    /// The display is about to show a new frame (sent while the browser
    /// asked with [`ToGpu::BeginFrames`]): the moment to draw the next
    /// frame of animations and videos.
    BeginFrame {
        /// The display's frame interval, in µs (measured).
        interval_us: u64,
    },
    /// Frame `seq` of surface `id` was presented.
    Presented {
        /// The surface.
        id: u64,
        /// [`GpuFrame::seq`].
        seq: u64,
        /// GPU frames presented by this process so far (all surfaces;
        /// zero on the CPU path).
        gpu_frames: u64,
        /// The backend of the GPU device (`dx12`, `vulkan`; `None` on the
        /// CPU path).
        backend: Option<String>,
        /// The presentation path (`GPU: <adapter> (...)`, `CPU (...)`).
        description: String,
        /// What the surface's frames changed and drew so far.
        damage: rustomium_gfx::DamageStats,
    },
}

impl FromGpu {
    /// Whether the message only names surfaces in `known` and its strings
    /// are of sane length (the browser checks everything a child sends).
    pub(crate) fn valid(&self, known: impl Fn(u64) -> bool) -> bool {
        match self {
            FromGpu::SurfaceWindow { id, window } => known(*id) && *window != 0,
            FromGpu::SurfaceFailed { id, error } => known(*id) && error.len() <= 4096,
            FromGpu::BeginFrame { .. } => true,
            FromGpu::Device {
                backend,
                description,
            } => backend.as_ref().is_none_or(|b| b.len() <= 32) && description.len() <= 1024,
            FromGpu::Presented {
                id,
                backend,
                description,
                ..
            } => {
                known(*id)
                    && backend.as_ref().is_none_or(|b| b.len() <= 32)
                    && description.len() <= 1024
            }
        }
    }
}

/// The name of a backend in [`FromGpu::Presented`].
pub(crate) fn backend_name(b: rustomium_gfx::wgpu::Backend) -> String {
    format!("{b:?}").to_ascii_lowercase()
}

/// The backend named by [`backend_name`].
pub(crate) fn backend_of(name: &str) -> Option<rustomium_gfx::wgpu::Backend> {
    use rustomium_gfx::wgpu::Backend;
    [
        Backend::Noop,
        Backend::Vulkan,
        Backend::Metal,
        Backend::Dx12,
        Backend::Gl,
        Backend::BrowserWebGpu,
    ]
    .into_iter()
    .find(|b| backend_name(*b) == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_frames_round_trip() {
        let (w, h) = (4u32, 2u32);
        let mut data = vec![0u8; 8 + 2 + 2];
        data[0] = 200;
        let frame = VideoFrame::new(
            7,
            (w, h),
            YuvFormat::I420,
            YuvToRgb::BT709_FULL,
            &[
                YuvPlane {
                    offset: 0,
                    stride: 4,
                },
                YuvPlane {
                    offset: 8,
                    stride: 2,
                },
                YuvPlane {
                    offset: 10,
                    stride: 2,
                },
            ],
            data,
        )
        .unwrap();
        let wire = WireVideoFrame::new(3, &frame);
        let bytes = rustomium_ipc::wire::encode(&wire).unwrap();
        let back: WireVideoFrame = rustomium_ipc::wire::decode(&bytes).unwrap();
        assert_eq!(back.key, 3);
        let f = back.into_frame().unwrap();
        assert_eq!((f.id(), f.width(), f.height()), (7, 4, 2));
        assert_eq!(f.data(), frame.data());
        assert_eq!(f.plane(1), frame.plane(1));
        // A frame whose planes do not fit is refused.
        let mut bad = WireVideoFrame::new(3, &frame);
        bad.planes[2].0 = 1 << 40;
        assert!(bad.into_frame().is_err());
        let mut bad = WireVideoFrame::new(3, &frame);
        bad.format = 9;
        assert!(bad.into_frame().is_err());
    }

    #[test]
    fn replies_are_checked() {
        let known = |id| id == 1;
        assert!(FromGpu::SurfaceWindow { id: 1, window: 5 }.valid(known));
        assert!(!FromGpu::SurfaceWindow { id: 2, window: 5 }.valid(known));
        assert!(!FromGpu::SurfaceWindow { id: 1, window: 0 }.valid(known));
        let presented = |backend: Option<&str>| FromGpu::Presented {
            id: 1,
            seq: 1,
            gpu_frames: 1,
            backend: backend.map(str::to_owned),
            description: "GPU".into(),
            damage: Default::default(),
        };
        assert!(presented(Some("dx12")).valid(known));
        assert!(!presented(Some(&"x".repeat(100))).valid(known));
        assert_eq!(
            backend_of(&backend_name(rustomium_gfx::wgpu::Backend::Dx12)),
            Some(rustomium_gfx::wgpu::Backend::Dx12)
        );
        assert_eq!(backend_of("opengl"), None);
    }
}
