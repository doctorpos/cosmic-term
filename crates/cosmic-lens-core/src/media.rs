//! Pure-Rust (`#![forbid(unsafe_code)]`) media decoders for HD images, SVG, and PDF.

use std::sync::Arc;

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};

const MAX_IMAGE_DIM: u32 = 2048;
const MAX_DECODED_PIXELS: usize = 2048 * 2048;

#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
    pub byte_len: usize,
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct DecodedPdfPage {
    pub page_index: usize,
    pub page_count: usize,
    pub image: DecodedImage,
}

/// Decodes raster images (PNG/JPEG/WebP/GIF/BMP/ICO) or SVG into tightly packed
/// RGBA8888 pixel buffers bounded by `MAX_IMAGE_DIM`.
pub fn decode_image_bytes(bytes: &[u8], mime_or_ext: &str) -> Result<DecodedImage, String> {
    if (mime_or_ext.contains("svg") || bytes.starts_with(b"<svg") || bytes.starts_with(b"<?xml"))
        && let Ok(svg) = decode_svg_bytes(bytes)
    {
        return Ok(svg);
    }

    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);

    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("image format error: {e}"))?;
    reader.limits(limits);
    let dyn_img = reader
        .decode()
        .map_err(|e| format!("image decode error: {e}"))?;
    let resized = if dyn_img.width() > MAX_IMAGE_DIM || dyn_img.height() > MAX_IMAGE_DIM {
        dyn_img.resize(
            MAX_IMAGE_DIM,
            MAX_IMAGE_DIM,
            image::imageops::FilterType::Triangle,
        )
    } else {
        dyn_img
    };

    let rgba = resized.to_rgba8();
    let (width, height) = rgba.dimensions();
    let pixels = (width as usize).saturating_mul(height as usize);
    if pixels == 0 || pixels > MAX_DECODED_PIXELS {
        return Err("image dimensions out of bounds".into());
    }
    let raw = rgba.into_raw();
    let byte_len = raw.len();
    Ok(DecodedImage {
        width,
        height,
        rgba: Arc::from(raw),
        byte_len,
        label: format!("{width}x{height} RGBA"),
    })
}

pub fn decode_svg_bytes(bytes: &[u8]) -> Result<DecodedImage, String> {
    let opt = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(bytes, &opt).map_err(|e| format!("svg error: {e}"))?;
    let size = tree.size();
    let base_w = size.width().max(1.0);
    let base_h = size.height().max(1.0);
    let scale = (2.0_f32)
        .min((MAX_IMAGE_DIM as f32) / base_w)
        .min((MAX_IMAGE_DIM as f32) / base_h)
        .max(0.1);
    let w = ((base_w * scale).round() as u32).clamp(1, MAX_IMAGE_DIM);
    let h = ((base_h * scale).round() as u32).clamp(1, MAX_IMAGE_DIM);

    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)
        .ok_or_else(|| "failed to allocate SVG pixmap".to_owned())?;
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // Convert premultiplied RGBA from tiny_skia into straight RGBA for iced/wgpu.
    let mut straight = pixmap.take();
    for px in straight.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a > 0 && a < 255 {
            let af = f32::from(a);
            px[0] = ((f32::from(px[0]) * 255.0) / af).round().min(255.0) as u8;
            px[1] = ((f32::from(px[1]) * 255.0) / af).round().min(255.0) as u8;
            px[2] = ((f32::from(px[2]) * 255.0) / af).round().min(255.0) as u8;
        }
    }
    let byte_len = straight.len();
    Ok(DecodedImage {
        width: w,
        height: h,
        rgba: Arc::from(straight),
        byte_len,
        label: format!("{w}x{h} SVG"),
    })
}

/// Renders one page of a PDF document in pure Rust (`hayro`, `#![forbid(unsafe_code)]`).
pub fn decode_pdf_page(
    pdf_bytes: Arc<[u8]>,
    page_index: usize,
    scale: f32,
) -> Result<DecodedPdfPage, String> {
    let pdf = Pdf::new(pdf_bytes.to_vec()).map_err(|e| format!("pdf parse error: {e:?}"))?;
    let pages = pdf.pages();
    let page_count = pages.len();
    if page_count == 0 {
        return Err("PDF has 0 pages".into());
    }
    let idx = page_index.min(page_count - 1);
    let page = &pages[idx];
    let (pw, ph) = page.render_dimensions();
    let capped_scale = scale
        .clamp(0.5, 2.5)
        .min((MAX_IMAGE_DIM as f32) / pw.max(1.0))
        .min((MAX_IMAGE_DIM as f32) / ph.max(1.0));

    let cache = RenderCache::new();
    let interpreter_settings = InterpreterSettings::default();
    let render_settings = RenderSettings::default();
    let pixmap_settings = PixmapSettings {
        x_scale: capped_scale,
        y_scale: capped_scale,
        bg_color: WHITE,
    };

    let rendered = hayro::render(
        page,
        &cache,
        &interpreter_settings,
        &render_settings,
        &pixmap_settings,
    );
    let width = u32::from(rendered.width());
    let height = u32::from(rendered.height());
    // Background is opaque WHITE (alpha = 255), so premultiplied RGBA equals straight RGBA.
    let raw: Vec<u8> = rendered.data_as_u8_slice().to_vec();
    let byte_len = raw.len();
    Ok(DecodedPdfPage {
        page_index: idx,
        page_count,
        image: DecodedImage {
            width,
            height,
            rgba: Arc::from(raw),
            byte_len,
            label: format!("PDF pág. {}/{} ({width}x{height})", idx + 1, page_count),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_svg_to_bounded_rgba() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="16"><rect width="32" height="16" fill="#224466"/></svg>"##;
        let img = decode_image_bytes(svg, "image/svg+xml").expect("svg decode");
        assert_eq!(img.width, 64);
        assert_eq!(img.height, 32);
        assert_eq!(img.rgba.len(), 64 * 32 * 4);
    }

    #[test]
    fn rejects_decompression_bomb_dimensions() {
        // Minimal PNG header advertising 60000x60000 pixels (would require >14 GB RGBA).
        let mut fake_png = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
            0x00, 0x00, 0x00, 0x0D, // IHDR len = 13
            b'I', b'H', b'D', b'R',
        ];
        fake_png.extend_from_slice(&60_000u32.to_be_bytes());
        fake_png.extend_from_slice(&60_000u32.to_be_bytes());
        fake_png.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
        fake_png.extend_from_slice(&[0, 0, 0, 0]); // dummy CRC
        assert!(decode_image_bytes(&fake_png, "image/png").is_err());
    }
}
