//! Port of `src/pixel-input.mjs`: shared boundaries for prepared byte pixels
//! and owned normalized colors.
//!
//! Errors carry the exact JavaScript messages so fixtures that compare error
//! text keep working.

use std::fmt;

/// Input validation or decoding failure with the reference error message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputError(pub String);

impl InputError {
    pub fn new(message: impl Into<String>) -> Self {
        InputError(message.into())
    }
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InputError {}

impl From<InputError> for String {
    fn from(error: InputError) -> String {
        error.0
    }
}

/// Shorthand for `Err(InputError::new(message))`.
pub fn fail<T>(message: &str) -> Result<T, InputError> {
    Err(InputError::new(message))
}

/// Validates decoded dimensions and returns the pixel count (`imageSize`).
pub fn image_size(width: i64, height: i64) -> Result<usize, InputError> {
    const MAX: i64 = 2147483647;
    if width < 1 || height < 1 || width > MAX || height > MAX || width * height > MAX {
        return fail("Decoded image dimensions must be positive int32 values with an int32 pixel count.");
    }
    Ok((width * height) as usize)
}

/// `validateBgra`: byte typing already guarantees the channel range, so only
/// the four-channel length check remains.
pub fn validate_bgra(bgra: &[u8]) -> Result<(), InputError> {
    if bgra.len() % 4 != 0 {
        return fail("BGRA pixels must contain four byte channels per pixel.");
    }
    Ok(())
}

/// Convert owned CMYK byte planes to RGB in place (`normalizeCmykPixels`).
/// `bgra` holds C, M, Y in its first three channels; opacity stays separate.
pub fn normalize_cmyk_pixels(bgra: &mut [u8], black: &[u8]) {
    for (pixel, &k) in black.iter().enumerate() {
        let light = 255 - k as u32;
        let offset = pixel * 4;
        for channel in 0..3 {
            let value = 255 - bgra[offset + channel] as u32;
            bgra[offset + channel] = ((value * light + 127) / 255) as u8;
        }
    }
}

/// `readPaletteColors`: validates normalized BGRA channels and narrows to f32.
pub fn read_palette_colors(palette: &[f64]) -> Result<Vec<f32>, InputError> {
    if palette.is_empty() || palette.len() % 4 != 0 {
        return fail("Palette must contain four normalized BGRA channels per color.");
    }
    if palette.iter().any(|c| !c.is_finite() || *c < 0.0 || *c > 1.0) {
        return fail("Palette channels must be finite numbers from 0 to 1.");
    }
    Ok(palette.iter().map(|&c| c as f32).collect())
}

/// QColor converts validated float32 unit channels through 16-bit storage.
pub fn quantize_qcolor_channels(channels: &[f32]) -> Vec<f32> {
    // Math.round on non-negative values equals round-half-away-from-zero.
    channels.iter().map(|&v| ((v as f64 * 65535.0).round() / 65535.0) as f32).collect()
}

/// `readPaletteInput`: validated BGRA plus owned float32 palette colors.
pub fn read_palette_input(bgra: &[u8], palette: &[f64]) -> Result<Vec<f32>, InputError> {
    validate_bgra(bgra)?;
    read_palette_colors(palette)
}

/// Validated score input (`readPaletteScoreInput`).
#[derive(Debug, Clone, PartialEq)]
pub struct PaletteScoreInput {
    pub colors: Vec<f32>,
    pub indices: Vec<i32>,
    pub cost_per_color: f64,
}

pub fn read_palette_score_input(
    bgra: &[u8],
    palette: &[f64],
    indices: &[i64],
    cost_per_color: f64,
) -> Result<PaletteScoreInput, InputError> {
    let colors = read_palette_input(bgra, palette)?;
    let color_count = (colors.len() / 4) as i64;
    if indices.len() != bgra.len() / 4 {
        return fail("Score needs one palette index per BGRA pixel.");
    }
    if indices.iter().any(|&i| i < 0 || i >= color_count) {
        return fail("Score indices must identify existing palette colors.");
    }
    if !cost_per_color.is_finite() || !(cost_per_color as f32).is_finite() {
        return fail("costPerColor must be a finite float32 number.");
    }
    Ok(PaletteScoreInput { colors, indices: indices.iter().map(|&i| i as i32).collect(), cost_per_color })
}

/// Decoded image returned by the format readers (`{width,height,bgra,hasAlpha,format}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: usize,
    pub height: usize,
    pub bgra: Vec<u8>,
    pub has_alpha: bool,
    pub format: &'static str,
}

pub const POINTS_PER_INCH: f64 = 72.0;
pub const MM_PER_INCH: f64 = 25.4;
pub const DEFAULT_RASTER_DPI: f64 = 96.0;

fn valid_dpi(dpi: f64) -> bool {
    dpi.is_finite() && (10.0..=20000.0).contains(&dpi)
}

/// Convert pixel dimensions and DPI `(dpi_x, dpi_y)` into physical size in points (`1 pt = 1/72 in`).
pub fn physical_size_pt_from_pixels(width: usize, height: usize, dpi_x: f64, dpi_y: f64) -> (f64, f64) {
    let dx = if valid_dpi(dpi_x) { dpi_x } else { DEFAULT_RASTER_DPI };
    let dy = if valid_dpi(dpi_y) { dpi_y } else { DEFAULT_RASTER_DPI };
    (
        (width.max(1) as f64) * POINTS_PER_INCH / dx,
        (height.max(1) as f64) * POINTS_PER_INCH / dy,
    )
}

/// Format a non-negative physical dimension with up to `decimals` digits, trimming trailing zeroes.
pub fn format_physical_number(value: f64, decimals: usize) -> String {
    let clamped = if value.is_finite() && value > 0.0 { value } else { 1.0 };
    let mut s = format!("{clamped:.decimals$}");
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    s
}

fn parse_tiff_dpi(data: &[u8]) -> Option<(f64, f64)> {
    if data.len() < 8 {
        return None;
    }
    let little = match &data[..4] {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let read_u16 = |off: usize| -> Option<u16> {
        let bytes = data.get(off..off + 2)?;
        Some(if little { u16::from_le_bytes([bytes[0], bytes[1]]) } else { u16::from_be_bytes([bytes[0], bytes[1]]) })
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let bytes = data.get(off..off + 4)?;
        Some(if little {
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        })
    };
    let ifd_offset = read_u32(4)? as usize;
    let count = read_u16(ifd_offset)? as usize;
    let mut x_res: Option<f64> = None;
    let mut y_res: Option<f64> = None;
    let mut unit: u16 = 2; // TIFF default ResolutionUnit is 2 (inches)
    for idx in 0..count.min(256) {
        let entry = ifd_offset + 2 + idx * 12;
        if entry + 12 > data.len() {
            break;
        }
        let tag = read_u16(entry)?;
        let kind = read_u16(entry + 2)?;
        let items = read_u32(entry + 4)?;
        match tag {
            282 | 283 if kind == 5 && items >= 1 => {
                let val_off = read_u32(entry + 8)? as usize;
                if let (Some(num), Some(den)) = (read_u32(val_off), read_u32(val_off + 4)) {
                    if den > 0 {
                        let v = num as f64 / den as f64;
                        if tag == 282 { x_res = Some(v); } else { y_res = Some(v); }
                    }
                }
            }
            296 if kind == 3 && items >= 1 => {
                unit = read_u16(entry + 8).unwrap_or(2);
            }
            _ => {}
        }
    }
    let factor = match unit {
        2 => 1.0,
        3 => 2.54,
        _ => return None,
    };
    let x = x_res.map(|v| v * factor)?;
    let y = y_res.map(|v| v * factor).unwrap_or(x);
    if valid_dpi(x) && valid_dpi(y) { Some((x, y)) } else { None }
}

fn parse_png_dpi(data: &[u8]) -> Option<(f64, f64)> {
    const SIG: &[u8] = &[137, 80, 78, 71, 13, 10, 26, 10];
    if !data.starts_with(SIG) {
        return None;
    }
    let mut offset = 8usize;
    while offset + 12 <= data.len() {
        let len = u32::from_be_bytes(data[offset..offset + 4].try_into().ok()?) as usize;
        let name = &data[offset + 4..offset + 8];
        let payload_end = offset.checked_add(8)?.checked_add(len)?;
        if payload_end + 4 > data.len() {
            break;
        }
        if name == b"pHYs" && len == 9 {
            let p = &data[offset + 8..payload_end];
            if p[8] == 1 {
                let ppux = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
                let ppuy = u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
                let dx = ppux as f64 * 0.0254;
                let dy = ppuy as f64 * 0.0254;
                if valid_dpi(dx) && valid_dpi(dy) {
                    return Some((dx, dy));
                }
            }
            return None;
        }
        if name == b"IEND" || name == b"IDAT" {
            break;
        }
        offset = payload_end + 4;
    }
    None
}

fn parse_bmp_dpi(data: &[u8]) -> Option<(f64, f64)> {
    let mut fh = 0usize;
    while fh + 14 <= data.len() && (&data[fh..fh + 2] == b"BA") {
        fh += 14;
    }
    if fh + 54 > data.len() || (&data[fh..fh + 2] != b"BM" && &data[fh..fh + 2] != b"CI") {
        return None;
    }
    let header_size = u32::from_le_bytes(data[fh + 14..fh + 18].try_into().ok()?);
    if header_size < 40 {
        return None;
    }
    let xpels = i32::from_le_bytes(data[fh + 38..fh + 42].try_into().ok()?);
    let ypels = i32::from_le_bytes(data[fh + 42..fh + 46].try_into().ok()?);
    if xpels <= 0 || ypels <= 0 {
        return None;
    }
    let dx = xpels as f64 * 0.0254;
    let dy = ypels as f64 * 0.0254;
    if valid_dpi(dx) && valid_dpi(dy) { Some((dx, dy)) } else { None }
}

fn parse_jpeg_dpi(data: &[u8]) -> Option<(f64, f64)> {
    if !data.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut jfif_dpi: Option<(f64, f64)> = None;
    let mut exif_dpi: Option<(f64, f64)> = None;
    let mut i = 2usize;
    while i + 4 <= data.len() {
        while i < data.len() && data[i] != 0xff {
            i += 1;
        }
        while i < data.len() && data[i] == 0xff {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xd9 || marker == 0xda {
            break;
        }
        if marker == 0x00 || (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        let payload = &data[i + 2..i + seg_len];
        if marker == 0xe0 && payload.len() >= 12 && payload.starts_with(b"JFIF\0") && jfif_dpi.is_none() {
            let units = payload[7];
            let xd = u16::from_be_bytes([payload[8], payload[9]]) as f64;
            let yd = u16::from_be_bytes([payload[10], payload[11]]) as f64;
            let dpi = match units {
                1 => Some((xd, yd)),
                2 => Some((xd * 2.54, yd * 2.54)),
                _ => None,
            };
            if let Some((dx, dy)) = dpi {
                if valid_dpi(dx) && valid_dpi(dy) {
                    jfif_dpi = Some((dx, dy));
                }
            }
        } else if marker == 0xe1 && payload.len() >= 14 && payload.starts_with(b"Exif\0\0") && exif_dpi.is_none() {
            exif_dpi = parse_tiff_dpi(&payload[6..]);
        }
        i += seg_len;
    }
    exif_dpi.or(jfif_dpi)
}

/// Extract embedded physical DPI `(dpi_x, dpi_y)` from PNG (`pHYs`), JPEG (EXIF/JFIF), TIFF, or BMP headers.
pub fn extract_image_dpi(encoded: &[u8]) -> Option<(f64, f64)> {
    parse_png_dpi(encoded)
        .or_else(|| parse_jpeg_dpi(encoded))
        .or_else(|| parse_tiff_dpi(encoded))
        .or_else(|| parse_bmp_dpi(encoded))
}

/// Compute physical size in points for an encoded raster image, using embedded DPI or 96 DPI fallback.
pub fn resolve_image_physical_size_pt(encoded: &[u8], width: usize, height: usize) -> (f64, f64) {
    let (dx, dy) = extract_image_dpi(encoded).unwrap_or((DEFAULT_RASTER_DPI, DEFAULT_RASTER_DPI));
    physical_size_pt_from_pixels(width, height, dx, dy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitmap_codecs::encode_png_with_dpi;

    #[test]
    fn extracts_png_phys_and_resolves_physical_size_in_mm() {
        // 1016 px at 600 DPI = 43.01 mm (~121.92 pt)
        let bgra = vec![255u8; 4 * 4 * 4];
        let png = encode_png_with_dpi(4, 4, &bgra, true, 600.0, 600.0).unwrap();
        let (dx, dy) = extract_image_dpi(&png).expect("pHYs DPI should be parsed");
        assert!((dx - 600.0).abs() < 0.1);
        assert!((dy - 600.0).abs() < 0.1);

        let (w_pt, _) = resolve_image_physical_size_pt(&png, 1016, 1016);
        let w_mm = w_pt * MM_PER_INCH / POINTS_PER_INCH;
        assert!((w_mm - 43.01).abs() < 0.05, "expected ~43mm, got {w_mm}");
    }

    #[test]
    fn extracts_jfif_and_bmp_dpi_with_96_dpi_fallback() {
        let jfif = [
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00,
            0x01, 0x01, 0x01, 0x01, 0x2c, 0x01, 0x2c, 0x00, 0x00, 0xff, 0xd9,
        ];
        assert_eq!(extract_image_dpi(&jfif), Some((300.0, 300.0)));

        let mut bmp = vec![0u8; 54];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[38..42].copy_from_slice(&11811i32.to_le_bytes()); // ~300 DPI
        bmp[42..46].copy_from_slice(&11811i32.to_le_bytes());
        let (dx, dy) = extract_image_dpi(&bmp).expect("BMP DPI");
        assert!((dx - 300.0).abs() < 0.1 && (dy - 300.0).abs() < 0.1);

        let (fw, fh) = resolve_image_physical_size_pt(&[], 96, 192);
        assert!((fw - 72.0).abs() < 1e-6 && (fh - 144.0).abs() < 1e-6);
    }
}
