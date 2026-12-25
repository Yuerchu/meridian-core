//! Pure-Rust Set-of-Marks (SoM) screenshot annotator shared by Computer Use
//! (`computer_capture`) and Phone Use (`phone_capture`).
//!
//! Draws crisp element bounding boxes, high-contrast `[ID]` labels via a
//! built-in 5x7 bitmap font (zero font-file or OS dependencies), and an
//! optional coordinate grid directly onto an `image::RgbaImage`.
//!
//! Coordinate contract: callers supply element rectangles in the *original*
//! (unscaled) screen/window pixel space alongside `orig_width`/`orig_height`,
//! and this module scales them into the captured bitmap dimensions internally.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ColorType, DynamicImage, ImageEncoder, Rgba, RgbaImage};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SomRole {
    Clickable,
    Scrollable,
    Editable,
    Other,
}

impl SomRole {
    const fn border_color(self) -> Rgba<u8> {
        match self {
            // Emerald 500
            Self::Clickable => Rgba([34, 197, 94, 255]),
            // Blue 500
            Self::Scrollable => Rgba([59, 130, 246, 255]),
            // Orange 500
            Self::Editable => Rgba([249, 115, 22, 255]),
            // Slate 400
            Self::Other => Rgba([148, 163, 184, 255]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SomElement {
    pub id: usize,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub role: SomRole,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SomOptions {
    pub draw_elements: bool,
    pub draw_grid: bool,
    pub grid_step_px: u32,
}

impl Default for SomOptions {
    fn default() -> Self {
        Self {
            draw_elements: true,
            draw_grid: false,
            grid_step_px: 200,
        }
    }
}

/// Annotate an encoded PNG screenshot and return a new PNG byte buffer.
pub fn annotate_png(
    png_bytes: &[u8],
    orig_width: u32,
    orig_height: u32,
    elements: &[SomElement],
    options: SomOptions,
) -> Result<Vec<u8>, String> {
    if !options.draw_elements && !options.draw_grid {
        return Ok(png_bytes.to_vec());
    }
    let decoded = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)
        .map_err(|e| format!("failed to decode PNG for Set-of-Marks annotation: {e}"))?;
    let mut img = decoded.to_rgba8();
    annotate_rgba(&mut img, orig_width, orig_height, elements, options);

    let mut out = Vec::new();
    let encoder = PngEncoder::new(Cursor::new(&mut out));
    encoder
        .write_image(&img, img.width(), img.height(), ColorType::Rgba8.into())
        .map_err(|e| format!("failed to encode annotated PNG: {e}"))?;
    Ok(out)
}

/// Annotate a PNG or JPEG screenshot and return a compact JPEG buffer.
///
/// Preferred for mobile Phone Use where 540px JPEG Q75 (~40 KB) cuts upload
/// and vision latency by 10-40x compared to lossless PNG (~2 MB) while keeping
/// Set-of-Marks boxes and UI labels crisp.
pub fn annotate_to_jpeg(
    image_bytes: &[u8],
    orig_width: u32,
    orig_height: u32,
    elements: &[SomElement],
    options: SomOptions,
    quality: u8,
) -> Result<Vec<u8>, String> {
    let decoded = image::load_from_memory(image_bytes)
        .map_err(|e| format!("failed to decode screenshot for Set-of-Marks annotation: {e}"))?;
    let mut img = decoded.to_rgba8();
    if options.draw_elements || options.draw_grid {
        annotate_rgba(&mut img, orig_width, orig_height, elements, options);
    }
    let rgb = DynamicImage::ImageRgba8(img).to_rgb8();
    let mut out = Vec::new();
    let encoder = JpegEncoder::new_with_quality(Cursor::new(&mut out), quality.clamp(30, 95));
    encoder
        .write_image(&rgb, rgb.width(), rgb.height(), ColorType::Rgb8.into())
        .map_err(|e| format!("failed to encode annotated JPEG: {e}"))?;
    Ok(out)
}

pub fn annotate_rgba(
    img: &mut RgbaImage,
    orig_width: u32,
    orig_height: u32,
    elements: &[SomElement],
    options: SomOptions,
) {
    let img_w = img.width();
    let img_h = img.height();
    if img_w == 0 || img_h == 0 || orig_width == 0 || orig_height == 0 {
        return;
    }

    let scale_x = img_w as f64 / orig_width as f64;
    let scale_y = img_h as f64 / orig_height as f64;

    if options.draw_grid {
        let step = options.grid_step_px.clamp(50, 1000);
        draw_coordinate_grid(img, orig_width, orig_height, scale_x, scale_y, step);
    }

    if options.draw_elements {
        for el in elements {
            if el.width <= 0 || el.height <= 0 {
                continue;
            }
            let x0 = ((el.x as f64) * scale_x).round() as i32;
            let y0 = ((el.y as f64) * scale_y).round() as i32;
            let x1 = (((el.x + el.width) as f64) * scale_x).round() as i32;
            let y1 = (((el.y + el.height) as f64) * scale_y).round() as i32;
            if x1 <= 0 || y1 <= 0 || x0 >= img_w as i32 || y0 >= img_h as i32 {
                continue;
            }
            let cx0 = x0.clamp(0, img_w as i32 - 1);
            let cy0 = y0.clamp(0, img_h as i32 - 1);
            let cx1 = x1.clamp(0, img_w as i32 - 1);
            let cy1 = y1.clamp(0, img_h as i32 - 1);
            if cx1 <= cx0 || cy1 <= cy0 {
                continue;
            }
            let color = el.role.border_color();
            draw_rect_outline(img, cx0, cy0, cx1, cy1, color, 2);
            let label = format!("[{}]", el.id);
            draw_badge(img, cx0, cy0, &label, color);
        }
    }
}

fn draw_coordinate_grid(img: &mut RgbaImage, orig_width: u32, orig_height: u32, scale_x: f64, scale_y: f64, step: u32) {
    let img_w = img.width() as i32;
    let img_h = img.height() as i32;
    let line_color = Rgba([220, 38, 38, 120]);
    let label_bg = Rgba([15, 23, 42, 210]);

    let mut ox = step;
    while ox < orig_width {
        let px = ((ox as f64) * scale_x).round() as i32;
        if px > 0 && px < img_w {
            for y in 0..img_h {
                blend_pixel(img, px, y, line_color);
            }
            draw_badge(img, px + 2, 2, &ox.to_string(), label_bg);
        }
        ox += step;
    }

    let mut oy = step;
    while oy < orig_height {
        let py = ((oy as f64) * scale_y).round() as i32;
        if py > 0 && py < img_h {
            for x in 0..img_w {
                blend_pixel(img, x, py, line_color);
            }
            draw_badge(img, 2, py + 2, &oy.to_string(), label_bg);
        }
        oy += step;
    }
}

fn draw_rect_outline(img: &mut RgbaImage, x0: i32, y0: i32, x1: i32, y1: i32, color: Rgba<u8>, thickness: i32) {
    for t in 0..thickness {
        let top = y0 + t;
        let bottom = y1 - t;
        let left = x0 + t;
        let right = x1 - t;
        if top <= bottom {
            for x in x0..=x1 {
                put_pixel_checked(img, x, top, color);
                put_pixel_checked(img, x, bottom, color);
            }
        }
        if left <= right {
            for y in y0..=y1 {
                put_pixel_checked(img, left, y, color);
                put_pixel_checked(img, right, y, color);
            }
        }
    }
}

fn draw_badge(img: &mut RgbaImage, anchor_x: i32, anchor_y: i32, text: &str, accent: Rgba<u8>) {
    let char_w = 5i32;
    let char_h = 7i32;
    let gap = 1i32;
    let pad_x = 3i32;
    let pad_y = 2i32;
    let n = text.chars().count() as i32;
    if n == 0 {
        return;
    }
    let badge_w = n * char_w + (n - 1) * gap + pad_x * 2;
    let badge_h = char_h + pad_y * 2;

    let max_x = (img.width() as i32 - badge_w).max(0);
    let max_y = (img.height() as i32 - badge_h).max(0);
    let bx = anchor_x.clamp(0, max_x);
    let by = anchor_y.clamp(0, max_y);

    // High-contrast dark fill with colored border for readability on both light
    // and dark backgrounds.
    let bg = Rgba([15, 23, 42, 230]);
    for y in by..(by + badge_h) {
        for x in bx..(bx + badge_w) {
            blend_pixel(img, x, y, bg);
        }
    }
    draw_rect_outline(img, bx, by, bx + badge_w - 1, by + badge_h - 1, accent, 1);

    let fg = Rgba([255, 255, 255, 255]);
    let mut cursor_x = bx + pad_x;
    let text_y = by + pad_y;
    for ch in text.chars() {
        let glyph = glyph_5x7(ch);
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if (bits >> (4 - col)) & 1 != 0 {
                    put_pixel_checked(img, cursor_x + col, text_y + row as i32, fg);
                }
            }
        }
        cursor_x += char_w + gap;
    }
}

fn put_pixel_checked(img: &mut RgbaImage, x: i32, y: i32, color: Rgba<u8>) {
    if x >= 0 && y >= 0 && (x as u32) < img.width() && (y as u32) < img.height() {
        img.put_pixel(x as u32, y as u32, color);
    }
}

fn blend_pixel(img: &mut RgbaImage, x: i32, y: i32, src: Rgba<u8>) {
    if x < 0 || y < 0 || (x as u32) >= img.width() || (y as u32) >= img.height() {
        return;
    }
    let dst = img.get_pixel(x as u32, y as u32);
    let a = src[3] as u32;
    let inv = 255 - a;
    let out = Rgba([
        ((src[0] as u32 * a + dst[0] as u32 * inv) / 255) as u8,
        ((src[1] as u32 * a + dst[1] as u32 * inv) / 255) as u8,
        ((src[2] as u32 * a + dst[2] as u32 * inv) / 255) as u8,
        255,
    ]);
    img.put_pixel(x as u32, y as u32, out);
}

/// Minimal crisp 5x7 bitmap glyphs for digits and brackets (`[0]`..`[999]`).
const fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        '[' => [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
        ']' => [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
        _ => [0b00000; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank_png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([255, 255, 255, 255]));
        let mut bytes = Vec::new();
        PngEncoder::new(Cursor::new(&mut bytes))
            .write_image(&img, w, h, ColorType::Rgba8.into())
            .unwrap();
        bytes
    }

    #[test]
    fn annotate_png_scales_elements_and_draws_grid_cleanly() {
        let raw = blank_png(200, 400);
        // Original screen is 2x the captured bitmap (400x800).
        let elements = vec![
            SomElement {
                id: 0,
                x: 40,
                y: 80,
                width: 120,
                height: 60,
                role: SomRole::Clickable,
            },
            SomElement {
                id: 12,
                x: 200,
                y: 400,
                width: 160,
                height: 80,
                role: SomRole::Editable,
            },
            // Offscreen / zero-size elements must be skipped without panicking.
            SomElement {
                id: 99,
                x: -500,
                y: -500,
                width: 10,
                height: 10,
                role: SomRole::Other,
            },
        ];
        let annotated = annotate_png(
            &raw,
            400,
            800,
            &elements,
            SomOptions {
                draw_elements: true,
                draw_grid: true,
                grid_step_px: 200,
            },
        )
        .unwrap();
        let decoded = image::load_from_memory(&annotated).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (200, 400));
        // Scaled bottom-right corner of element 0 is (80, 70); border must be green.
        assert_eq!(*decoded.get_pixel(80, 70), SomRole::Clickable.border_color());
        // Vertical grid line at orig x=200 -> scaled x=100 must be blended off white.
        assert_ne!(*decoded.get_pixel(100, 10), Rgba([255, 255, 255, 255]));
    }

    #[test]
    fn noop_options_return_original_bytes_verbatim() {
        let raw = blank_png(32, 32);
        let out = annotate_png(
            &raw,
            32,
            32,
            &[],
            SomOptions {
                draw_elements: false,
                draw_grid: false,
                grid_step_px: 200,
            },
        )
        .unwrap();
        assert_eq!(out, raw);
    }
}
