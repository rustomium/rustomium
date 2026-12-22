//! `Video` display items (docs/design-media.md §5.3): validation across
//! processes, the CPU path (frames converted and drawn as images) and the
//! GPU path (frames converted in a shader and shown through Vello's image
//! overrides; skipped without a GPU adapter).

use std::collections::HashMap;
use std::sync::Arc;

use rustomium_gfx::transfer::{ListDecoder, ListEncoder, MAX_VIDEO_SIDE};
use rustomium_gfx::{
    Color, CpuRenderer, DisplayItem, DisplayList, ImageSmoothing, Rect, RgbaImage, VideoFrame,
    YuvFormat, YuvPlane, YuvToRgb,
};

#[cfg(feature = "gpu")]
mod support;

const PLAYER: u64 = 7;
const BACKGROUND: Color = Color::WHITE;

/// A frame whose samples `f(x, y)` gives as (Y, U, V); chroma is taken at
/// the top-left pixel of each 2×2 block. Full-range BT.709, so gray
/// (v, 128, 128) is RGB (v, v, v).
fn frame(
    id: u64,
    (w, h): (u32, u32),
    format: YuvFormat,
    f: impl Fn(u32, u32) -> [u16; 3],
) -> Arc<VideoFrame> {
    let wide = format.is_wide();
    let mut data = Vec::new();
    let mut planes = Vec::new();
    let put = |data: &mut Vec<u8>, v: u16| {
        if wide {
            let v = if format == YuvFormat::P010 { v << 6 } else { v };
            data.extend_from_slice(&v.to_le_bytes());
        } else {
            data.push(v as u8);
        }
    };
    for p in 0..format.planes() {
        let (texels, rows) = format.plane_texels(p, w, h);
        let stride = texels as usize * format.texel_bytes(p) + 8;
        planes.push(YuvPlane {
            offset: data.len(),
            stride,
        });
        for r in 0..rows {
            let start = data.len();
            for t in 0..texels {
                let [y, u, v] = if p == 0 { f(t, r) } else { f(t * 2, r * 2) };
                let k = if wide { 4 } else { 1 };
                match (p, format.is_interleaved()) {
                    (0, _) => put(&mut data, y * k),
                    (_, true) => {
                        put(&mut data, u * k);
                        put(&mut data, v * k);
                    }
                    (1, false) => put(&mut data, u * k),
                    _ => put(&mut data, v * k),
                }
            }
            data.resize(start + stride, 0xcc);
        }
    }
    let full = YuvToRgb {
        matrix: YuvToRgb::BT709_FULL.matrix,
        offset: [
            0.0,
            YuvToRgb::BT709_FULL.offset[1],
            YuvToRgb::BT709_FULL.offset[2],
        ],
    };
    Arc::new(VideoFrame::new(id, (w, h), format, full, &planes, data).expect("valid frame"))
}

fn gray(id: u64, size: (u32, u32), v: u16) -> Arc<VideoFrame> {
    frame(id, size, YuvFormat::I420, move |_, _| [v, 128, 128])
}

/// Left half gray 40, right half gray 220.
fn halves(id: u64, (w, h): (u32, u32), format: YuvFormat) -> Arc<VideoFrame> {
    frame(id, (w, h), format, move |x, _| {
        if x < w / 2 {
            [40, 128, 128]
        } else {
            [220, 128, 128]
        }
    })
}

fn video_list(dest: Rect, src: Rect, natural: (u32, u32)) -> DisplayList {
    let mut list = DisplayList::new();
    list.video(PLAYER, dest, src, natural, ImageSmoothing::Pixelated);
    list
}

fn frames(f: Arc<VideoFrame>) -> HashMap<u64, Arc<VideoFrame>> {
    HashMap::from([(PLAYER, f)])
}

fn near(a: [u8; 4], b: [u8; 4]) -> bool {
    a.iter().zip(&b).all(|(x, y)| x.abs_diff(*y) <= 3)
}

#[test]
fn video_items_cross_only_for_allowed_players() {
    let list = video_list(
        Rect::new(0.0, 0.0, 100.0, 50.0),
        Rect::new(0.0, 0.0, 640.0, 360.0),
        (640, 360),
    );
    let mut enc = ListEncoder::new();
    // A player the browser did not create for this connection.
    let mut dec = ListDecoder::new();
    let err = dec.decode(enc.encode(&list)).unwrap_err();
    assert!(err.to_string().contains("unknown video player"), "{err}");
    let mut enc = ListEncoder::new();
    let mut dec = ListDecoder::new();
    dec.allow_player(PLAYER + 1);
    assert!(dec.decode(enc.encode(&list)).is_err());
    // Allowed: the item round-trips unchanged.
    let mut enc = ListEncoder::new();
    let mut dec = ListDecoder::new();
    dec.allow_player(PLAYER);
    let wire = enc.encode(&list);
    let bytes = postcard::to_allocvec(&wire).unwrap();
    let decoded = dec.decode(postcard::from_bytes(&bytes).unwrap()).unwrap();
    assert_eq!(decoded.items(), list.items());
    assert_eq!(decoded.video_players(), vec![PLAYER]);
    // Sizes outside what decoders produce are refused.
    for natural in [(0, 10), (10, 0), (MAX_VIDEO_SIDE + 1, 10)] {
        let bad = video_list(
            Rect::new(0.0, 0.0, 1.0, 1.0),
            Rect::new(0.0, 0.0, 1.0, 1.0),
            natural,
        );
        let mut enc = ListEncoder::new();
        let mut dec = ListDecoder::new();
        dec.allow_player(PLAYER);
        let err = dec.decode(enc.encode(&bad)).unwrap_err();
        assert!(
            err.to_string().contains("bad video size"),
            "{natural:?}: {err}"
        );
    }
}

#[test]
fn nested_video_players_are_found_once() {
    let mut inner = DisplayList::new();
    let r = Rect::new(0.0, 0.0, 1.0, 1.0);
    inner.video(3, r, r, (2, 2), ImageSmoothing::Smooth);
    inner.video(4, r, r, (2, 2), ImageSmoothing::Smooth);
    let inner = Arc::new(inner);
    let mut list = DisplayList::new();
    list.video(4, r, r, (2, 2), ImageSmoothing::Smooth);
    list.push_list(inner.clone());
    assert_eq!(list.video_players(), vec![4, 3]);
    let mut same = DisplayList::new();
    same.video(4, r, r, (2, 2), ImageSmoothing::Smooth);
    same.push_list(inner);
    assert!(list.same_as(&same));
    same.fill_rect(r, Color::BLACK);
    assert!(!list.same_as(&same));
}

fn cpu(list: &DisplayList, videos: &HashMap<u64, Arc<VideoFrame>>) -> RgbaImage {
    CpuRenderer::new().render_with_videos(list, 120, 80, 1.0, BACKGROUND, videos)
}

/// The CPU path converts the frame and maps `src` (in natural-size space)
/// onto `dest`, clipped to `dest`; 8- and 10-bit layouts alike.
#[test]
fn cpu_path_draws_the_frame_mapped_src_to_dest() {
    for format in [
        YuvFormat::I420,
        YuvFormat::Nv12,
        YuvFormat::I420P10,
        YuvFormat::P010,
    ] {
        let f = halves(1, (32, 16), format);
        // `object-fit: fill`: the whole frame into 20..100 × 20..60.
        let dest = Rect::new(20.0, 20.0, 100.0, 60.0);
        let image = cpu(
            &video_list(dest, Rect::new(0.0, 0.0, 32.0, 16.0), (32, 16)),
            &frames(f.clone()),
        );
        assert!(
            near(image.pixel(30, 40), [40, 40, 40, 255]),
            "{format:?} {:?}",
            image.pixel(30, 40)
        );
        assert!(
            near(image.pixel(90, 40), [220, 220, 220, 255]),
            "{format:?}"
        );
        assert_eq!(image.pixel(10, 40), [255, 255, 255, 255], "outside dest");
        assert_eq!(image.pixel(60, 70), [255, 255, 255, 255], "outside dest");
        // `object-fit: cover`-like: only the right half of the frame (the
        // renderer laid out at a natural size twice the frame's), and
        // nothing of the left half spills out of `dest`.
        let image = cpu(
            &video_list(dest, Rect::new(32.0, 0.0, 64.0, 32.0), (64, 32)),
            &frames(f),
        );
        for x in [21, 60, 99] {
            assert!(
                near(image.pixel(x, 40), [220, 220, 220, 255]),
                "{format:?} x={x}"
            );
        }
        assert_eq!(image.pixel(18, 40), [255, 255, 255, 255]);
    }
}

/// Keys without a frame draw their `VideoFrames::image` instead (WebGL
/// surfaces read back for CPU screenshots), premultiplied, with every
/// SIMD level of the CPU renderer.
#[test]
fn cpu_path_draws_images_of_keys_without_frames() {
    // Opaque green over translucent red (premultiplied: half of 255).
    let mut data = Vec::new();
    for y in 0..8 {
        for _ in 0..8 {
            data.extend_from_slice(if y < 4 {
                &[0, 255, 0, 255]
            } else {
                &[128, 0, 0, 128]
            });
        }
    }
    let image = rustomium_gfx::Image::from_premultiplied_rgba(RgbaImage {
        width: 8,
        height: 8,
        data,
    });
    let images = HashMap::from([(PLAYER, image)]);
    let dest = Rect::new(20.0, 20.0, 100.0, 60.0);
    let list = video_list(dest, Rect::new(0.0, 0.0, 8.0, 8.0), (8, 8));
    for mut renderer in [CpuRenderer::new(), CpuRenderer::deterministic()] {
        let out = renderer.render_with_videos(&list, 120, 80, 1.0, BACKGROUND, &images);
        assert!(
            near(out.pixel(60, 25), [0, 255, 0, 255]),
            "{:?}",
            out.pixel(60, 25)
        );
        assert!(
            near(out.pixel(60, 55), [255, 127, 127, 255]),
            "{:?}",
            out.pixel(60, 55)
        );
        assert_eq!(out.pixel(10, 40), [255, 255, 255, 255], "outside dest");
    }
}

/// The item lives in the normal stack: transforms and opacity apply, and
/// a player without a frame draws nothing.
#[test]
fn cpu_path_honors_the_stack_and_missing_frames() {
    let mut list = DisplayList::new();
    list.push_transform(rustomium_gfx::Affine::translate(50.0, 0.0));
    list.push_opacity(0.5);
    list.video(
        PLAYER,
        Rect::new(0.0, 0.0, 40.0, 40.0),
        Rect::new(0.0, 0.0, 16.0, 16.0),
        (16, 16),
        ImageSmoothing::Smooth,
    );
    list.pop();
    list.pop();
    let image = cpu(&list, &frames(gray(1, (16, 16), 0)));
    assert!(
        near(image.pixel(70, 20), [128, 128, 128, 255]),
        "{:?}",
        image.pixel(70, 20)
    );
    assert_eq!(image.pixel(20, 20), [255, 255, 255, 255]);
    let image = cpu(&list, &HashMap::new());
    assert_eq!(image.pixel(70, 20), [255, 255, 255, 255]);
    // A paused video: the same frame drawn again.
    let mut r = CpuRenderer::new();
    let videos = frames(gray(5, (16, 16), 0));
    for _ in 0..3 {
        let image = r.render_with_videos(&list, 120, 80, 1.0, BACKGROUND, &videos);
        assert!(near(image.pixel(70, 20), [128, 128, 128, 255]));
    }
}

#[test]
fn video_frames_ignore_their_padding() {
    // The padding bytes (0xcc) must not show at the right edge.
    let f = gray(1, (7, 5), 90);
    let rgba = f.to_rgba(1);
    assert_eq!((rgba.width, rgba.height), (7, 5));
    assert!(
        rgba.data
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| near(*p, [90, 90, 90, 255]))
    );
    let _ = DisplayItem::Pop;
}

#[cfg(feature = "gpu")]
mod gpu {
    use super::*;
    use rustomium_gfx::{TextureRenderer, wgpu};

    fn device() -> Option<(super::support::GpuLock, wgpu::Device, wgpu::Queue)> {
        let lock = super::support::gpu_lock();
        let backends = wgpu::Backends::from_env().unwrap_or_default();
        let mut backend_options = wgpu::BackendOptions::from_env_or_default();
        backend_options.dx12.shader_compiler = rustomium_gfx::dx12_shader_compiler(backends);
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            display: None,
            backends,
            flags: wgpu::InstanceFlags::from_build_config().with_env(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            backend_options,
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::default(),
            force_fallback_adapter: false,
            compatible_surface: None,
            apply_limit_buckets: false,
        }))
        .ok()
        .filter(super::support::runs_vello)?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
        Some((lock, device, queue))
    }

    /// 64 × 64 so that rows are 256 bytes (the copy alignment).
    const SIDE: u32 = 64;

    struct Target {
        device: wgpu::Device,
        queue: wgpu::Queue,
        renderer: TextureRenderer,
        texture: wgpu::Texture,
        /// Last: dropped after the device.
        _gpu: super::support::GpuLock,
    }

    impl Target {
        fn new() -> Option<Target> {
            let (gpu, device, queue) = device()?;
            let renderer = TextureRenderer::new(&device).expect("renderer");
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: SIDE,
                    height: SIDE,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            Some(Target {
                device,
                queue,
                renderer,
                texture,
                _gpu: gpu,
            })
        }

        fn render(
            &mut self,
            list: &DisplayList,
            videos: &HashMap<u64, Arc<VideoFrame>>,
        ) -> RgbaImage {
            self.renderer
                .render_with_videos(
                    &self.device,
                    &self.queue,
                    list,
                    1.0,
                    BACKGROUND,
                    &self.texture,
                    videos,
                )
                .expect("render");
            self.read()
        }

        fn read(&self) -> RgbaImage {
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: u64::from(SIDE * SIDE * 4),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            encoder.copy_texture_to_buffer(
                self.texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(SIDE * 4),
                        rows_per_image: Some(SIDE),
                    },
                },
                wgpu::Extent3d {
                    width: SIDE,
                    height: SIDE,
                    depth_or_array_layers: 1,
                },
            );
            self.queue.submit([encoder.finish()]);
            buffer.map_async(wgpu::MapMode::Read, .., |r| r.expect("map"));
            self.device
                .poll(wgpu::PollType::wait_indefinitely())
                .expect("poll");
            let data = buffer.get_mapped_range(..).expect("mapped").to_vec();
            RgbaImage {
                width: SIDE,
                height: SIDE,
                data,
            }
        }
    }

    macro_rules! target {
        () => {
            match Target::new() {
                Some(t) => t,
                None => {
                    eprintln!("no GPU adapter: skipped");
                    return;
                }
            }
        };
    }

    /// The shader converts every layout like the CPU does, and the frame
    /// lands where `src`/`dest` say.
    #[test]
    fn gpu_path_converts_and_places_frames() {
        let mut t = target!();
        let dest = Rect::new(8.0, 8.0, 56.0, 40.0);
        for format in [
            YuvFormat::I420,
            YuvFormat::Nv12,
            YuvFormat::I420P10,
            YuvFormat::P010,
        ] {
            let f = halves(1, (32, 16), format);
            let image = t.render(
                &video_list(dest, Rect::new(0.0, 0.0, 32.0, 16.0), (32, 16)),
                &frames(f.clone()),
            );
            assert!(
                near(image.pixel(12, 24), [40, 40, 40, 255]),
                "{format:?} {:?}",
                image.pixel(12, 24)
            );
            assert!(
                near(image.pixel(52, 24), [220, 220, 220, 255]),
                "{format:?}"
            );
            assert_eq!(image.pixel(4, 24), [255, 255, 255, 255]);
            assert_eq!(image.pixel(30, 50), [255, 255, 255, 255]);
            // Only the right half, clipped to `dest`.
            let image = t.render(
                &video_list(dest, Rect::new(16.0, 0.0, 32.0, 16.0), (32, 16)),
                &frames(f),
            );
            assert!(
                near(image.pixel(10, 24), [220, 220, 220, 255]),
                "{format:?}"
            );
            assert_eq!(image.pixel(6, 24), [255, 255, 255, 255]);
        }
        // A colour: the GPU and the CPU agree.
        let red = frame(9, (16, 16), YuvFormat::Nv12, |_, _| [81, 90, 240]);
        let list = video_list(
            Rect::new(0.0, 0.0, 64.0, 64.0),
            Rect::new(0.0, 0.0, 16.0, 16.0),
            (16, 16),
        );
        let gpu = t.render(&list, &frames(red.clone())).pixel(32, 32);
        let cpu = red.to_rgba(1).pixel(8, 8);
        assert!(
            near(gpu, cpu) && gpu[0] > 200 && gpu[1] < 60,
            "{gpu:?} vs {cpu:?}"
        );
    }

    /// A new frame of the same size reuses the encoded scene; anything
    /// else encodes it again. Items appearing, disappearing, resizing and
    /// players going away never draw a placeholder without its override.
    #[test]
    fn scenes_are_reused_and_placeholders_never_dangle() {
        let mut t = target!();
        let list = || {
            video_list(
                Rect::new(0.0, 0.0, 32.0, 32.0),
                Rect::new(0.0, 0.0, 16.0, 16.0),
                (16, 16),
            )
        };
        let px = |image: &RgbaImage| image.pixel(16, 16);
        assert!(near(
            px(&t.render(&list(), &frames(gray(1, (16, 16), 30)))),
            [30, 30, 30, 255]
        ));
        let encoded = t.renderer.scenes_encoded();
        // New frames: the same scene, new pixels.
        for (id, v) in [(2, 90), (3, 150), (3, 150), (4, 210)] {
            let image = t.render(&list(), &frames(gray(id, (16, 16), v)));
            assert!(
                near(px(&image), [v as u8, v as u8, v as u8, 255]),
                "frame {id}"
            );
        }
        assert_eq!(t.renderer.scenes_encoded(), encoded, "only frames changed");
        // A new frame size: a new placeholder, a new scene.
        let image = t.render(&list(), &frames(gray(5, (24, 24), 60)));
        assert!(near(px(&image), [60, 60, 60, 255]));
        assert_eq!(t.renderer.scenes_encoded(), encoded + 1);
        // The player is gone: nothing drawn.
        let image = t.render(&list(), &HashMap::new());
        assert_eq!(px(&image), [255, 255, 255, 255]);
        // The item disappears for long enough that the player's override
        // is dropped, then comes back.
        for _ in 0..130 {
            t.render(&DisplayList::new(), &frames(gray(6, (16, 16), 60)));
        }
        let image = t.render(&list(), &frames(gray(6, (16, 16), 100)));
        assert!(near(px(&image), [100, 100, 100, 255]));
        // Back and forth between two sizes and players, every render.
        for i in 0..20u64 {
            let size = if i % 3 == 0 { (16, 16) } else { (20, 12) };
            let videos = if i % 5 == 4 {
                HashMap::new()
            } else {
                frames(gray(100 + i, size, 120))
            };
            let l = if i % 4 == 3 {
                DisplayList::new()
            } else {
                list()
            };
            t.render(&l, &videos);
        }
    }

    /// Per-frame cost of a playing 1080p video over a busy page, scene
    /// reused vs. encoded again (run in release: `cargo test --release -p
    /// rustomium-gfx --test video -- --ignored --nocapture`).
    #[test]
    #[ignore = "measurement"]
    fn video_frame_cost() {
        use std::time::Instant;
        // The lock first: dropped after the device.
        let Some((_gpu, device, queue)) = device() else {
            eprintln!("no GPU adapter: skipped");
            return;
        };
        let mut renderer = TextureRenderer::new(&device).unwrap();
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 1920,
                height: 1080,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        });
        // A page: 4000 small boxes, 400 rounded cards with borders, a
        // clipped scroller, and the video.
        let page = |extra: bool| {
            let mut page = DisplayList::new();
            for i in 0..4000 {
                let (x, y) = ((i % 80) as f32 * 24.0, (i / 80) as f32 * 20.0);
                page.fill_rect(
                    Rect::new(x, y, x + 20.0, y + 14.0),
                    Color::rgba(0, 0, (i % 255) as u8, 255),
                );
            }
            for i in 0..400 {
                let (x, y) = ((i % 20) as f32 * 96.0, (i / 20) as f32 * 54.0);
                page.fill_rounded_rect(
                    Rect::new(x, y, x + 90.0, y + 50.0),
                    6.0,
                    Color::rgba(200, 200, 200, 128),
                );
            }
            page.push_clip(rustomium_gfx::Shape::Rect(Rect::new(
                160.0, 90.0, 1760.0, 990.0,
            )));
            page.video(
                PLAYER,
                Rect::new(160.0, 90.0, 1760.0, 990.0),
                Rect::new(0.0, 0.0, 1920.0, 1080.0),
                (1920, 1080),
                ImageSmoothing::Smooth,
            );
            page.pop();
            if extra {
                page.fill_rect(Rect::new(0.0, 0.0, 1.0, 1.0), Color::BLACK);
            }
            let mut list = DisplayList::new();
            list.push_list(Arc::new(page));
            list
        };
        let (a, b) = (page(false), page(true));
        let frames_of = |n: u64| {
            frames(frame(n, (1920, 1080), YuvFormat::Nv12, move |x, y| {
                [((x + y + n as u32) % 220 + 16) as u16, 128, 128]
            }))
        };
        let pregenerated: Vec<_> = (0..62).map(frames_of).collect();
        let mut run = |label: &str, lists: [&DisplayList; 2]| {
            for (i, f) in pregenerated.iter().take(2).enumerate() {
                renderer
                    .render_with_videos(&device, &queue, lists[i % 2], 1.0, BACKGROUND, &target, f)
                    .unwrap();
            }
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            let before = renderer.scenes_encoded();
            let start = Instant::now();
            for (i, f) in pregenerated.iter().enumerate().skip(2) {
                renderer
                    .render_with_videos(&device, &queue, lists[i % 2], 1.0, BACKGROUND, &target, f)
                    .unwrap();
                device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            }
            let ms = start.elapsed().as_secs_f64() * 1000.0 / 60.0;
            eprintln!(
                "{label}: {ms:.2} ms/frame, {} scenes encoded in 60 frames",
                renderer.scenes_encoded() - before
            );
        };
        run("1080p NV12 frame per render, scene reused", [&a, &a]);
        run(
            "1080p NV12 frame per render, scene encoded every frame",
            [&a, &b],
        );
        // The encode alone (the `Nothing` backend counts only).
        let start = Instant::now();
        for _ in 0..60 {
            std::hint::black_box(rustomium_gfx::scene_stats(&a, 1.0, (1920, 1080)));
        }
        eprintln!(
            "display list walk (scene_stats): {:.2} ms",
            start.elapsed().as_secs_f64() * 1000.0 / 60.0
        );
        // CPU conversion of one 1080p frame (the CPU path).
        let f = pregenerated[3][&PLAYER].clone();
        let start = Instant::now();
        for _ in 0..20 {
            std::hint::black_box(f.to_rgba(1));
        }
        eprintln!(
            "CPU YUV->RGBA 1080p: {:.2} ms/frame",
            start.elapsed().as_secs_f64() * 1000.0 / 20.0
        );
    }

    /// More large frames than the atlas takes: the extra ones are shrunk
    /// on the CPU and still drawn, without a panic.
    #[test]
    fn atlas_overflow_degrades() {
        let mut t = target!();
        if t.device.limits().max_texture_dimension_2d < 4096 {
            eprintln!("small texture limit: skipped");
            return;
        }
        let mut list = DisplayList::new();
        let mut videos = HashMap::new();
        for i in 0..4u64 {
            let v = 40 + 50 * i as u16;
            videos.insert(i + 1, gray(i + 1, (4096, 4096), v));
            let x = 16.0 * i as f32;
            list.video(
                i + 1,
                Rect::new(x, 0.0, x + 16.0, 16.0),
                Rect::new(0.0, 0.0, 4096.0, 4096.0),
                (4096, 4096),
                ImageSmoothing::Smooth,
            );
        }
        let image = t.render(&list, &videos);
        for i in 0..4u32 {
            let v = (40 + 50 * i) as u8;
            assert!(
                near(image.pixel(16 * i + 8, 8), [v, v, v, 255]),
                "video {i}: {:?}",
                image.pixel(16 * i + 8, 8)
            );
        }
        // Again with new frames (the degraded ones are converted again).
        for (k, f) in videos.iter_mut() {
            *f = gray(*k + 10, (4096, 4096), 200);
        }
        let image = t.render(&list, &videos);
        for i in 0..4u32 {
            assert!(
                near(image.pixel(16 * i + 8, 8), [200, 200, 200, 255]),
                "video {i}"
            );
        }
    }
}

/// The allow-list survives a decoder starting over (a `Reset` frame) and
/// sees players allowed after the decoder was made.
#[test]
fn shared_player_lists_outlive_decoders() {
    use rustomium_gfx::transfer::VideoPlayers;
    let players = VideoPlayers::default();
    let list = video_list(
        Rect::new(0.0, 0.0, 1.0, 1.0),
        Rect::new(0.0, 0.0, 1.0, 1.0),
        (2, 2),
    );
    let mut dec = ListDecoder::with_players(players.clone());
    assert!(dec.decode(ListEncoder::new().encode(&list)).is_err());
    players.allow(PLAYER);
    let mut dec = ListDecoder::with_players(players.clone());
    assert!(dec.decode(ListEncoder::new().encode(&list)).is_ok());
    assert!(players.contains(PLAYER) && !players.contains(PLAYER + 1));
}
