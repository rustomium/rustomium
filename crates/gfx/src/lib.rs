//! GPU device, surface management and 2D rasterization.
//!
//! - [`DisplayList`] is the scene description emitted by the paint crate and
//!   the browser UI: fills/strokes of rects, rounded rects and paths, borders,
//!   linear/radial/sweep gradients (optionally repeating), box shadows,
//!   glyph runs, images (scaled or tiled), video frames ([`video`]),
//!   clips, alpha masks, transforms and opacity groups. It uses plain-data types ([`geom`]) that
//!   do not leak the rasterizer's API.
//! - `WindowRenderer` (feature `window`) presents to windows: Vello on a
//!   hardware `wgpu` adapter, else the CPU renderer blitted with
//!   `softbuffer` (a software adapter such as WARP only on request);
//!   [`TextureRenderer`] renders into textures of a device the embedder
//!   owns (feature `gpu`, default).
//! - [`CpuRenderer`] rasterizes with Vello CPU for headless screenshots,
//!   tests and CI machines without a GPU.
//!
//! [`transfer`] moves display lists between processes (fonts and images
//! by content hash, each crossing once per connection).
//!
//! Both renderers go through one shared encoder, so a display list produces
//! the same picture on either path.
//!
//! No `unsafe` is needed: surfaces are created from safe raw-window-handle
//! owners (e.g. `Arc<winit::window::Window>`).

#![forbid(unsafe_code)]

pub mod canvas;
pub mod canvas_filter;
mod cpu;
pub mod damage;
mod display_list;
#[cfg(feature = "gpu")]
mod dx12;
mod encode;
pub mod geom;
#[cfg(feature = "gpu")]
mod gpu;
#[cfg(feature = "gpu")]
mod gpu_video;
#[cfg(feature = "gpu")]
mod gpu_webgl;
mod image;
mod path;
pub mod scroll;
pub mod scrollbar;
pub mod sticky;
pub mod transfer;
pub mod video;
#[cfg(feature = "window")]
mod window;

pub use cpu::CpuRenderer;
pub use damage::{Damage, DamageRect, DamageStats, DamageTracker};
pub use display_list::{
    BlendMode, Border, BoxShadow, Brush, DisplayItem, DisplayList, FillRule, Glyph, GlyphRun,
    Gradient, GradientKind, GradientStop, ImageSmoothing, LineCap, LineJoin, Shape, StrokeStyle,
};
#[cfg(feature = "gpu")]
pub use dx12::{default_backends, dx12_fxc_fallback, dx12_shader_compiler};
pub use encode::{Difference, clone_items_showing_in, difference, items_showing_in};
pub use encode::{SceneStats, scene_stats};
pub use encode::{ScrollerPort, scroller_chain_at, scroller_ports};
pub use geom::{Affine, Color, CornerRadii, Insets, Point, Rect, Size, Vec2};
#[cfg(feature = "gpu")]
pub use gpu::TextureRenderer;
pub use image::{Image, ImageDiff, RgbaImage};
pub use path::{Path, PathEl};
pub use scroll::{
    CompositorScrollers, KeyScroll, MainThreadReasons, Overscroll, ScrollNode, ScrollerGroup,
    ScrollerOffsets, WheelOutcome,
};
pub use scrollbar::{ScrollbarStyle, ScrollbarWidth};
pub use sticky::StickyConstraint;
#[cfg(feature = "gpu")]
pub use video::GlSurface;
pub use video::{GL_SURFACE_BIT, NoVideo, VideoFrame, VideoFrames, YuvFormat, YuvPlane, YuvToRgb};
/// The `wgpu` version this crate renders with (hosts that pass their own
/// devices and textures to [`TextureRenderer`] must use the same one).
#[cfg(feature = "gpu")]
pub use wgpu;
#[cfg(feature = "window")]
pub use window::{
    CRASH_GUARD_RETRY_SECS, CRASH_GUARD_STARTS, ProcessCrashGuard, RenderPath, SharedDevice,
    WindowHandle, WindowRenderer, WindowSurface, reset_crash_guard,
};

/// Errors reported by this crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GfxError {
    /// GPU initialization or rendering failed.
    Gpu(String),
    /// PNG encoding or decoding failed.
    Png(String),
    /// File I/O failed.
    Io(String),
}

impl std::fmt::Display for GfxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GfxError::Gpu(e) => write!(f, "GPU error: {e}"),
            GfxError::Png(e) => write!(f, "PNG error: {e}"),
            GfxError::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for GfxError {}
