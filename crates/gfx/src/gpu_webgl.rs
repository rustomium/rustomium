//! WebGL surfaces on the GPU path (`docs/design-webgl.md` §5.6): a `Video`
//! item whose key has [`crate::video::GL_SURFACE_BIT`] draws the texture
//! the GL service presented into, through a Vello image override (the same
//! mechanism video frames use, without a conversion pass).

use std::collections::HashMap;

use vello::Renderer;

use crate::Image;
use crate::gpu_video::Gpu;
use crate::video::{GlSurface, placeholder_with};

struct Entry {
    placeholder: Image,
    texture: wgpu::Texture,
    generation: u64,
    last_used: u64,
}

/// The surfaces one Vello renderer draws.
#[derive(Default)]
pub(crate) struct GlSurfaces {
    entries: HashMap<u64, Entry>,
    warned: bool,
}

impl GlSurfaces {
    /// The placeholder the scene draws for surface `key` (its override
    /// registered and up to date), or `None` when it does not fit the atlas.
    pub(crate) fn resolve(
        &mut self,
        key: u64,
        s: &GlSurface,
        budget: &mut u64,
        max: u64,
        render: u64,
        gpu: &mut Gpu<'_>,
    ) -> Option<Image> {
        let area = u64::from(s.width) * u64::from(s.height);
        let limit = gpu.device.limits().max_texture_dimension_2d;
        if s.width == 0
            || s.height == 0
            || s.width > limit
            || s.height > limit
            || *budget + area > max
        {
            if !self.warned {
                self.warned = true;
                eprintln!(
                    "rustomium: a {}x{} WebGL canvas does not fit the GPU image atlas; not drawn",
                    s.width, s.height
                );
            }
            return None;
        }
        *budget += area;
        let stale = self
            .entries
            .get(&key)
            .is_some_and(|e| e.texture != s.texture);
        if stale && let Some(old) = self.entries.remove(&key) {
            // A new texture (resized canvas): a new placeholder.
            gpu.renderer.override_image(&old.placeholder.data, None);
        }
        match self.entries.get_mut(&key) {
            Some(e) => {
                if e.generation != s.generation {
                    e.generation = s.generation;
                    gpu.renderer.mark_override_image_dirty(&e.placeholder.data);
                }
                e.last_used = render;
                Some(e.placeholder.clone())
            }
            None => {
                let placeholder = placeholder_with(s.width, s.height, true);
                gpu.renderer.override_image(
                    &placeholder.data,
                    Some(wgpu::TexelCopyTextureInfoBase {
                        texture: s.texture.clone(),
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    }),
                );
                self.entries.insert(
                    key,
                    Entry {
                        placeholder: placeholder.clone(),
                        texture: s.texture.clone(),
                        generation: s.generation,
                        last_used: render,
                    },
                );
                Some(placeholder)
            }
        }
    }

    /// Drops surfaces no render drew for `unused` renders.
    pub(crate) fn finish_render(&mut self, renderer: &mut Renderer, render: u64, unused: u64) {
        self.entries.retain(|_, e| {
            let keep = e.last_used + unused >= render;
            if !keep {
                renderer.override_image(&e.placeholder.data, None);
            }
            keep
        });
    }
}
