//! Media design spike (docs/design-media.md §5.3, §15): can a video frame
//! that lives in a `wgpu` texture be shown through an image of an encoded
//! Vello scene, frame after frame, without encoding the scene again?
//!
//! `vello::Renderer::override_image` substitutes a texture for an image
//! (matched by the image blob's id): each render copies the texture into
//! the image's slot of Vello's image atlas while the image is marked dirty
//! (`mark_override_image_dirty`). These tests pin down the behaviour the
//! video compositor will rely on. They need a GPU adapter (a software one
//! will do) and are skipped without one.

#![cfg(feature = "gpu")]

use std::time::Instant;

use rustomium_gfx::wgpu;
use vello::kurbo::Affine;
use vello::peniko::{Blob, ImageAlphaType, ImageBrush, ImageData, ImageFormat};
use vello::{AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene};

mod support;

fn device() -> Option<(support::GpuLock, wgpu::Device, wgpu::Queue)> {
    let lock = support::gpu_lock();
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
    .filter(support::runs_vello)?;
    eprintln!("adapter: {:?}", adapter.get_info().name);
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
    Some((lock, device, queue))
}

fn renderer(device: &wgpu::Device) -> Renderer {
    Renderer::new(
        device,
        RendererOptions {
            use_cpu: false,
            antialiasing_support: AaSupport::area_only(),
            num_init_threads: None,
            pipeline_cache: None,
        },
    )
    .expect("vello renderer")
}

fn texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage,
        view_formats: &[],
    })
}

/// Fills `texture` with one colour (stands in for the YUV→RGBA pass).
fn fill(queue: &wgpu::Queue, texture: &wgpu::Texture, rgba: [u8; 4]) {
    let (w, h) = (texture.width(), texture.height());
    let data: Vec<u8> = rgba
        .iter()
        .copied()
        .cycle()
        .take((w * h * 4) as usize)
        .collect();
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(w * 4),
            rows_per_image: Some(h),
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
}

fn pixel(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    x: u32,
    y: u32,
) -> [u8; 4] {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 256,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256),
                rows_per_image: Some(1),
            },
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([encoder.finish()]);
    buffer.map_async(wgpu::MapMode::Read, .., |r| r.expect("map"));
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    let data = buffer.get_mapped_range(..).expect("mapped");
    [data[0], data[1], data[2], data[3]]
}

/// A placeholder image of the frame size with a unique, empty blob: what a
/// `Video` display item would encode. Vello never reads its pixels while
/// an override is registered.
fn placeholder(width: u32, height: u32) -> ImageData {
    ImageData {
        data: Blob::new(std::sync::Arc::new([0u8; 0])),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::Alpha,
        width,
        height,
    }
}

fn override_with(renderer: &mut Renderer, image: &ImageData, frame: &wgpu::Texture) {
    renderer.override_image(
        image,
        Some(wgpu::TexelCopyTextureInfoBase {
            texture: frame.clone(),
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        }),
    );
}

fn render(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    renderer: &mut Renderer,
    scene: &Scene,
    target: &wgpu::Texture,
) {
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());
    renderer
        .render_to_texture(
            device,
            queue,
            scene,
            &view,
            &RenderParams {
                base_color: vello::peniko::Color::WHITE,
                width: target.width(),
                height: target.height(),
                antialiasing_method: AaConfig::Area,
            },
        )
        .expect("render");
}

const FRAME_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::COPY_SRC.union(wgpu::TextureUsages::COPY_DST);
const TARGET_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::STORAGE_BINDING.union(wgpu::TextureUsages::COPY_SRC);

/// One scene, encoded once; three frames swapped in through the override.
/// A new frame shows only after `mark_override_image_dirty`.
#[test]
fn frames_swap_without_reencoding_the_scene() {
    // The lock first: dropped after the device.
    let Some((_gpu, device, queue)) = device() else {
        eprintln!("no GPU adapter: skipped");
        return;
    };
    let mut renderer = renderer(&device);
    let (w, h) = (640, 360);
    let frame = texture(&device, w, h, FRAME_USAGE);
    let target = texture(&device, 800, 600, TARGET_USAGE);
    let image = placeholder(w, h);
    override_with(&mut renderer, &image, &frame);
    let mut scene = Scene::new();
    scene.draw_image(
        &ImageBrush::new(image.clone()),
        Affine::translate((80.0, 120.0)),
    );

    fill(&queue, &frame, [255, 0, 0, 255]);
    render(&device, &queue, &mut renderer, &scene, &target);
    assert_eq!(pixel(&device, &queue, &target, 400, 300), [255, 0, 0, 255]);
    // Outside the video rectangle: the page.
    assert_eq!(
        pixel(&device, &queue, &target, 10, 10),
        [255, 255, 255, 255]
    );

    // A new frame without marking the image dirty: the atlas keeps the old one.
    fill(&queue, &frame, [0, 255, 0, 255]);
    render(&device, &queue, &mut renderer, &scene, &target);
    assert_eq!(
        pixel(&device, &queue, &target, 400, 300),
        [255, 0, 0, 255],
        "the atlas copy is cached until the image is marked dirty"
    );
    renderer.mark_override_image_dirty(&image);
    render(&device, &queue, &mut renderer, &scene, &target);
    assert_eq!(pixel(&device, &queue, &target, 400, 300), [0, 255, 0, 255]);

    // A different texture for the same image (a decoder that alternates
    // between textures): `override_image` replaces it and marks it dirty.
    let other = texture(&device, w, h, FRAME_USAGE);
    fill(&queue, &other, [0, 0, 255, 255]);
    override_with(&mut renderer, &image, &other);
    render(&device, &queue, &mut renderer, &scene, &target);
    assert_eq!(pixel(&device, &queue, &target, 400, 300), [0, 0, 255, 255]);
}

/// A 4K frame (3840×2160) scaled into a 1080p target, next to two more 4K
/// images: Vello's single image atlas grows from 1024² up to 8192², so a
/// few 4K images fit; what does not fit is silently not drawn. Prints the
/// per-frame cost of swapping a 4K frame.
#[test]
fn uhd_frames_fit_the_atlas() {
    // The lock first: dropped after the device.
    let Some((_gpu, device, queue)) = device() else {
        eprintln!("no GPU adapter: skipped");
        return;
    };
    if device.limits().max_texture_dimension_2d < 8192 {
        eprintln!("adapter limits textures below 8192: skipped");
        return;
    }
    let mut renderer = renderer(&device);
    let (w, h) = (3840, 2160);
    let target = texture(&device, 1920, 1080, TARGET_USAGE);
    let images: Vec<(ImageData, wgpu::Texture)> =
        [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]]
            .into_iter()
            .map(|c| {
                let t = texture(&device, w, h, FRAME_USAGE);
                fill(&queue, &t, c);
                let image = placeholder(w, h);
                override_with(&mut renderer, &image, &t);
                (image, t)
            })
            .collect();
    let mut scene = Scene::new();
    // Three side-by-side thirds of the target, each a 4K image scaled down.
    for (i, (image, _)) in images.iter().enumerate() {
        let s = 640.0 / f64::from(w);
        scene.draw_image(
            &ImageBrush::new(image.clone()),
            Affine::translate((640.0 * i as f64, 0.0)) * Affine::scale(s),
        );
    }
    render(&device, &queue, &mut renderer, &scene, &target);
    assert_eq!(pixel(&device, &queue, &target, 320, 100), [255, 0, 0, 255]);
    assert_eq!(pixel(&device, &queue, &target, 960, 100), [0, 255, 0, 255]);
    assert_eq!(pixel(&device, &queue, &target, 1600, 100), [0, 0, 255, 255]);

    // Steady state: a 4K frame (pre-filled in one of two textures, as a
    // YUV->RGBA pass would leave it) swapped in and the unchanged scene
    // rendered, waiting for the GPU each frame. This is the compositor's
    // per-frame cost apart from the upload and the colour conversion.
    let spare = texture(&device, w, h, FRAME_USAGE);
    fill(&queue, &spare, [255, 0, 255, 255]);
    let frames = 30;
    let start = Instant::now();
    for i in 0..frames {
        let t = if i % 2 == 0 { &images[0].1 } else { &spare };
        override_with(&mut renderer, &images[0].0, t);
        render(&device, &queue, &mut renderer, &scene, &target);
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("poll");
    }
    let per_frame = start.elapsed().as_secs_f64() * 1000.0 / f64::from(frames);
    assert_eq!(
        pixel(&device, &queue, &target, 320, 100),
        [255, 0, 255, 255]
    );
    let start = Instant::now();
    for _ in 0..frames {
        render(&device, &queue, &mut renderer, &scene, &target);
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("poll");
    }
    let baseline = start.elapsed().as_secs_f64() * 1000.0 / f64::from(frames);
    eprintln!(
        "1080p render of a scene with three 4K images: {baseline:.2} ms/frame unchanged, {per_frame:.2} ms/frame with a new 4K frame swapped in (atlas copy)"
    );

    // Four more 4K images: an 8192² atlas holds 2 × 3 of them, so at least
    // one of the seven is dropped (silently: Vello does not draw it).
    let extra: Vec<(ImageData, wgpu::Texture)> = (0..4)
        .map(|_| {
            let t = texture(&device, w, h, FRAME_USAGE);
            fill(&queue, &t, [0, 0, 0, 255]);
            let image = placeholder(w, h);
            override_with(&mut renderer, &image, &t);
            (image, t)
        })
        .collect();
    let mut crowded = scene.clone();
    for (i, (image, _)) in extra.iter().enumerate() {
        crowded.draw_image(
            &ImageBrush::new(image.clone()),
            Affine::translate((480.0 * i as f64, 540.0)) * Affine::scale(480.0 / f64::from(w)),
        );
    }
    render(&device, &queue, &mut renderer, &crowded, &target);
    let drawn = (0..4)
        .filter(|i| pixel(&device, &queue, &target, 480 * i + 240, 700)[..3] == [0, 0, 0])
        .count();
    eprintln!("7 × 4K images in one scene: {} of the 4 extra drawn", drawn);
    assert!(drawn < 4, "seven 4K images cannot all fit an 8192² atlas");
}
