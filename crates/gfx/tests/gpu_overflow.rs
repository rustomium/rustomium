//! Scenes too complex for Vello's fixed GPU buffers must still be drawn.
//!
//! Vello draws nothing at all for a scene that overflows one of its buffers
//! (here: the blend stack spill buffer, with nested layers covering the
//! whole target), so the target kept the previous frame: switching to a tab
//! whose page nests opacity groups and clips deeply left the whole browser
//! window frozen on the previous tab. Needs a GPU adapter (a software one
//! will do); skipped without one.

#![cfg(feature = "gpu")]

use rustomium_gfx::{Color, DisplayList, Rect, TextureRenderer, scene_stats, wgpu};

mod support;

const W: u32 = 1920;
const H: u32 = 1200;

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
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
    Some((lock, device, queue))
}

/// The pixel at (x, y) of `texture` (RGBA8, `COPY_SRC`).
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

#[test]
fn scenes_overflowing_vello_are_still_drawn() {
    // The lock first: dropped after the device.
    let Some((_gpu, device, queue)) = device() else {
        eprintln!("no GPU adapter: skipped");
        return;
    };
    let mut renderer = TextureRenderer::new(&device).expect("renderer");
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let green = Color::rgba(0, 255, 0, 255);
    renderer
        .render(&device, &queue, &DisplayList::new(), 1.0, green, &target)
        .expect("first frame");
    assert_eq!(pixel(&device, &queue, &target, 960, 600)[..3], [0, 255, 0]);

    // Eight nested translucent groups covering the whole target, each
    // with a layer of its own: far beyond Vello's blend spill buffer.
    let mut list = DisplayList::new();
    for i in 0..8 {
        list.push_opacity(0.99 - i as f32 * 0.001);
        list.fill_rect(
            Rect::new(i as f32, i as f32, W as f32, H as f32),
            Color::rgba(255, 0, 0, 255),
        );
    }
    for _ in 0..8 {
        list.pop();
    }
    assert!(!scene_stats(&list, 1.0, (W, H)).fits_gpu());
    renderer
        .render(&device, &queue, &list, 1.0, Color::WHITE, &target)
        .expect("complex frame");
    let [r, g, b, _] = pixel(&device, &queue, &target, 960, 600);
    assert!(
        r > 200 && g < 100 && b < 100,
        "rgb({r}, {g}, {b}): the frame was not drawn"
    );
}
