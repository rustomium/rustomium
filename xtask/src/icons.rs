//! `cargo xtask icons`: renders the app icon `resources/icons/rustomium.svg`
//! with our own SVG renderer and CPU rasterizer to PNGs and a Windows `.ico`.
//!
//! The outputs are committed (`resources/icons/rustomium-<size>.png`,
//! `resources/icons/rustomium.ico`) so that builds and packaging scripts do
//! not need to run this; re-run it after editing the SVG.
//!
//! Sizes up to 32 px are rendered from `rustomium-small.svg` when it exists
//! (a simplified drawing that stays legible at 16 px).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rustomium_gfx::RgbaImage;
use rustomium_svg::{RenderOptions, SvgImage};

/// PNG sizes written next to the SVG.
const PNG_SIZES: &[u32] = &[16, 24, 32, 48, 64, 128, 256, 512];
/// Entries of the `.ico` (the format stops at 256 px).
const ICO_SIZES: &[u32] = &[16, 24, 32, 48, 64, 128, 256];
/// Largest size drawn from the small variant, if there is one.
const SMALL_MAX: u32 = 32;

pub(crate) fn run(args: &[String]) -> ExitCode {
    if !args.is_empty() {
        eprintln!("usage: cargo xtask icons");
        return ExitCode::FAILURE;
    }
    let dir = crate::suites::workspace_root().join("resources/icons");
    match generate(&dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: icons: {e}");
            ExitCode::FAILURE
        }
    }
}

fn load(path: &Path) -> Result<SvgImage, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    SvgImage::parse(&bytes).ok_or_else(|| format!("{} is not a valid SVG", path.display()))
}

fn generate(dir: &Path) -> Result<(), String> {
    let main = load(&dir.join("rustomium.svg"))?;
    let small_path = dir.join("rustomium-small.svg");
    let small = if small_path.exists() {
        Some(load(&small_path)?)
    } else {
        None
    };
    let mut pngs = Vec::new();
    for &size in PNG_SIZES {
        let svg = match &small {
            Some(s) if size <= SMALL_MAX => s,
            _ => &main,
        };
        let image = render(svg, size)?;
        let png = image.to_png().map_err(|e| format!("PNG encode: {e}"))?;
        let path: PathBuf = dir.join(format!("rustomium-{size}.png"));
        std::fs::write(&path, &png).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        eprintln!("xtask: wrote {}", path.display());
        pngs.push((size, png));
    }
    let entries: Vec<(u32, &[u8])> = pngs
        .iter()
        .filter(|(s, _)| ICO_SIZES.contains(s))
        .map(|(s, p)| (*s, p.as_slice()))
        .collect();
    let ico = ico(&entries);
    let path = dir.join("rustomium.ico");
    std::fs::write(&path, ico).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    eprintln!("xtask: wrote {}", path.display());
    Ok(())
}

/// Renders `svg` into a `size` × `size` image (the SVG's own box is
/// stretched to the square; the icon SVGs are square).
fn render(svg: &SvgImage, size: u32) -> Result<RgbaImage, String> {
    let (w, h) = svg.default_size();
    let (w, h) = if w > 0.0 && h > 0.0 {
        (w, h)
    } else {
        (256.0, 256.0)
    };
    // Render the SVG's own box at a scale that yields exactly `size` px.
    let scale = size as f32 / w.max(h);
    let image = svg
        .rasterize(w, h, scale, &RenderOptions::default())
        .ok_or("rasterize failed")?;
    if image.width != size || image.height != size {
        return Err(format!(
            "rendered {}x{} instead of {size}x{size} (is the SVG square?)",
            image.width, image.height
        ));
    }
    Ok(image)
}

/// A Windows icon container (ICONDIR + ICONDIRENTRY per image) whose
/// entries are PNG streams, as supported since Windows Vista.
fn ico(entries: &[(u32, &[u8])]) -> Vec<u8> {
    let count = u16::try_from(entries.len()).expect("few entries");
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    out.extend_from_slice(&count.to_le_bytes());
    let mut offset = 6 + 16 * entries.len();
    for (size, png) in entries {
        // 256 is stored as 0.
        let dim = if *size >= 256 { 0 } else { *size as u8 };
        out.push(dim); // width
        out.push(dim); // height
        out.push(0); // palette colours
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // colour planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += png.len();
    }
    for (_, png) in entries {
        out.extend_from_slice(png);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ico_layout() {
        let ico = ico(&[(16, b"aaaa"), (256, b"bb")]);
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 2, 0]);
        // First entry: 16x16, 4 bytes at offset 6 + 32.
        assert_eq!(ico[6], 16);
        assert_eq!(u32::from_le_bytes(ico[14..18].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(ico[18..22].try_into().unwrap()), 38);
        // Second entry: 256 stored as 0, offset after the first image.
        assert_eq!(ico[22], 0);
        assert_eq!(u32::from_le_bytes(ico[34..38].try_into().unwrap()), 42);
        assert_eq!(&ico[38..], b"aaaabb");
    }
}
