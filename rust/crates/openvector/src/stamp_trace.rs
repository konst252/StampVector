//! Stamp-oriented monochrome preprocessing, region composition, and vector merging.
//!
//! Converts grayscale/color/transparent artwork to opaque black and white pixels.
//! Foreground is black. Supports speckle removal (with optional detail protection),
//! adaptive thresholding, noise reduction, contrast/sharpness, broken-line repair,
//! fast O(W*H) circular thickness dilation/erosion, binary contour smoothing,
//! per-region overrides, and merging traced geometries without losing letter holes.

use crate::bitmap_codecs::encode_png_with_dpi;
use crate::bitmap_raster::{rasterize_paths, FillRule, PathCommand, RasterInput, RasterPath};
use crate::contour_fitting::{Cubic, FitRegion, FittedGeometry};
use crate::export_options::Layout;
use crate::fitting::FitNode;
use crate::image_document::DocumentObserver;
use crate::potrace::{trace_binary_potrace, trace_binary_potrace_guided, LumaEdgeGuide, PotraceConfig};
use crate::vector_output::{
    read_vector_output, walk_vector_output, VectorOutputError, VectorOutputInput, VectorWriter,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThresholdOptions {
    /// Pixels with luminance <= threshold become black.
    pub threshold: u8,
    /// Remove 8-connected black components smaller than this many pixels.
    /// Zero or 1 disables speckle removal.
    pub minimum_component_pixels: usize,
    /// Reverse foreground/background polarity after thresholding.
    pub invert: bool,
}

impl Default for ThresholdOptions {
    fn default() -> Self {
        Self { threshold: 128, minimum_component_pixels: 0, invert: false }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryImage {
    pub width: usize,
    pub height: usize,
    /// Opaque BGRA pixels; each pixel is exactly black or white.
    pub bgra: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct StampTraceOptions {
    pub threshold: u8,
    pub minimum_component_pixels: usize,
    pub invert: bool,
    /// Positive values thicken, negative values thin, zero preserves width.
    pub thickness_pixels: i32,
    /// Normalize stroke thickness across lettering (`0` = off, `-1` = auto median, `2..=32` = target px).
    pub uniform_stroke_width: i32,
    /// Protect small punctuation/serif components near larger foreground strokes.
    pub preserve_small_details: bool,
    /// Local mean adaptive thresholding for uneven background illumination.
    pub adaptive_threshold: bool,
    /// Odd neighborhood size in pixels for adaptive threshold (5..=151).
    pub adaptive_block_size: usize,
    /// Offset subtracted from local mean in adaptive mode (-60..=60).
    pub adaptive_bias: i32,
    /// Pre-threshold 3x3 median noise suppression passes (0..=3).
    pub denoise: u8,
    /// Contrast adjustment (-100..=100, 0 = off).
    pub contrast: i32,
    /// Unsharp-mask sharpening strength (0..=100, 0 = off).
    pub sharpness: i32,
    /// Morphological closing radius (0..=4 px) to bridge broken/faded strokes.
    pub repair_lines: i32,
    /// Corner-preserving majority smoothing passes (0..=3) on the binary mask.
    pub contour_smoothing: u8,
}

impl Default for StampTraceOptions {
    fn default() -> Self {
        Self {
            threshold: 128,
            minimum_component_pixels: 0,
            invert: false,
            thickness_pixels: 0,
            uniform_stroke_width: 0,
            preserve_small_details: false,
            adaptive_threshold: false,
            adaptive_block_size: 31,
            adaptive_bias: 10,
            denoise: 0,
            contrast: 0,
            sharpness: 0,
            repair_lines: 0,
            contour_smoothing: 0,
        }
    }
}

impl StampTraceOptions {
    pub fn from_json(settings: &Value) -> Self {
        let def = Self::default();
        let block = settings["stampAdaptiveBlockSize"]
            .as_u64()
            .unwrap_or(def.adaptive_block_size as u64)
            .clamp(5, 151) as usize;
        Self {
            threshold: settings["stampThreshold"].as_i64().unwrap_or(def.threshold as i64).clamp(0, 255) as u8,
            minimum_component_pixels: settings["stampMinimumPixels"]
                .as_u64()
                .unwrap_or(def.minimum_component_pixels as u64)
                .min(1_000_000) as usize,
            invert: settings["stampInvert"].as_bool().unwrap_or(def.invert),
            thickness_pixels: settings["stampThicknessPixels"].as_i64().unwrap_or(def.thickness_pixels as i64).clamp(-32, 32) as i32,
            uniform_stroke_width: settings["stampUniformStrokeWidth"].as_i64().unwrap_or(def.uniform_stroke_width as i64).clamp(-1, 32) as i32,
            preserve_small_details: settings["stampPreserveDetails"].as_bool().unwrap_or(def.preserve_small_details),
            adaptive_threshold: settings["stampAdaptive"].as_bool().unwrap_or(def.adaptive_threshold),
            adaptive_block_size: if block % 2 == 0 { block + 1 } else { block },
            adaptive_bias: settings["stampAdaptiveBias"].as_i64().unwrap_or(def.adaptive_bias as i64).clamp(-60, 60) as i32,
            denoise: settings["stampDenoise"].as_u64().unwrap_or(def.denoise as u64).min(3) as u8,
            contrast: settings["stampContrast"].as_i64().unwrap_or(def.contrast as i64).clamp(-100, 100) as i32,
            sharpness: settings["stampSharpness"].as_i64().unwrap_or(def.sharpness as i64).clamp(0, 100) as i32,
            repair_lines: settings["stampRepairLines"].as_i64().unwrap_or(def.repair_lines as i64).clamp(0, 4) as i32,
            contour_smoothing: settings["stampContourSmoothing"].as_u64().unwrap_or(def.contour_smoothing as u64).min(3) as u8,
        }
    }
}

/// Geometric selection shape for an independent processing region.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RegionShape {
    #[default]
    Rect,
    Lasso,
    Polygon,
}

/// Mirror symmetry mode inside a stamp region (source half -> target half).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SymmetryMode {
    LeftToRight,
    RightToLeft,
    TopToBottom,
    BottomToTop,
}

/// Standard stamp ink color presets: `(rgb, hex, Russian display name)`.
pub const DEFAULT_STAMP_COLORS: [([u8; 3], &str, &str); 5] = [
    ([0x00, 0x00, 0x00], "#000000", "Чёрный"),
    ([0x1D, 0x4E, 0xD8], "#1D4ED8", "Синий"),
    ([0x6D, 0x28, 0xD9], "#6D28D9", "Фиолетовый"),
    ([0xDC, 0x26, 0x26], "#DC2626", "Красный"),
    ([0x15, 0x80, 0x3D], "#15803D", "Зелёный"),
];

/// Parse `#RRGGBB` or `RRGGBB` into `[r, g, b]`.
pub fn parse_hex_rgb(raw: &str) -> Option<[u8; 3]> {
    let trimmed = raw.trim().trim_start_matches('#');
    if trimmed.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&trimmed[0..2], 16).ok()?;
    let g = u8::from_str_radix(&trimmed[2..4], 16).ok()?;
    let b = u8::from_str_radix(&trimmed[4..6], 16).ok()?;
    Some([r, g, b])
}

/// Format `[r, g, b]` as uppercase `#RRGGBB`.
pub fn format_rgb_hex(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

/// Independent processing region in source pixel coordinates.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StampRegion {
    pub id: u64,
    pub name: String,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    #[serde(default)]
    pub shape: RegionShape,
    #[serde(default)]
    pub polygon: Vec<[f64; 2]>,
    pub options: StampTraceOptions,
    #[serde(default)]
    pub alphamax: Option<f64>,
    #[serde(default)]
    pub opttolerance: Option<f64>,
    #[serde(default)]
    pub smooth_max_step: Option<f64>,
    #[serde(default)]
    pub subpixel_snap: Option<bool>,
    pub smoothness: Option<i32>,
    pub curve_complexity: Option<i32>,
    pub detect_corners: Option<bool>,
    #[serde(default)]
    pub straighten_hv: bool,
    #[serde(default)]
    pub rotation_deg: f64,
    #[serde(default)]
    pub pivot: Option<[f64; 2]>,
    #[serde(default)]
    pub symmetry: Option<SymmetryMode>,
    #[serde(default)]
    pub symmetry_axis: Option<f64>,
}

impl StampRegion {
    /// Construct a polygon/lasso region computing its integer bounding box clamped to `(img_w, img_h)`.
    pub fn from_polygon(
        id: u64,
        name: String,
        shape: RegionShape,
        polygon: Vec<[f64; 2]>,
        options: StampTraceOptions,
        img_w: usize,
        img_h: usize,
    ) -> Option<Self> {
        if polygon.len() < 3 || img_w == 0 || img_h == 0 {
            return None;
        }
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &[px, py] in &polygon {
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
        }
        let x0 = min_x.floor().clamp(0.0, img_w as f64) as usize;
        let y0 = min_y.floor().clamp(0.0, img_h as f64) as usize;
        let x1 = max_x.ceil().clamp(0.0, img_w as f64) as usize;
        let y1 = max_y.ceil().clamp(0.0, img_h as f64) as usize;
        let w = x1.saturating_sub(x0);
        let h = y1.saturating_sub(y0);
        if w < 4 || h < 4 {
            return None;
        }
        Some(Self {
            id,
            name,
            x: x0,
            y: y0,
            width: w,
            height: h,
            shape,
            polygon,
            options,
            alphamax: None,
            opttolerance: None,
            smooth_max_step: None,
            subpixel_snap: None,
            smoothness: None,
            curve_complexity: None,
            detect_corners: None,
            straighten_hv: false,
            rotation_deg: 0.0,
            pivot: None,
            symmetry: None,
            symmetry_axis: None,
        })
    }

    /// Bounding center of this region in source coordinates.
    pub fn center(&self) -> [f64; 2] {
        [
            self.x as f64 + self.width as f64 * 0.5,
            self.y as f64 + self.height as f64 * 0.5,
        ]
    }

    /// Rotation pivot (custom group pivot if set, otherwise region center).
    pub fn effective_pivot(&self) -> [f64; 2] {
        self.pivot.unwrap_or_else(|| self.center())
    }

    /// Exact point containment in source image coordinates (polygon-aware).
    pub fn contains_point(&self, px: f64, py: f64) -> bool {
        if px < self.x as f64
            || py < self.y as f64
            || px > (self.x + self.width) as f64
            || py > (self.y + self.height) as f64
        {
            return false;
        }
        if self.polygon.len() < 3 {
            return true;
        }
        point_in_polygon(&self.polygon, px, py)
    }

    /// Exact pixel-center containment in source pixel coordinates (polygon-aware).
    pub fn contains_pixel(&self, x: usize, y: usize) -> bool {
        if x < self.x || x >= self.x + self.width || y < self.y || y >= self.y + self.height {
            return false;
        }
        if self.polygon.len() < 3 {
            return true;
        }
        point_in_polygon(&self.polygon, x as f64 + 0.5, y as f64 + 0.5)
    }
}

fn point_in_polygon(poly: &[[f64; 2]], px: f64, py: f64) -> bool {
    let n = poly.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let [xi, yi] = poly[i];
        let [xj, yj] = poly[j];
        if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Vector curve fitting parameters shared across stamp mode and CLI (Potrace-aligned).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct StampVectorOptions {
    /// Potrace corner smoothing threshold in [0.0, 1.334] (Inkscape default 1.00).
    pub alphamax: f64,
    /// Only apply full `alphamax` to corners whose shorter leg <= `smooth_max_step` px (0 = all).
    pub smooth_max_step: f64,
    /// Snap Potrace polygon vertices to continuous grayscale edge (`L == threshold`).
    pub subpixel_snap: bool,
    /// Potrace curve optimization tolerance in [0.0, 1.0] (Inkscape default 0.20).
    pub opttolerance: f64,
    pub smoothness: i32,
    pub curve_complexity: i32,
    pub detect_corners: bool,
    pub smoothing_anti_alias: bool,
}

impl Default for StampVectorOptions {
    fn default() -> Self {
        Self {
            alphamax: 1.0,
            smooth_max_step: 0.0,
            subpixel_snap: false,
            opttolerance: 0.2,
            smoothness: 4,
            curve_complexity: 8,
            detect_corners: true,
            smoothing_anti_alias: false,
        }
    }
}

/// Fast 1-byte-per-pixel mask preparation from precomputed white-composited luminance.
pub fn prepare_mask_from_luma(
    width: usize,
    height: usize,
    source_lum: &[u8],
    options: StampTraceOptions,
) -> Result<Vec<bool>, String> {
    prepare_luma_and_mask(width, height, source_lum, options).map(|(_, mask)| mask)
}

fn prepare_luma_and_mask(
    width: usize,
    height: usize,
    source_lum: &[u8],
    options: StampTraceOptions,
) -> Result<(Option<Vec<u8>>, Vec<bool>), String> {
    if width == 0 || height == 0 || width.checked_mul(height) != Some(source_lum.len()) {
        return Err("Stamp preprocessing requires one luminance byte per pixel.".into());
    }
    if options.thickness_pixels.unsigned_abs() > 32 {
        return Err("Stamp thickness correction is limited to 32 source pixels.".into());
    }

    let mut owned_lum: Option<Vec<u8>> = None;
    if options.contrast != 0 || options.denoise > 0 || options.sharpness > 0 {
        let mut lum = source_lum.to_vec();
        if options.contrast != 0 {
            apply_contrast(&mut lum, options.contrast);
        }
        if options.denoise > 0 {
            apply_median_denoise(&mut lum, width, height, options.denoise.min(3));
        }
        if options.sharpness > 0 {
            apply_sharpen(&mut lum, width, height, options.sharpness.clamp(0, 100));
        }
        owned_lum = Some(lum);
    }
    let lum_ref = owned_lum.as_deref().unwrap_or(source_lum);

    let mut black = if options.adaptive_threshold {
        adaptive_threshold_mask(lum_ref, width, height, options)
    } else if options.invert {
        lum_ref.iter().map(|&v| v > options.threshold).collect()
    } else {
        lum_ref.iter().map(|&v| v <= options.threshold).collect()
    };

    if options.adaptive_threshold && options.invert {
        for value in &mut black {
            *value = !*value;
        }
    }

    if options.repair_lines > 0 {
        let radius = options.repair_lines.clamp(0, 4);
        morph_dilate_in_place(&mut black, width, height, radius);
        morph_erode_in_place(&mut black, width, height, radius);
    }

    if options.minimum_component_pixels > 1 {
        remove_small_components(
            &mut black,
            width,
            height,
            options.minimum_component_pixels,
            options.preserve_small_details,
        );
    }

    if options.uniform_stroke_width != 0 {
        equalize_stroke_width(&mut black, width, height, options.uniform_stroke_width);
    }

    if options.thickness_pixels > 0 {
        morph_dilate_in_place(&mut black, width, height, options.thickness_pixels);
    } else if options.thickness_pixels < 0 {
        morph_erode_in_place(&mut black, width, height, -options.thickness_pixels);
    }

    if options.contour_smoothing > 0 {
        smooth_binary_mask(&mut black, width, height, options.contour_smoothing.min(3));
    }

    Ok((owned_lum, black))
}

/// Complete monochrome preparation pipeline used immediately before tracing.
pub fn prepare_stamp_bgra(
    width: usize,
    height: usize,
    bgra: &[u8],
    options: StampTraceOptions,
) -> Result<BinaryImage, String> {
    if width == 0 || height == 0 || width.checked_mul(height) != Some(bgra.len() / 4) || bgra.len() % 4 != 0 {
        return Err("Stamp preprocessing requires exactly one BGRA pixel per image position.".into());
    }
    let lum = luminance_composited_on_white(bgra);
    let black = prepare_mask_from_luma(width, height, &lum, options)?;
    Ok(mask_to_binary_image(width, height, &black))
}

/// Composite base and per-region stamp masks directly on 1-byte luminance.
pub fn prepare_mask_from_luma_with_regions(
    width: usize,
    height: usize,
    source_lum: &[u8],
    base: StampTraceOptions,
    regions: &[StampRegion],
) -> Result<Vec<bool>, String> {
    let (_, mask, _) = prepare_composite_with_regions(width, height, source_lum, base, regions, false)?;
    Ok(mask)
}

fn prepare_composite_with_regions(
    width: usize,
    height: usize,
    source_lum: &[u8],
    base: StampTraceOptions,
    regions: &[StampRegion],
    collect_filtered_lums: bool,
) -> Result<(Option<Vec<u8>>, Vec<bool>, Vec<Option<Vec<u8>>>), String> {
    let (base_filtered_lum, mut black) = prepare_luma_and_mask(width, height, source_lum, base)?;
    let mut region_lums: Vec<Option<Vec<u8>>> = if collect_filtered_lums {
        Vec::with_capacity(regions.len())
    } else {
        Vec::new()
    };

    for region in regions {
        let rx0 = region.x.min(width);
        let ry0 = region.y.min(height);
        let rx1 = region.x.saturating_add(region.width).min(width);
        let ry1 = region.y.saturating_add(region.height).min(height);
        if rx1 <= rx0 || ry1 <= ry0 {
            if collect_filtered_lums {
                region_lums.push(None);
            }
            continue;
        }
        const PAD: usize = 36;
        let px0 = rx0.saturating_sub(PAD);
        let py0 = ry0.saturating_sub(PAD);
        let px1 = (rx1 + PAD).min(width);
        let py1 = (ry1 + PAD).min(height);
        let pw = px1 - px0;
        let ph = py1 - py0;
        let mut crop = Vec::with_capacity(pw * ph);
        for y in py0..py1 {
            crop.extend_from_slice(&source_lum[y * width + px0..y * width + px1]);
        }
        let (filtered_crop, processed) = prepare_luma_and_mask(pw, ph, &crop, region.options)?;
        let inner_x = rx0 - px0;
        let inner_y = ry0 - py0;
        let rw = rx1 - rx0;
        let rh = ry1 - ry0;
        for row in 0..rh {
            let py = ry0 + row;
            let src_row = (inner_y + row) * pw + inner_x;
            let dst_row = py * width + rx0;
            if region.polygon.len() < 3 {
                black[dst_row..dst_row + rw].copy_from_slice(&processed[src_row..src_row + rw]);
            } else {
                for col in 0..rw {
                    if region.contains_pixel(rx0 + col, py) {
                        black[dst_row + col] = processed[src_row + col];
                    }
                }
            }
        }
        if let Some(sym) = region.symmetry {
            apply_symmetry_to_mask(&mut black, width, height, region, sym);
        }
        if collect_filtered_lums {
            let extracted_lum = filtered_crop.map(|fc| {
                let mut region_lum = Vec::with_capacity(rw * rh);
                for row in 0..rh {
                    let src_start = (inner_y + row) * pw + inner_x;
                    region_lum.extend_from_slice(&fc[src_start..src_start + rw]);
                }
                region_lum
            });
            region_lums.push(extracted_lum);
        }
    }

    Ok((if collect_filtered_lums { base_filtered_lum } else { None }, black, region_lums))
}

/// Composite base stamp preprocessing with independent local regions.
/// Each region is processed from the retained original pixels with context padding
/// so filters and thickness adjustments have no border artifacts.
pub fn prepare_stamp_with_regions(
    width: usize,
    height: usize,
    bgra: &[u8],
    base: StampTraceOptions,
    regions: &[StampRegion],
) -> Result<BinaryImage, String> {
    if width == 0 || height == 0 || width.checked_mul(height) != Some(bgra.len() / 4) || bgra.len() % 4 != 0 {
        return Err("Stamp preprocessing requires exactly one BGRA pixel per image position.".into());
    }
    let lum = luminance_composited_on_white(bgra);
    let black = prepare_mask_from_luma_with_regions(width, height, &lum, base, regions)?;
    Ok(mask_to_binary_image(width, height, &black))
}

/// Convert BGRA artwork into a strict black/white image.
///
/// Luminance uses integer Rec. 601 weights. Transparency is composited onto
/// white before thresholding, avoiding transparent black pixels becoming ink.
pub fn threshold_bgra(
    width: usize,
    height: usize,
    bgra: &[u8],
    options: ThresholdOptions,
) -> Result<BinaryImage, String> {
    prepare_stamp_bgra(
        width,
        height,
        bgra,
        StampTraceOptions {
            threshold: options.threshold,
            minimum_component_pixels: options.minimum_component_pixels,
            invert: options.invert,
            ..StampTraceOptions::default()
        },
    )
}

/// Expand or contract black foreground regions by a circular pixel radius.
///
/// Positive values thicken strokes; negative values thin them. Zero returns
/// an exact copy. Uses O(W*H) exact squared Euclidean distance transform.
pub fn adjust_thickness(image: &BinaryImage, radius: i32) -> Result<BinaryImage, String> {
    let width = image.width;
    let height = image.height;
    if width == 0 || height == 0 || width.checked_mul(height) != Some(image.bgra.len() / 4) || image.bgra.len() % 4 != 0 {
        return Err("Stamp thickness correction requires a valid binary image.".into());
    }
    if radius == 0 {
        return Ok(image.clone());
    }
    if radius.unsigned_abs() > 32 {
        return Err("Stamp thickness correction is limited to 32 source pixels.".into());
    }
    let mut black: Vec<bool> = image.bgra.chunks_exact(4).map(|p| p[0] < 128).collect();
    if radius > 0 {
        morph_dilate_in_place(&mut black, width, height, radius);
    } else {
        morph_erode_in_place(&mut black, width, height, -radius);
    }
    Ok(mask_to_binary_image(width, height, &black))
}

fn potrace_config_for(vector_options: StampVectorOptions) -> PotraceConfig {
    let alphamax = if vector_options.detect_corners {
        vector_options.alphamax.clamp(0.0, 1.334)
    } else {
        1.334
    };
    let opttolerance = vector_options.opttolerance.clamp(0.0, 1.0);
    PotraceConfig {
        turdsize: 0,
        alphamax,
        smooth_max_step: vector_options.smooth_max_step.clamp(0.0, 64.0),
        opticurve: opttolerance > 0.0,
        opttolerance,
    }
}

/// Trace a preprocessed binary BGRA image into `FittedGeometry` using the fast
/// pure-Rust Potrace engine (Inkscape-compatible corner smoothing & optimization).
pub fn trace_binary_bgra(
    width: usize,
    height: usize,
    bgra: &[u8],
    vector_options: StampVectorOptions,
    _observer: Option<&mut DocumentObserver<'_>>,
) -> Result<FittedGeometry, String> {
    if width == 0 || height == 0 || bgra.len() != width * height * 4 {
        return Err("Некорректный размер растра для трассировки.".into());
    }
    let black: Vec<bool> = bgra.chunks_exact(4).map(|pixel| pixel[0] < 128).collect();
    trace_binary_potrace(width, height, &black, potrace_config_for(vector_options))
}

/// Fast trace directly from precomputed 1-byte luminance without building a 4x BGRA buffer.
pub fn trace_luma_with_regions(
    width: usize,
    height: usize,
    source_lum: &[u8],
    base: StampTraceOptions,
    base_vector: StampVectorOptions,
    regions: &[StampRegion],
) -> Result<(Vec<bool>, FittedGeometry), String> {
    let (base_filtered_lum, composite_mask, region_lums) =
        prepare_composite_with_regions(width, height, source_lum, base, regions, true)?;

    let guide_lum = base_filtered_lum.as_deref().unwrap_or(source_lum);
    let geometry = trace_mask_with_regions(
        width,
        height,
        guide_lum,
        source_lum,
        base,
        &composite_mask,
        base_vector,
        regions,
        &region_lums,
    )?;
    Ok((composite_mask, geometry))
}

fn can_subpixel_snap(trace_opts: StampTraceOptions, vec_opts: StampVectorOptions) -> bool {
    vec_opts.subpixel_snap
        && trace_opts.thickness_pixels == 0
        && trace_opts.uniform_stroke_width == 0
        && !trace_opts.adaptive_threshold
        && trace_opts.repair_lines == 0
}

fn trace_mask_with_regions(
    width: usize,
    height: usize,
    base_guide_lum: &[u8],
    raw_source_lum: &[u8],
    base: StampTraceOptions,
    composite_mask: &[bool],
    base_vector: StampVectorOptions,
    regions: &[StampRegion],
    region_filtered_lums: &[Option<Vec<u8>>],
) -> Result<FittedGeometry, String> {
    let base_snap = can_subpixel_snap(base, base_vector);
    let base_guide = base_snap.then_some(LumaEdgeGuide {
        width,
        height,
        lum: base_guide_lum,
        threshold: base.threshold,
    });

    // Regions with ONLY raster adjustments (threshold, contrast, denoise, sharpness, thickness,
    // uniform stroke, invert, symmetry) already blend seamlessly into `composite_mask`.
    // Splitting Potrace is restricted to regions with vector-stage modifications so we avoid cut seams.
    let vec_regions: Vec<(usize, &StampRegion)> = regions
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            let rx1 = r.x.saturating_add(r.width).min(width);
            let ry1 = r.y.saturating_add(r.height).min(height);
            rx1 > r.x.min(width)
                && ry1 > r.y.min(height)
                && (r.alphamax.is_some()
                    || r.opttolerance.is_some()
                    || r.smooth_max_step.is_some()
                    || r.subpixel_snap.is_some()
                    || r.smoothness.is_some()
                    || r.curve_complexity.is_some()
                    || r.detect_corners.is_some()
                    || r.straighten_hv
                    || r.rotation_deg.abs() > 1e-4)
        })
        .collect();

    let mut base_geo = trace_binary_potrace_guided(
        width,
        height,
        composite_mask,
        potrace_config_for(base_vector),
        base_guide,
    )?;

    if vec_regions.is_empty() {
        return Ok(base_geo);
    }

    let mut cut_fallback_regions: Vec<(usize, &StampRegion)> = Vec::new();
    for &(reg_idx, r) in &vec_regions {
        let matched = collect_interior_regions(&base_geo, r);
        if matched.is_empty() {
            cut_fallback_regions.push((reg_idx, r));
            continue;
        }
        let has_fit_overrides = r.alphamax.is_some()
            || r.opttolerance.is_some()
            || r.smooth_max_step.is_some()
            || r.subpixel_snap.is_some()
            || r.smoothness.is_some()
            || r.curve_complexity.is_some()
            || r.detect_corners.is_some();
        if has_fit_overrides && !r.straighten_hv {
            let mut region_vec = StampVectorOptions {
                alphamax: r.alphamax.unwrap_or(base_vector.alphamax),
                smooth_max_step: r.smooth_max_step.unwrap_or(base_vector.smooth_max_step),
                subpixel_snap: r.subpixel_snap.unwrap_or(base_vector.subpixel_snap),
                opttolerance: r.opttolerance.unwrap_or(base_vector.opttolerance),
                smoothness: r.smoothness.unwrap_or(base_vector.smoothness),
                curve_complexity: r.curve_complexity.unwrap_or(base_vector.curve_complexity),
                detect_corners: r.detect_corners.unwrap_or(base_vector.detect_corners),
                smoothing_anti_alias: base_vector.smoothing_anti_alias,
            };
            let filtered_slice = region_filtered_lums.get(reg_idx).and_then(|v| v.as_deref());
            refit_interior_regions_in_place(
                &mut base_geo,
                &matched,
                width,
                height,
                composite_mask,
                raw_source_lum,
                r,
                filtered_slice,
                &mut region_vec,
            );
        }
        if r.straighten_hv {
            straighten_fitted_regions(&mut base_geo, Some(&matched));
        }
        if r.rotation_deg.abs() > 1e-4 {
            rotate_fitted_regions(&mut base_geo, &matched, r.effective_pivot(), r.rotation_deg);
        }
    }

    if cut_fallback_regions.is_empty() {
        return Ok(base_geo);
    }

    // Rare fallback when ink bridges across the selection border (no closed contour strictly inside).
    // Check whether the region actually has black/white transitions inside; solid ink with zero
    // boundary crossings needs no split.
    let mut active_fallbacks: Vec<(usize, &StampRegion)> = Vec::new();
    for &(reg_idx, r) in &cut_fallback_regions {
        let rx0 = r.x.min(width);
        let ry0 = r.y.min(height);
        let rx1 = r.x.saturating_add(r.width).min(width);
        let ry1 = r.y.saturating_add(r.height).min(height);
        let mut saw_ink = false;
        let mut saw_bg = false;
        for y in ry0..ry1 {
            for x in rx0..rx1 {
                if r.contains_pixel(x, y) {
                    if composite_mask[y * width + x] {
                        saw_ink = true;
                    } else {
                        saw_bg = true;
                    }
                    if saw_ink && saw_bg {
                        break;
                    }
                }
            }
            if saw_ink && saw_bg {
                break;
            }
        }
        if saw_ink && saw_bg {
            active_fallbacks.push((reg_idx, r));
        }
    }
    if active_fallbacks.is_empty() {
        return Ok(base_geo);
    }

    let mut owner: Vec<Option<usize>> = vec![None; width * height];
    let mut base_mask = composite_mask.to_vec();
    for &(reg_idx, r) in &active_fallbacks {
        let rx0 = r.x.min(width);
        let ry0 = r.y.min(height);
        let rx1 = r.x.saturating_add(r.width).min(width);
        let ry1 = r.y.saturating_add(r.height).min(height);
        for y in ry0..ry1 {
            for x in rx0..rx1 {
                if r.contains_pixel(x, y) {
                    let idx = y * width + x;
                    owner[idx] = Some(reg_idx);
                    base_mask[idx] = false;
                }
            }
        }
    }

    let mut parts: Vec<(FittedGeometry, f64, f64)> = Vec::new();
    if base_mask.iter().any(|&v| v) {
        let mut split_base = trace_binary_potrace_guided(
            width,
            height,
            &base_mask,
            potrace_config_for(base_vector),
            base_guide,
        )?;
        // Preserve in-place edits made by non-fallback vec_regions on the remaining contours.
        for &(_, r) in &vec_regions {
            if active_fallbacks.iter().any(|&(_, fr)| std::ptr::eq(fr, r)) {
                continue;
            }
            let matched = collect_interior_regions(&split_base, r);
            if !matched.is_empty() {
                if r.straighten_hv {
                    straighten_fitted_regions(&mut split_base, Some(&matched));
                }
                if r.rotation_deg.abs() > 1e-4 {
                    rotate_fitted_regions(&mut split_base, &matched, r.effective_pivot(), r.rotation_deg);
                }
            }
        }
        parts.push((split_base, 0.0, 0.0));
    }

    const PAD: usize = 2;
    for &(reg_idx, r) in &active_fallbacks {
        let rx0 = r.x.min(width);
        let ry0 = r.y.min(height);
        let rx1 = r.x.saturating_add(r.width).min(width);
        let ry1 = r.y.saturating_add(r.height).min(height);
        let rw = rx1 - rx0;
        let rh = ry1 - ry0;
        let cw = rw + PAD * 2;
        let ch = rh + PAD * 2;
        let mut canvas = vec![false; cw * ch];
        let mut crop_lum = vec![255u8; cw * ch];
        let mut has_ink = false;
        let filtered_slice = region_filtered_lums.get(reg_idx).and_then(|v| v.as_deref());
        for row in 0..rh {
            for col in 0..rw {
                let src_idx = (ry0 + row) * width + (rx0 + col);
                if owner[src_idx] != Some(reg_idx) {
                    continue;
                }
                let dst_idx = (row + PAD) * cw + (col + PAD);
                crop_lum[dst_idx] = filtered_slice
                    .map(|fl| fl[row * rw + col])
                    .unwrap_or(raw_source_lum[src_idx]);
                if composite_mask[src_idx] {
                    has_ink = true;
                    canvas[dst_idx] = true;
                }
            }
        }
        if !has_ink {
            continue;
        }
        let mut region_vec = StampVectorOptions {
            alphamax: r.alphamax.unwrap_or(base_vector.alphamax),
            smooth_max_step: r.smooth_max_step.unwrap_or(base_vector.smooth_max_step),
            subpixel_snap: r.subpixel_snap.unwrap_or(base_vector.subpixel_snap),
            opttolerance: r.opttolerance.unwrap_or(base_vector.opttolerance),
            smoothness: r.smoothness.unwrap_or(base_vector.smoothness),
            curve_complexity: r.curve_complexity.unwrap_or(base_vector.curve_complexity),
            detect_corners: r.detect_corners.unwrap_or(base_vector.detect_corners),
            smoothing_anti_alias: base_vector.smoothing_anti_alias,
        };
        if r.straighten_hv {
            region_vec.alphamax = 0.0;
            region_vec.opttolerance = 0.0;
            region_vec.detect_corners = true;
            region_vec.subpixel_snap = false;
        }
        let region_guide = can_subpixel_snap(r.options, region_vec).then_some(LumaEdgeGuide {
            width: cw,
            height: ch,
            lum: &crop_lum,
            threshold: r.options.threshold,
        });
        let mut geo = trace_binary_potrace_guided(
            cw,
            ch,
            &canvas,
            potrace_config_for(region_vec),
            region_guide,
        )?;
        let shift_x = rx0 as f64 - PAD as f64;
        let shift_y = ry0 as f64 - PAD as f64;
        if r.straighten_hv {
            straighten_fitted_geometry(&mut geo);
        }
        if r.rotation_deg.abs() > 1e-4 {
            let pivot = r.effective_pivot();
            rotate_fitted_geometry(&mut geo, [pivot[0] - shift_x, pivot[1] - shift_y], r.rotation_deg);
        }
        parts.push((geo, shift_x, shift_y));
    }

    if parts.is_empty() {
        return Ok(base_geo);
    }
    merge_fitted_geometries(&parts)
}

fn collect_interior_regions(geometry: &FittedGeometry, r: &StampRegion) -> Vec<usize> {
    let rx0 = r.x as f64 - 4.0;
    let ry0 = r.y as f64 - 4.0;
    let rx1 = (r.x + r.width) as f64 + 4.0;
    let ry1 = (r.y + r.height) as f64 + 4.0;
    let mut matched = Vec::new();
    for (idx, reg) in geometry.regions.iter().enumerate() {
        if reg.contour.is_empty() {
            continue;
        }
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let mut inside_cnt = 0usize;
        for &nid in &reg.contour {
            let Some(n) = geometry.nodes.get(nid) else { continue };
            min_x = min_x.min(n.x);
            min_y = min_y.min(n.y);
            max_x = max_x.max(n.x);
            max_y = max_y.max(n.y);
            if r.contains_point(n.x, n.y) {
                inside_cnt += 1;
            }
        }
        if min_x < rx0 || max_x > rx1 || min_y < ry0 || max_y > ry1 {
            continue;
        }
        let cx = (min_x + max_x) * 0.5;
        let cy = (min_y + max_y) * 0.5;
        if inside_cnt * 100 >= reg.contour.len() * 85 && r.contains_point(cx, cy) {
            matched.push(idx);
        }
    }
    matched
}

#[allow(clippy::too_many_arguments)]
fn refit_interior_regions_in_place(
    geometry: &mut FittedGeometry,
    matched: &[usize],
    width: usize,
    height: usize,
    composite_mask: &[bool],
    raw_source_lum: &[u8],
    r: &StampRegion,
    filtered_slice: Option<&[u8]>,
    region_vec: &mut StampVectorOptions,
) {
    let rx0 = r.x.min(width);
    let ry0 = r.y.min(height);
    let rw = r.width.min(width.saturating_sub(rx0));
    let rh = r.height.min(height.saturating_sub(ry0));
    for &idx in matched {
        let Some(reg) = geometry.regions.get(idx).cloned() else { continue };
        let is_hole = reg.bgra[0] >= 128;
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &nid in &reg.contour {
            if let Some(n) = geometry.nodes.get(nid) {
                min_x = min_x.min(n.x);
                min_y = min_y.min(n.y);
                max_x = max_x.max(n.x);
                max_y = max_y.max(n.y);
            }
        }
        if !min_x.is_finite() {
            continue;
        }
        const PAD: usize = 3;
        let bx0 = (min_x.floor().max(0.0) as usize).saturating_sub(PAD);
        let by0 = (min_y.floor().max(0.0) as usize).saturating_sub(PAD);
        let bx1 = ((max_x.ceil().max(0.0) as usize) + PAD).min(width);
        let by1 = ((max_y.ceil().max(0.0) as usize) + PAD).min(height);
        let bw = bx1.saturating_sub(bx0);
        let bh = by1.saturating_sub(by0);
        if bw < 3 || bh < 3 {
            continue;
        }
        let cw = bw + 4;
        let ch = bh + 4;
        let mut canvas = vec![false; cw * ch];
        let mut crop_lum = vec![255u8; cw * ch];
        let mut any_fg = false;
        for row in 0..bh {
            for col in 0..bw {
                let sx = bx0 + col;
                let sy = by0 + row;
                let px = sx as f64 + 0.5;
                let py = sy as f64 + 0.5;
                // Restrict to pixels inside this contour's immediate bbox + polygon so neighboring cutouts don't leak.
                if !r.contains_point(px, py) {
                    continue;
                }
                let src_idx = sy * width + sx;
                let fg = if is_hole { !composite_mask[src_idx] } else { composite_mask[src_idx] };
                let dst_idx = (row + 2) * cw + (col + 2);
                if fg {
                    canvas[dst_idx] = true;
                    any_fg = true;
                }
                let lum_val = if sx >= rx0 && sx < rx0 + rw && sy >= ry0 && sy < ry0 + rh {
                    filtered_slice
                        .map(|fl| fl[(sy - ry0) * rw + (sx - rx0)])
                        .unwrap_or(raw_source_lum[src_idx])
                } else {
                    raw_source_lum[src_idx]
                };
                crop_lum[dst_idx] = if is_hole { 255 - lum_val } else { lum_val };
            }
        }
        if !any_fg {
            continue;
        }
        let mut eff_opts = r.options;
        if is_hole {
            eff_opts.threshold = 255 - eff_opts.threshold;
        }
        let guide = can_subpixel_snap(eff_opts, *region_vec).then_some(LumaEdgeGuide {
            width: cw,
            height: ch,
            lum: &crop_lum,
            threshold: eff_opts.threshold,
        });
        let Ok(sub_geo) = trace_binary_potrace_guided(cw, ch, &canvas, potrace_config_for(*region_vec), guide) else {
            continue;
        };
        let target_cx = (min_x + max_x) * 0.5 - (bx0 as f64 - 2.0);
        let target_cy = (min_y + max_y) * 0.5 - (by0 as f64 - 2.0);
        let best_sub = sub_geo
            .regions
            .iter()
            .filter(|sr| sr.parent == -1 && !sr.contour.is_empty())
            .min_by(|a, b| {
                let dist = |sr: &FitRegion| -> f64 {
                    let (mut ax, mut ay) = (0.0, 0.0);
                    for &nid in &sr.contour {
                        ax += sub_geo.nodes[nid].x;
                        ay += sub_geo.nodes[nid].y;
                    }
                    ax /= sr.contour.len() as f64;
                    ay /= sr.contour.len() as f64;
                    (ax - target_cx).hypot(ay - target_cy)
                };
                dist(a).partial_cmp(&dist(b)).unwrap_or(std::cmp::Ordering::Equal)
            });
        let Some(src_reg) = best_sub else { continue };
        let dx = bx0 as f64 - 2.0;
        let dy = by0 as f64 - 2.0;
        let node_offset = geometry.nodes.len();
        let cubic_offset = geometry.cubic_storage_slots;
        let mut local_node_map = std::collections::HashMap::new();
        let mut new_contour = Vec::with_capacity(src_reg.contour.len());
        for &nid in &src_reg.contour {
            let n = &sub_geo.nodes[nid];
            let new_nid = geometry.nodes.len();
            local_node_map.insert(nid, new_nid);
            geometry.nodes.push(FitNode { x: n.x + dx, y: n.y + dy, kind: n.kind, cubic: -1 });
            new_contour.push(new_nid);
        }
        let mut max_cubic_used = 0usize;
        let mut added_cubic_indices = std::collections::HashSet::new();
        let neighbor = reg.parent as i64;
        let mut new_edges = Vec::with_capacity(src_reg.edges.len());
        for edge in &src_reg.edges {
            let n0 = *local_node_map.get(&(edge[3] as usize)).unwrap_or(&node_offset) as i64;
            let n1 = *local_node_map.get(&(edge[4] as usize)).unwrap_or(&node_offset) as i64;
            if edge[1] == 1 {
                let old_cid = edge[0] as usize;
                let new_cid = cubic_offset + old_cid;
                max_cubic_used = max_cubic_used.max(old_cid + 1);
                if added_cubic_indices.insert(old_cid) {
                    if let Some(c) = sub_geo.cubics.iter().find(|c| c.index == old_cid) {
                        let mut pts = c.points;
                        for i in [0, 2, 4, 6] {
                            pts[i] += dx;
                            pts[i + 1] += dy;
                        }
                        geometry.cubics.push(Cubic { index: new_cid, points: pts });
                    }
                }
                new_edges.push([new_cid as i64, 1, neighbor, n0, n1, edge[5], edge[6]]);
            } else {
                new_edges.push([edge[0], 0, neighbor, n0, n1, edge[5], edge[6]]);
            }
        }
        geometry.cubic_storage_slots += max_cubic_used;
        geometry.regions[idx].contour = new_contour;
        geometry.regions[idx].edges = new_edges;
    }
    compact_geometry_cubics(geometry);
}

fn compact_geometry_cubics(geometry: &mut FittedGeometry) {
    let old_cubics = std::mem::take(&mut geometry.cubics);
    let mut by_idx: std::collections::HashMap<usize, Cubic> =
        old_cubics.into_iter().map(|c| (c.index, c)).collect();
    let mut used = std::collections::HashMap::<usize, usize>::new();
    for reg in &mut geometry.regions {
        for edge in &mut reg.edges {
            if edge[1] == 1 && edge[0] >= 0 {
                let old_id = edge[0] as usize;
                let next_id = if let Some(&mapped) = used.get(&old_id) {
                    mapped
                } else if let Some(mut c) = by_idx.remove(&old_id) {
                    let mapped = geometry.cubics.len();
                    c.index = mapped;
                    geometry.cubics.push(c);
                    used.insert(old_id, mapped);
                    mapped
                } else {
                    continue;
                };
                edge[0] = next_id as i64;
            }
        }
    }
    geometry.cubic_storage_slots = geometry.cubics.len();
}

/// Preprocess and trace a full stamp image including any per-region overrides.
///
/// Regions with custom vector fitting settings (`alphamax`, `opttolerance`,
/// `smoothness`, `curve_complexity`, or `detect_corners`) are traced independently
/// on padded canvases and merged into one `FittedGeometry` preserving holes.
pub fn trace_stamp_with_regions(
    width: usize,
    height: usize,
    bgra: &[u8],
    base: StampTraceOptions,
    base_vector: StampVectorOptions,
    regions: &[StampRegion],
    _observer: Option<&mut DocumentObserver<'_>>,
) -> Result<(BinaryImage, FittedGeometry), String> {
    if width == 0 || height == 0 || width.checked_mul(height) != Some(bgra.len() / 4) || bgra.len() % 4 != 0 {
        return Err("Stamp preprocessing requires exactly one BGRA pixel per image position.".into());
    }
    let lum = luminance_composited_on_white(bgra);
    let (composite_mask, merged) = trace_luma_with_regions(width, height, &lum, base, base_vector, regions)?;
    Ok((mask_to_binary_image(width, height, &composite_mask), merged))
}

/// Merge multiple independent `FittedGeometry` objects (each shifted by `(dx, dy)`)
/// into one validated `FittedGeometry`, preserving all regions, parents, contours, and cubics.
pub fn merge_fitted_geometries(parts: &[(FittedGeometry, f64, f64)]) -> Result<FittedGeometry, String> {
    if parts.is_empty() {
        return Err("Нет векторных частей для объединения.".into());
    }
    let mut merged = FittedGeometry {
        cubic_storage_slots: 0,
        cubics: Vec::new(),
        nodes: Vec::new(),
        regions: Vec::new(),
    };
    for (part, dx, dy) in parts {
        let node_offset = merged.nodes.len();
        let region_offset = merged.regions.len();
        let cubic_offset = merged.cubic_storage_slots;
        merged.cubic_storage_slots += part.cubic_storage_slots;

        for node in &part.nodes {
            merged.nodes.push(FitNode {
                x: node.x + dx,
                y: node.y + dy,
                kind: node.kind,
                cubic: if node.cubic >= 0 { node.cubic + cubic_offset as i32 } else { -1 },
            });
        }
        for cubic in &part.cubics {
            let mut points = cubic.points;
            for i in [0, 2, 4, 6] {
                points[i] += dx;
                points[i + 1] += dy;
            }
            merged.cubics.push(Cubic {
                index: cubic.index + cubic_offset,
                points,
            });
        }
        for region in &part.regions {
            merged.regions.push(FitRegion {
                bgra: region.bgra,
                pixel_count: region.pixel_count,
                color_index: region.color_index,
                parent: if region.parent >= 0 {
                    region.parent + region_offset as i32
                } else {
                    -1
                },
                contour: region.contour.iter().map(|&idx| idx + node_offset).collect(),
                boundary: Vec::new(),
                edges: region
                    .edges
                    .iter()
                    .map(|edge| {
                        [
                            if edge[1] == 0 { edge[0] } else { edge[0] + cubic_offset as i64 },
                            edge[1],
                            if edge[2] >= 0 { edge[2] + region_offset as i64 } else { -1 },
                            edge[3] + node_offset as i64,
                            edge[4] + node_offset as i64,
                            edge[5],
                            edge[6],
                        ]
                    })
                    .collect(),
            });
        }
    }
    Ok(merged)
}

/// Detect the bounding-box center `[cx, cy]` of actual black foreground pixels inside `region`.
pub fn detect_region_object_center(mask: &[bool], width: usize, height: usize, region: &StampRegion) -> [f64; 2] {
    let rx0 = region.x.min(width);
    let ry0 = region.y.min(height);
    let rx1 = region.x.saturating_add(region.width).min(width);
    let ry1 = region.y.saturating_add(region.height).min(height);
    let mut min_x = usize::MAX;
    let mut min_y = usize::MAX;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;
    for py in ry0..ry1 {
        for px in rx0..rx1 {
            if region.contains_pixel(px, py) && mask[py * width + px] {
                min_x = min_x.min(px);
                min_y = min_y.min(py);
                max_x = max_x.max(px);
                max_y = max_y.max(py);
                found = true;
            }
        }
    }
    if found {
        [(min_x as f64 + max_x as f64 + 1.0) * 0.5, (min_y as f64 + max_y as f64 + 1.0) * 0.5]
    } else {
        region.center()
    }
}

/// Detect the bounding-box center `[cx, cy]` of the foreground object inside `region` from source luminance.
pub fn detect_region_object_center_from_luma(
    width: usize,
    height: usize,
    source_lum: &[u8],
    region: &StampRegion,
) -> [f64; 2] {
    if width == 0 || height == 0 || source_lum.len() != width * height {
        return region.center();
    }
    let rx0 = region.x.min(width);
    let ry0 = region.y.min(height);
    let rx1 = region.x.saturating_add(region.width).min(width);
    let ry1 = region.y.saturating_add(region.height).min(height);
    if rx1 <= rx0 || ry1 <= ry0 {
        return region.center();
    }
    const PAD: usize = 24;
    let px0 = rx0.saturating_sub(PAD);
    let py0 = ry0.saturating_sub(PAD);
    let px1 = (rx1 + PAD).min(width);
    let py1 = (ry1 + PAD).min(height);
    let pw = px1 - px0;
    let ph = py1 - py0;
    let mut crop = Vec::with_capacity(pw * ph);
    for y in py0..py1 {
        crop.extend_from_slice(&source_lum[y * width + px0..y * width + px1]);
    }
    let Ok((_, processed)) = prepare_luma_and_mask(pw, ph, &crop, region.options) else {
        return region.center();
    };
    let inner_x = rx0 - px0;
    let inner_y = ry0 - py0;
    let mut min_x = usize::MAX;
    let mut min_y = usize::MAX;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;
    for row in 0..(ry1 - ry0) {
        let py = ry0 + row;
        for col in 0..(rx1 - rx0) {
            let px = rx0 + col;
            if region.contains_pixel(px, py) && processed[(inner_y + row) * pw + (inner_x + col)] {
                min_x = min_x.min(px);
                min_y = min_y.min(py);
                max_x = max_x.max(px);
                max_y = max_y.max(py);
                found = true;
            }
        }
    }
    if found {
        [(min_x as f64 + max_x as f64 + 1.0) * 0.5, (min_y as f64 + max_y as f64 + 1.0) * 0.5]
    } else {
        region.center()
    }
}

/// Mirror pixels inside `region` from the chosen clean half onto the opposite half using the object center.
fn apply_symmetry_to_mask(
    mask: &mut [bool],
    width: usize,
    height: usize,
    region: &StampRegion,
    mode: SymmetryMode,
) {
    let rx0 = region.x.min(width);
    let ry0 = region.y.min(height);
    let rx1 = region.x.saturating_add(region.width).min(width);
    let ry1 = region.y.saturating_add(region.height).min(height);
    if rx1 <= rx0 || ry1 <= ry0 {
        return;
    }
    let obj_center = detect_region_object_center(mask, width, height, region);
    let rw = rx1 - rx0;
    let rh = ry1 - ry0;
    let mut snapshot = vec![false; rw * rh];
    for row in 0..rh {
        snapshot[row * rw..(row + 1) * rw].copy_from_slice(&mask[(ry0 + row) * width + rx0..(ry0 + row) * width + rx1]);
    }
    let cx = match mode {
        SymmetryMode::LeftToRight | SymmetryMode::RightToLeft => region.symmetry_axis.unwrap_or(obj_center[0]),
        _ => obj_center[0],
    };
    let cy = match mode {
        SymmetryMode::TopToBottom | SymmetryMode::BottomToTop => region.symmetry_axis.unwrap_or(obj_center[1]),
        _ => obj_center[1],
    };
    for row in 0..rh {
        let py = ry0 + row;
        for col in 0..rw {
            let px = rx0 + col;
            if !region.contains_pixel(px, py) {
                continue;
            }
            let (src_x, src_y) = match mode {
                SymmetryMode::LeftToRight => {
                    if (px as f64 + 0.5) < cx {
                        continue;
                    }
                    let mx = (2.0 * cx - (px as f64 + 0.5)).floor() as isize;
                    (mx, py as isize)
                }
                SymmetryMode::RightToLeft => {
                    if (px as f64 + 0.5) >= cx {
                        continue;
                    }
                    let mx = (2.0 * cx - (px as f64 + 0.5)).floor() as isize;
                    (mx, py as isize)
                }
                SymmetryMode::TopToBottom => {
                    if (py as f64 + 0.5) < cy {
                        continue;
                    }
                    let my = (2.0 * cy - (py as f64 + 0.5)).floor() as isize;
                    (px as isize, my)
                }
                SymmetryMode::BottomToTop => {
                    if (py as f64 + 0.5) >= cy {
                        continue;
                    }
                    let my = (2.0 * cy - (py as f64 + 0.5)).floor() as isize;
                    (px as isize, my)
                }
            };
            if src_x >= rx0 as isize && src_x < rx1 as isize && src_y >= ry0 as isize && src_y < ry1 as isize {
                let s_row = src_y as usize - ry0;
                let s_col = src_x as usize - rx0;
                mask[py * width + px] = snapshot[s_row * rw + s_col];
            } else {
                mask[py * width + px] = false;
            }
        }
    }
}

/// Rotate all nodes and cubic control points in `geometry` around `center` by `angle_deg` clockwise (in image Y-down coordinates).
pub fn rotate_fitted_geometry(geometry: &mut FittedGeometry, center: [f64; 2], angle_deg: f64) {
    rotate_fitted_regions_internal(geometry, None, center, angle_deg);
}

/// Rotate only the specified `target_regions` around `center` without disturbing outer containers or neighbors.
pub fn rotate_fitted_regions(
    geometry: &mut FittedGeometry,
    target_regions: &[usize],
    center: [f64; 2],
    angle_deg: f64,
) {
    rotate_fitted_regions_internal(geometry, Some(target_regions), center, angle_deg);
}

fn rotate_fitted_regions_internal(
    geometry: &mut FittedGeometry,
    target_regions: Option<&[usize]>,
    center: [f64; 2],
    angle_deg: f64,
) {
    if angle_deg.abs() <= 1e-6 || geometry.nodes.is_empty() {
        return;
    }
    let rad = angle_deg.to_radians();
    let (sin, cos) = rad.sin_cos();
    let [cx, cy] = center;
    let rot = |x: f64, y: f64| -> (f64, f64) {
        let dx = x - cx;
        let dy = y - cy;
        (cx + dx * cos - dy * sin, cy + dx * sin + dy * cos)
    };
    if let Some(targets) = target_regions {
        let mut node_ids = std::collections::HashSet::new();
        let mut cubic_ids = std::collections::HashSet::new();
        for &ridx in targets {
            if let Some(reg) = geometry.regions.get(ridx) {
                for &nid in &reg.contour {
                    node_ids.insert(nid);
                }
                for edge in &reg.edges {
                    if edge[1] == 1 && edge[0] >= 0 {
                        cubic_ids.insert(edge[0] as usize);
                    }
                }
            }
        }
        for nid in node_ids {
            if let Some(node) = geometry.nodes.get_mut(nid) {
                let (nx, ny) = rot(node.x, node.y);
                node.x = nx;
                node.y = ny;
            }
        }
        for cubic in &mut geometry.cubics {
            if cubic_ids.contains(&cubic.index) {
                for i in [0, 2, 4, 6] {
                    let (nx, ny) = rot(cubic.points[i], cubic.points[i + 1]);
                    cubic.points[i] = nx;
                    cubic.points[i + 1] = ny;
                }
            }
        }
        return;
    }
    for node in &mut geometry.nodes {
        let (nx, ny) = rot(node.x, node.y);
        node.x = nx;
        node.y = ny;
    }
    for cubic in &mut geometry.cubics {
        for i in [0, 2, 4, 6] {
            let (nx, ny) = rot(cubic.points[i], cubic.points[i + 1]);
            cubic.points[i] = nx;
            cubic.points[i + 1] = ny;
        }
    }
}

fn rdp_open(pts: &[[f64; 2]], eps: f64, out: &mut Vec<[f64; 2]>) {
    if pts.len() <= 2 {
        out.push(pts[0]);
        return;
    }
    let a = pts[0];
    let b = pts[pts.len() - 1];
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len = (dx * dx + dy * dy).sqrt();
    let mut max_d = -1.0f64;
    let mut idx = 0usize;
    for (i, &p) in pts.iter().enumerate().take(pts.len() - 1).skip(1) {
        let d = if len <= 1e-6 {
            (p[0] - a[0]).hypot(p[1] - a[1])
        } else {
            ((dy * p[0] - dx * p[1] + b[0] * a[1] - b[1] * a[0]).abs()) / len
        };
        if d > max_d {
            max_d = d;
            idx = i;
        }
    }
    if max_d > eps {
        rdp_open(&pts[..=idx], eps, out);
        rdp_open(&pts[idx..], eps, out);
    } else {
        out.push(a);
    }
}

fn simplify_closed_polygon(pts: &[[f64; 2]], eps: f64) -> Vec<[f64; 2]> {
    let n = pts.len();
    if n <= 3 {
        return pts.to_vec();
    }
    // Split closed loop at the pair of antipodal-ish vertices furthest from centroid, then simplify both halves.
    let (mut start_idx, mut max_r2) = (0usize, -1.0f64);
    let cx = pts.iter().map(|p| p[0]).sum::<f64>() / n as f64;
    let cy = pts.iter().map(|p| p[1]).sum::<f64>() / n as f64;
    for (i, p) in pts.iter().enumerate() {
        let r2 = (p[0] - cx).powi(2) + (p[1] - cy).powi(2);
        if r2 > max_r2 {
            max_r2 = r2;
            start_idx = i;
        }
    }
    let mid_idx = (start_idx + n / 2) % n;
    let mut ring1 = Vec::with_capacity(n);
    let mut i = start_idx;
    loop {
        ring1.push(pts[i]);
        if i == mid_idx {
            break;
        }
        i = (i + 1) % n;
    }
    let mut ring2 = Vec::with_capacity(n);
    i = mid_idx;
    loop {
        ring2.push(pts[i]);
        if i == start_idx {
            break;
        }
        i = (i + 1) % n;
    }
    let mut out = Vec::with_capacity(n);
    rdp_open(&ring1, eps, &mut out);
    rdp_open(&ring2, eps, &mut out);
    if out.len() >= 3 {
        out
    } else {
        pts.to_vec()
    }
}

/// Straighten contours inside `geometry` relative to each object's own dominant orientation:
/// scales thresholds cleanly up to 4K/8K layouts, removes curve roundings, collapses beveled
/// corner arcs into single sharp vertices, and snaps orthogonal stems/bars to 90° relative to the object.
pub fn straighten_fitted_geometry(geometry: &mut FittedGeometry) {
    straighten_fitted_regions(geometry, None);
}

/// Straighten only `target_regions` (`None` = all regions) in place, preserving untouched containers and cubics.
pub fn straighten_fitted_regions(geometry: &mut FittedGeometry, target_regions: Option<&[usize]>) {
    if geometry.nodes.len() < 3 || geometry.regions.is_empty() {
        return;
    }

    let indices: Vec<usize> = match target_regions {
        Some(list) => list.iter().copied().filter(|&i| i < geometry.regions.len()).collect(),
        None => (0..geometry.regions.len()).collect(),
    };
    if indices.is_empty() {
        return;
    }
    let target_set: std::collections::HashSet<usize> = indices.iter().copied().collect();

    let eval_cubic = |p: &[f64; 8], t: f64| -> [f64; 2] {
        let u = 1.0 - t;
        let u2 = u * u;
        let t2 = t * t;
        let a = u2 * u;
        let b = 3.0 * u2 * t;
        let c = 3.0 * u * t2;
        let d = t2 * t;
        [
            a * p[0] + b * p[2] + c * p[4] + d * p[6],
            a * p[1] + b * p[3] + c * p[5] + d * p[7],
        ]
    };

    let sample_polyline = |reg: &FitRegion, nodes: &[FitNode], cubics: &[Cubic]| -> Vec<[f64; 2]> {
        let mut pts = Vec::with_capacity(reg.edges.len() * 2);
        for edge in &reg.edges {
            let Some(n0) = nodes.get(edge[3] as usize) else { continue };
            pts.push([n0.x, n0.y]);
            if edge[1] == 1 && edge[0] >= 0 {
                if let Some(cubic) = cubics.get(edge[0] as usize) {
                    for &t in &[0.25, 0.5, 0.75] {
                        pts.push(eval_cubic(&cubic.points, t));
                    }
                }
            }
        }
        pts
    };

    let estimate_dom_deg = |pts: &[[f64; 2]], min_hist_len: f64| -> Option<(f64, f64)> {
        let mut bins = [0.0f64; 90];
        let mut total_w = 0.0f64;
        let n = pts.len();
        if n < 2 {
            return None;
        }
        for i in 0..n {
            let a = pts[i];
            let b = pts[(i + 1) % n];
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let len = (dx * dx + dy * dy).sqrt();
            if len >= min_hist_len {
                let mut deg = dy.atan2(dx).to_degrees().rem_euclid(90.0);
                if deg >= 90.0 {
                    deg -= 90.0;
                }
                let bin = (deg.floor() as usize).min(89);
                bins[bin] += len;
                total_w += len;
            }
        }
        if total_w <= 0.0 {
            return None;
        }
        let mut best_bin = 0usize;
        let mut best_score = -1.0f64;
        for b in 0..90 {
            let score = (0..=4)
                .map(|o| {
                    let i = (b + 88 + o) % 90;
                    bins[i] * if o == 2 { 1.0 } else { 0.5 }
                })
                .sum::<f64>();
            if score > best_score {
                best_score = score;
                best_bin = b;
            }
        }
        let mut dom_num = 0.0f64;
        let mut dom_den = 0.0f64;
        for i in 0..n {
            let a = pts[i];
            let b = pts[(i + 1) % n];
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let len = (dx * dx + dy * dy).sqrt();
            if len >= min_hist_len {
                let deg = dy.atan2(dx).to_degrees().rem_euclid(90.0);
                let mut diff = deg - best_bin as f64;
                if diff > 45.0 {
                    diff -= 90.0;
                } else if diff < -45.0 {
                    diff += 90.0;
                }
                if diff.abs() <= 8.0 {
                    dom_num += (best_bin as f64 + diff) * len;
                    dom_den += len;
                }
            }
        }
        (dom_den > 0.0).then_some((dom_num / dom_den, dom_den / total_w))
    };

    // Snapshot dense polylines & per-region dominant orientations BEFORE replacing nodes.
    let mut raw_polys: Vec<(usize, Vec<[f64; 2]>, [f64; 2], f64, f64, f64)> = Vec::with_capacity(indices.len());
    let mut parent_dom: std::collections::HashMap<usize, f64> = std::collections::HashMap::new();
    for &idx in &indices {
        let reg = &geometry.regions[idx];
        if reg.contour.len() < 3 || reg.edges.is_empty() {
            continue;
        }
        let poly = sample_polyline(reg, &geometry.nodes, &geometry.cubics);
        if poly.len() < 3 {
            continue;
        }
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        let (mut cx, mut cy) = (0.0f64, 0.0f64);
        for &[px, py] in &poly {
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
            cx += px;
            cy += py;
        }
        cx /= poly.len() as f64;
        cy /= poly.len() as f64;
        let obj_dim = (max_x - min_x).max(max_y - min_y).max(16.0);
        let min_hist_len = (obj_dim * 0.018).clamp(2.0, 8.0);
        let (dom_deg, ortho_conf) = estimate_dom_deg(&poly, min_hist_len).unwrap_or((0.0, 0.0));
        if reg.parent < 0 || !target_set.contains(&(reg.parent as usize)) {
            parent_dom.insert(idx, dom_deg);
        }
        raw_polys.push((idx, poly, [cx, cy], obj_dim, dom_deg, ortho_conf));
    }

    if target_regions.is_none() {
        geometry.nodes.clear();
        geometry.cubics.clear();
        geometry.cubic_storage_slots = 0;
    }

    let tan_hv = 14.0_f64.to_radians().tan();

    #[derive(Clone, Copy)]
    enum EdgeLine {
        Horiz(f64),
        Vert(f64),
        Slope([f64; 2], [f64; 2]),
    }

    for (idx, poly, center, obj_dim, own_dom, ortho_conf) in raw_polys {
        let p_idx = geometry.regions[idx].parent;
        let dom_deg = if p_idx >= 0 && target_set.contains(&(p_idx as usize)) && ortho_conf < 0.72 {
            parent_dom.get(&(p_idx as usize)).copied().unwrap_or(own_dom)
        } else {
            own_dom
        };
        let rad_dom = dom_deg.to_radians();
        let (sin_d, cos_d) = rad_dom.sin_cos();
        let [cx, cy] = center;
        let to_local = |x: f64, y: f64| -> [f64; 2] {
            let dx = x - cx;
            let dy = y - cy;
            [dx * cos_d + dy * sin_d, -dx * sin_d + dy * cos_d]
        };
        let to_world = |u: f64, v: f64| -> [f64; 2] {
            [cx + u * cos_d - v * sin_d, cy + u * sin_d + v * cos_d]
        };

        let simplify_eps = (obj_dim * 0.012).clamp(1.05, 4.5);
        let cap_limit = (obj_dim * 0.06).clamp(2.4, 34.0);
        let min_arm = (obj_dim * 0.075).clamp(4.0, 42.0);
        let snap_limit = (obj_dim * 0.12).clamp(4.0, 56.0);
        let min_line_len = (obj_dim * 0.015).clamp(1.0, 6.0);

        let local_raw: Vec<[f64; 2]> = poly.iter().map(|&[x, y]| to_local(x, y)).collect();
        let mut pts = simplify_closed_polygon(&local_raw, simplify_eps);

        // Collapse 1..=3 short rounded/bevel cap edges connecting longer straight/slanted arms into one sharp corner.
        let mut pruned = true;
        while pruned && pts.len() > 4 {
            pruned = false;
            let k = pts.len();
            'outer: for i in 0..k {
                let p_prev = pts[(i + k - 1) % k];
                let p0 = pts[i];
                let prev_len = (p0[0] - p_prev[0]).hypot(p0[1] - p_prev[1]);
                if prev_len < min_arm {
                    continue;
                }
                let max_run = 3usize.min(k.saturating_sub(3));
                for run_len in 1..=max_run {
                    let p_step_prev = pts[(i + run_len - 1) % k];
                    let p_end = pts[(i + run_len) % k];
                    let step_len = (p_end[0] - p_step_prev[0]).hypot(p_end[1] - p_step_prev[1]);
                    if step_len >= cap_limit {
                        break;
                    }
                    let chord = (p_end[0] - p0[0]).hypot(p_end[1] - p0[1]);
                    if chord >= cap_limit * 2.0 {
                        break;
                    }
                    let p_next = pts[(i + run_len + 1) % k];
                    let next_len = (p_next[0] - p_end[0]).hypot(p_next[1] - p_end[1]);
                    if next_len < min_arm {
                        continue;
                    }
                    let u1 = [(p0[0] - p_prev[0]) / prev_len, (p0[1] - p_prev[1]) / prev_len];
                    let u2 = [(p_next[0] - p_end[0]) / next_len, (p_next[1] - p_end[1]) / next_len];
                    let dot = u1[0] * u2[0] + u1[1] * u2[1];
                    let cross = u1[0] * u2[1] - u1[1] * u2[0];
                    if dot < 0.92 && cross.abs() > 0.12 {
                        let dx = p_end[0] - p0[0];
                        let dy = p_end[1] - p0[1];
                        let t = (dx * u2[1] - dy * u2[0]) / cross;
                        let inter = [p0[0] + t * u1[0], p0[1] + t * u1[1]];
                        if inter[0].is_finite()
                            && inter[1].is_finite()
                            && (inter[0] - p0[0]).hypot(inter[1] - p0[1]) <= snap_limit
                            && (inter[0] - p_end[0]).hypot(inter[1] - p_end[1]) <= snap_limit
                        {
                            let mut remove_set = Vec::with_capacity(run_len);
                            for r in 1..=run_len {
                                remove_set.push((i + r) % k);
                            }
                            let mut next_pts = Vec::with_capacity(k - run_len);
                            for j in 0..k {
                                if j == i {
                                    next_pts.push(inter);
                                } else if !remove_set.contains(&j) {
                                    next_pts.push(pts[j]);
                                }
                            }
                            pts = next_pts;
                            pruned = true;
                            break 'outer;
                        }
                    }
                    break;
                }
            }
        }

        // Classify edges in letter-local frame and compute sharp intersection vertices.
        let m = pts.len();
        let mut lines = Vec::with_capacity(m);
        for i in 0..m {
            let a = pts[i];
            let b = pts[(i + 1) % m];
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let len = (dx * dx + dy * dy).sqrt();
            if len >= min_line_len && dy.abs() <= tan_hv * dx.abs() {
                lines.push(EdgeLine::Horiz((a[1] + b[1]) * 0.5));
            } else if len >= min_line_len && dx.abs() <= tan_hv * dy.abs() {
                lines.push(EdgeLine::Vert((a[0] + b[0]) * 0.5));
            } else {
                lines.push(EdgeLine::Slope(a, b));
            }
        }

        let mut sharp_local = Vec::with_capacity(m);
        for i in 0..m {
            let e_prev = lines[(i + m - 1) % m];
            let e_curr = lines[i];
            let orig = pts[i];
            let candidate = match (e_prev, e_curr) {
                (EdgeLine::Horiz(y), EdgeLine::Vert(x)) | (EdgeLine::Vert(x), EdgeLine::Horiz(y)) => Some([x, y]),
                (EdgeLine::Horiz(y), EdgeLine::Horiz(y2)) => Some([orig[0], (y + y2) * 0.5]),
                (EdgeLine::Vert(x), EdgeLine::Vert(x2)) => Some([(x + x2) * 0.5, orig[1]]),
                (EdgeLine::Horiz(y), EdgeLine::Slope(a, b)) | (EdgeLine::Slope(a, b), EdgeLine::Horiz(y)) => {
                    let dy = b[1] - a[1];
                    if dy.abs() > 1e-4 {
                        Some([a[0] + (y - a[1]) * (b[0] - a[0]) / dy, y])
                    } else {
                        Some([orig[0], y])
                    }
                }
                (EdgeLine::Vert(x), EdgeLine::Slope(a, b)) | (EdgeLine::Slope(a, b), EdgeLine::Vert(x)) => {
                    let dx = b[0] - a[0];
                    if dx.abs() > 1e-4 {
                        Some([x, a[1] + (x - a[0]) * (b[1] - a[1]) / dx])
                    } else {
                        Some([x, orig[1]])
                    }
                }
                (EdgeLine::Slope(a1, b1), EdgeLine::Slope(a2, b2)) => {
                    let (d1x, d1y) = (b1[0] - a1[0], b1[1] - a1[1]);
                    let (d2x, d2y) = (b2[0] - a2[0], b2[1] - a2[1]);
                    let den = d1x * d2y - d1y * d2x;
                    if den.abs() > 1e-3 {
                        let t = ((a2[0] - a1[0]) * d2y - (a2[1] - a1[1]) * d2x) / den;
                        Some([a1[0] + t * d1x, a1[1] + t * d1y])
                    } else {
                        None
                    }
                }
            };
            let snapped = match candidate {
                Some(p) if p[0].is_finite() && p[1].is_finite() && (p[0] - orig[0]).hypot(p[1] - orig[1]) <= snap_limit => p,
                _ => orig,
            };
            if sharp_local.last().is_none_or(|prev: &[f64; 2]| (prev[0] - snapped[0]).hypot(prev[1] - snapped[1]) > 1e-3) {
                sharp_local.push(snapped);
            }
        }
        if sharp_local.len() >= 2
            && (sharp_local[0][0] - sharp_local[sharp_local.len() - 1][0])
                .hypot(sharp_local[0][1] - sharp_local[sharp_local.len() - 1][1])
                <= 1e-3
        {
            sharp_local.pop();
        }

        // Remove redundant collinear vertices along flat stems/bars.
        let mut cleaned = true;
        while cleaned && sharp_local.len() > 3 {
            cleaned = false;
            let k = sharp_local.len();
            for i in 0..k {
                let a = sharp_local[(i + k - 1) % k];
                let b = sharp_local[i];
                let c = sharp_local[(i + 1) % k];
                let acx = c[0] - a[0];
                let acy = c[1] - a[1];
                let ac_len = acx.hypot(acy);
                let abx = b[0] - a[0];
                let aby = b[1] - a[1];
                let ab_len = abx.hypot(aby);
                let bcx = c[0] - b[0];
                let bcy = c[1] - b[1];
                let bc_len = bcx.hypot(bcy);
                if ac_len > 1e-4 && ab_len > 1e-4 && bc_len > 1e-4 {
                    let dot = (abx * bcx + aby * bcy) / (ab_len * bc_len);
                    let dist = (acy * b[0] - acx * b[1] + c[0] * a[1] - c[1] * a[0]).abs() / ac_len;
                    if dot > 0.998 && dist <= simplify_eps * 0.55 {
                        sharp_local.remove(i);
                        cleaned = true;
                        break;
                    }
                }
            }
        }

        if sharp_local.len() < 3 {
            sharp_local = pts;
        }

        let base_node = geometry.nodes.len();
        let count = sharp_local.len();
        let neighbor = geometry.regions[idx].parent as i64;
        let mut new_contour = Vec::with_capacity(count);
        let mut new_edges = Vec::with_capacity(count);
        for (k, &[u, v]) in sharp_local.iter().enumerate() {
            let [wx, wy] = to_world(u, v);
            geometry.nodes.push(FitNode { x: wx, y: wy, kind: 0, cubic: -1 });
            let n0 = base_node + k;
            let n1 = base_node + (k + 1) % count;
            new_contour.push(n0);
            new_edges.push([k as i64, 0, neighbor, n0 as i64, n1 as i64, k as i64, ((k + 1) % count) as i64]);
        }
        geometry.regions[idx].contour = new_contour;
        geometry.regions[idx].edges = new_edges;
    }
    if target_regions.is_some() {
        compact_geometry_cubics(geometry);
    }
}

/// Render traced black vector geometry into straight BGRA pixels (for fast GPU preview or PNG export).
pub fn render_stamp_vector_bgra(
    width: usize,
    height: usize,
    geometry: &FittedGeometry,
    scale: f64,
    transparent_bg: bool,
) -> Result<(usize, usize, Vec<u8>), String> {
    render_stamp_vector_bgra_with_color(width, height, geometry, scale, transparent_bg, [0, 0, 0])
}

/// Render traced stamp vector geometry directly at the zoomed viewport crop (`transform_ox, transform_oy, zoom`),
/// culling off-screen shapes for sharp, anti-aliased vector preview at any magnification.
pub fn render_stamp_vector_viewport_bgra(
    src_width: usize,
    src_height: usize,
    geometry: &FittedGeometry,
    out_w: usize,
    out_h: usize,
    transform_ox: f64,
    transform_oy: f64,
    zoom: f64,
    fill_rgb: [u8; 3],
) -> Result<Vec<u8>, String> {
    render_stamp_vector_viewport_inner(
        src_width,
        src_height,
        geometry,
        out_w,
        out_h,
        transform_ox,
        transform_oy,
        zoom,
        fill_rgb,
        false,
    )
}

/// Render traced stamp vector geometry at the zoomed viewport crop with transparent background (`premultiplied` BGRA).
pub fn render_stamp_vector_viewport_premul_bgra(
    src_width: usize,
    src_height: usize,
    geometry: &FittedGeometry,
    out_w: usize,
    out_h: usize,
    transform_ox: f64,
    transform_oy: f64,
    zoom: f64,
    fill_rgb: [u8; 3],
) -> Result<Vec<u8>, String> {
    render_stamp_vector_viewport_inner(
        src_width,
        src_height,
        geometry,
        out_w,
        out_h,
        transform_ox,
        transform_oy,
        zoom,
        fill_rgb,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_stamp_vector_viewport_inner(
    src_width: usize,
    src_height: usize,
    geometry: &FittedGeometry,
    out_w: usize,
    out_h: usize,
    transform_ox: f64,
    transform_oy: f64,
    zoom: f64,
    fill_rgb: [u8; 3],
    transparent_bg: bool,
) -> Result<Vec<u8>, String> {
    if out_w == 0 || out_h == 0 {
        return Ok(Vec::new());
    }
    let zoom = if zoom.is_finite() && zoom > 0.0 { zoom } else { 1.0 };
    let mut input = VectorOutputInput::new(geometry, src_width as i64, src_height as i64);
    input.layout = Layout::Cutouts;
    let options = read_vector_output(&input, "Stamp Viewport").map_err(|e| e.to_string())?;
    let mut collector = StampRasterCollector {
        fills: Vec::new(),
        fill_bgra: [fill_rgb[2], fill_rgb[1], fill_rgb[0], 255],
    };
    walk_vector_output(geometry, &options, &mut collector).map_err(|e| e.to_string())?;

    let mut visible_paths = Vec::with_capacity(collector.fills.len());
    for path in collector.fills {
        let mut sx0 = f64::INFINITY;
        let mut sy0 = f64::INFINITY;
        let mut sx1 = f64::NEG_INFINITY;
        let mut sy1 = f64::NEG_INFINITY;
        let mut fits_fixed = true;
        for cmd in &path.commands {
            let check = |x: f64, y: f64, sx0: &mut f64, sy0: &mut f64, sx1: &mut f64, sy1: &mut f64, ok: &mut bool| {
                let mx = x * zoom + transform_ox;
                let my = y * zoom + transform_oy;
                *sx0 = sx0.min(mx);
                *sy0 = sy0.min(my);
                *sx1 = sx1.max(mx);
                *sy1 = sy1.max(my);
                if !mx.is_finite() || !my.is_finite() || mx.abs() > 30000.0 || my.abs() > 30000.0 {
                    *ok = false;
                }
            };
            match *cmd {
                PathCommand::M([x, y]) | PathCommand::L([x, y]) => {
                    check(x, y, &mut sx0, &mut sy0, &mut sx1, &mut sy1, &mut fits_fixed);
                }
                PathCommand::C([x1, y1, x2, y2, x3, y3]) => {
                    check(x1, y1, &mut sx0, &mut sy0, &mut sx1, &mut sy1, &mut fits_fixed);
                    check(x2, y2, &mut sx0, &mut sy0, &mut sx1, &mut sy1, &mut fits_fixed);
                    check(x3, y3, &mut sx0, &mut sy0, &mut sx1, &mut sy1, &mut fits_fixed);
                }
                PathCommand::Z => {}
            }
        }
        if sx1 < -2.0 || sy1 < -2.0 || sx0 > out_w as f64 + 2.0 || sy0 > out_h as f64 + 2.0 {
            continue;
        }
        if !fits_fixed {
            return Err("viewport coordinate exceeds scan converter limit".into());
        }
        visible_paths.push(path);
    }

    let rendered = rasterize_paths(&RasterInput {
        width: out_w as i64,
        height: out_h as i64,
        has_alpha: transparent_bg,
        background: Some(if transparent_bg { [0, 0, 0, 0] } else { [255, 255, 255, 255] }),
        transform: [zoom, zoom, transform_ox, transform_oy],
        paths: &visible_paths,
    })
    .map_err(|e| e.to_string())?;
    Ok(rendered.bgra)
}

/// Render traced stamp vector geometry with a custom RGB fill color into straight BGRA pixels.
pub fn render_stamp_vector_bgra_with_color(
    width: usize,
    height: usize,
    geometry: &FittedGeometry,
    scale: f64,
    transparent_bg: bool,
    fill_rgb: [u8; 3],
) -> Result<(usize, usize, Vec<u8>), String> {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let mut input = VectorOutputInput::new(geometry, width as i64, height as i64);
    input.layout = Layout::Cutouts;
    let options = read_vector_output(&input, "Stamp Raster").map_err(|e| e.to_string())?;
    let mut collector = StampRasterCollector {
        fills: Vec::new(),
        fill_bgra: [fill_rgb[2], fill_rgb[1], fill_rgb[0], 255],
    };
    walk_vector_output(geometry, &options, &mut collector).map_err(|e| e.to_string())?;
    let out_w = ((width as f64 * scale) + 0.5).floor().max(1.0) as i64;
    let out_h = ((height as f64 * scale) + 0.5).floor().max(1.0) as i64;
    let bg = if transparent_bg { [0, 0, 0, 0] } else { [255, 255, 255, 255] };
    let mut rendered = rasterize_paths(&RasterInput {
        width: out_w,
        height: out_h,
        has_alpha: transparent_bg,
        background: Some(bg),
        transform: [scale, scale, 0.0, 0.0],
        paths: &collector.fills,
    })
    .map_err(|e| e.to_string())?;
    if transparent_bg {
        for pixel in rendered.bgra.chunks_exact_mut(4) {
            let alpha = pixel[3] as u32;
            for channel in &mut pixel[..3] {
                *channel = if alpha == 0 { 0 } else { ((*channel as u32 * 255) / alpha).min(255) as u8 };
            }
        }
    }
    Ok((rendered.width as usize, rendered.height as usize, rendered.bgra))
}

/// Export the stamp layout as a PNG with transparent background (`#000000` ink, alpha = 0 outside).
pub fn export_stamp_transparent_png(
    width: usize,
    height: usize,
    binary_bgra: Option<&[u8]>,
    geometry: Option<&FittedGeometry>,
    scale: f64,
) -> Result<Vec<u8>, String> {
    export_stamp_transparent_png_with_color(width, height, binary_bgra, geometry, scale, [0, 0, 0])
}

/// Export the stamp layout as a PNG with transparent background and custom RGB ink color.
pub fn export_stamp_transparent_png_with_color(
    width: usize,
    height: usize,
    binary_bgra: Option<&[u8]>,
    geometry: Option<&FittedGeometry>,
    scale: f64,
    fill_rgb: [u8; 3],
) -> Result<Vec<u8>, String> {
    export_stamp_transparent_png_with_physical_size(width, height, binary_bgra, geometry, scale, fill_rgb, None)
}

/// Export the stamp layout as a PNG with transparent background, custom RGB fill, and embedded `pHYs` DPI
/// derived from `size_pt = Some((width_pt, height_pt))` so physical dimensions match the source document.
pub fn export_stamp_transparent_png_with_physical_size(
    width: usize,
    height: usize,
    binary_bgra: Option<&[u8]>,
    geometry: Option<&FittedGeometry>,
    scale: f64,
    fill_rgb: [u8; 3],
    size_pt: Option<(f64, f64)>,
) -> Result<Vec<u8>, String> {
    let encode_with_phys = |out_w: usize, out_h: usize, out_bgra: &[u8]| -> Result<Vec<u8>, String> {
        let (dpi_x, dpi_y) = match size_pt {
            Some((w_pt, h_pt)) if w_pt.is_finite() && h_pt.is_finite() && w_pt > 0.0 && h_pt > 0.0 => (
                (out_w.max(1) as f64) * 72.0 / w_pt,
                (out_h.max(1) as f64) * 72.0 / h_pt,
            ),
            _ => (96.0, 96.0),
        };
        encode_png_with_dpi(out_w as i64, out_h as i64, out_bgra, true, dpi_x, dpi_y).map_err(|e| e.to_string())
    };
    if let Some(geometry) = geometry {
        let (out_w, out_h, bgra) = render_stamp_vector_bgra_with_color(width, height, geometry, scale, true, fill_rgb)?;
        return encode_with_phys(out_w, out_h, &bgra);
    }
    let bgra = binary_bgra.ok_or("Сначала загрузите или обработайте изображение штампа.")?;
    if width == 0 || height == 0 || bgra.len() != width * height * 4 {
        return Err("Некорректные размеры растра для экспорта PNG.".into());
    }
    let mut transparent = Vec::with_capacity(bgra.len());
    for pixel in bgra.chunks_exact(4) {
        if pixel[0] < 128 {
            transparent.extend_from_slice(&[fill_rgb[2], fill_rgb[1], fill_rgb[0], 255]);
        } else {
            transparent.extend_from_slice(&[0, 0, 0, 0]);
        }
    }
    encode_with_phys(width, height, &transparent)
}

struct StampRasterCollector {
    fills: Vec<RasterPath>,
    fill_bgra: [u8; 4],
}

impl VectorWriter for StampRasterCollector {
    type Error = VectorOutputError;
    fn accept_color(&mut self, color: &[u8; 4]) -> bool {
        color[3] > 10 && color[0] < 128 && color[1] < 128 && color[2] < 128
    }
    fn begin_shape(&mut self, _: &[u8; 4], _: bool) -> Result<(), Self::Error> {
        self.fills.push(RasterPath {
            color: self.fill_bgra,
            fill_rule: FillRule::EvenOdd,
            stroke: false,
            commands: Vec::new(),
        });
        Ok(())
    }
    fn end_shape(&mut self, _: &[u8; 4], _: bool) -> Result<(), Self::Error> {
        if let Some(last) = self.fills.last_mut() {
            last.commands.push(PathCommand::Z);
        }
        Ok(())
    }
    fn line(&mut self, start: &FitNode, end: &FitNode, start_kind: u8) -> Result<(), Self::Error> {
        let commands = &mut self.fills.last_mut().unwrap().commands;
        if start_kind == 2 {
            commands.push(PathCommand::Z);
        }
        if start_kind != 0 {
            commands.push(PathCommand::M([start.x, start.y]));
        }
        commands.push(PathCommand::L([end.x, end.y]));
        Ok(())
    }
    fn cubic(&mut self, points: &[f64; 8], start_kind: u8, _: bool) -> Result<(), Self::Error> {
        let commands = &mut self.fills.last_mut().unwrap().commands;
        if start_kind == 2 {
            commands.push(PathCommand::Z);
        }
        if start_kind != 0 {
            commands.push(PathCommand::M([points[0], points[1]]));
        }
        commands.push(PathCommand::C(points[2..].try_into().unwrap()));
        Ok(())
    }
}

pub fn luminance_composited_on_white(bgra: &[u8]) -> Vec<u8> {
    let mut lum = Vec::with_capacity(bgra.len() / 4);
    for pixel in bgra.chunks_exact(4) {
        let alpha = pixel[3] as u32;
        let composite = |channel: u8| -> u32 { (channel as u32 * alpha + 255 * (255 - alpha) + 127) / 255 };
        let b = composite(pixel[0]);
        let g = composite(pixel[1]);
        let r = composite(pixel[2]);
        lum.push(((299 * r + 587 * g + 114 * b + 500) / 1000) as u8);
    }
    lum
}

fn apply_contrast(lum: &mut [u8], contrast: i32) {
    let c = contrast.clamp(-100, 100) as f64;
    let factor = if c >= 0.0 {
        1.0 + c / 35.0
    } else {
        (100.0 + c) / 100.0
    };
    for value in lum.iter_mut() {
        let adjusted = ((*value as f64 - 128.0) * factor + 128.0).round().clamp(0.0, 255.0);
        *value = adjusted as u8;
    }
}

fn apply_median_denoise(lum: &mut Vec<u8>, width: usize, height: usize, passes: u8) {
    let mut next = lum.clone();
    for _ in 0..passes {
        for y in 0..height {
            let y0 = y.saturating_sub(1);
            let y1 = (y + 1).min(height - 1);
            for x in 0..width {
                let x0 = x.saturating_sub(1);
                let x1 = (x + 1).min(width - 1);
                let mut window = [0u8; 9];
                let mut count = 0usize;
                for ny in y0..=y1 {
                    for nx in x0..=x1 {
                        window[count] = lum[ny * width + nx];
                        count += 1;
                    }
                }
                window[..count].sort_unstable();
                next[y * width + x] = window[count / 2];
            }
        }
        std::mem::swap(lum, &mut next);
    }
}

fn apply_sharpen(lum: &mut Vec<u8>, width: usize, height: usize, strength: i32) {
    let amount = (strength as f64 / 100.0) * 1.5;
    let src = lum.clone();
    for y in 0..height {
        let y0 = y.saturating_sub(1);
        let y1 = (y + 1).min(height - 1);
        for x in 0..width {
            let x0 = x.saturating_sub(1);
            let x1 = (x + 1).min(width - 1);
            let mut sum = 0u32;
            let mut count = 0u32;
            for ny in y0..=y1 {
                for nx in x0..=x1 {
                    sum += src[ny * width + nx] as u32;
                    count += 1;
                }
            }
            let mean = sum as f64 / count as f64;
            let center = src[y * width + x] as f64;
            let sharpened = (center + amount * (center - mean)).round().clamp(0.0, 255.0);
            lum[y * width + x] = sharpened as u8;
        }
    }
}

fn adaptive_threshold_mask(lum: &[u8], width: usize, height: usize, options: StampTraceOptions) -> Vec<bool> {
    let stride = width + 1;
    let mut integral = vec![0u64; stride * (height + 1)];
    let mut integral_sq = vec![0u64; stride * (height + 1)];
    for y in 0..height {
        let mut row_sum = 0u64;
        let mut row_sq = 0u64;
        for x in 0..width {
            let v = lum[y * width + x] as u64;
            row_sum += v;
            row_sq += v * v;
            let dst = (y + 1) * stride + (x + 1);
            let up = y * stride + (x + 1);
            integral[dst] = integral[up] + row_sum;
            integral_sq[dst] = integral_sq[up] + row_sq;
        }
    }
    let radius = (options.adaptive_block_size.clamp(5, 151) / 2).max(1);
    let threshold_shift = (options.threshold as i32 - 128) / 2;
    let solid_dark_floor = (options.threshold / 2).min(64);
    let mut mask = vec![false; width * height];
    for y in 0..height {
        let y0 = y.saturating_sub(radius);
        let y1 = (y + radius + 1).min(height);
        for x in 0..width {
            let x0 = x.saturating_sub(radius);
            let x1 = (x + radius + 1).min(width);
            let sum = integral[y1 * stride + x1] + integral[y0 * stride + x0]
                - integral[y0 * stride + x1]
                - integral[y1 * stride + x0];
            let sum_sq = integral_sq[y1 * stride + x1] + integral_sq[y0 * stride + x0]
                - integral_sq[y0 * stride + x1]
                - integral_sq[y1 * stride + x0];
            let count = ((x1 - x0) * (y1 - y0)) as f64;
            let mean = sum as f64 / count;
            let var = (sum_sq as f64 / count - mean * mean).max(0.0);
            let std = var.sqrt();
            // Suppress flat paper ripples while preserving filled interiors of thick dark stamp ink.
            let flat_guard = if std < 12.0 { ((12.0 - std) * 0.45).round() as i32 } else { 0 };
            let cutoff = (mean.round() as i32 - options.adaptive_bias + threshold_shift - flat_guard).clamp(0, 255) as u8;
            let lum_val = lum[y * width + x];
            let solid_dark = std < 12.0 && lum_val <= solid_dark_floor && mean <= options.threshold as f64;
            mask[y * width + x] = solid_dark || lum_val <= cutoff;
        }
    }
    mask
}

const EDT_INF: f64 = 1e15;

fn edt_1d(f: &[f64], d: &mut [f64], v: &mut [usize], z: &mut [f64]) {
    let n = f.len();
    let mut k = 0usize;
    let mut has_any = false;
    for q in 0..n {
        let fq = f[q];
        if fq >= EDT_INF * 0.5 {
            continue;
        }
        if !has_any {
            v[0] = q;
            z[0] = f64::NEG_INFINITY;
            z[1] = f64::INFINITY;
            has_any = true;
            continue;
        }
        loop {
            let r = v[k];
            let s = ((fq + (q * q) as f64) - (f[r] + (r * r) as f64)) / (2.0 * (q - r) as f64);
            if s <= z[k] {
                k -= 1;
            } else {
                k += 1;
                v[k] = q;
                z[k] = s;
                z[k + 1] = f64::INFINITY;
                break;
            }
        }
    }
    if !has_any {
        d.fill(EDT_INF);
        return;
    }
    let mut k = 0usize;
    for q in 0..n {
        while z[k + 1] < q as f64 {
            k += 1;
        }
        let dx = q as f64 - v[k] as f64;
        d[q] = dx * dx + f[v[k]];
    }
}

fn squared_distance_to_features(mask: &[bool], width: usize, height: usize, feature_value: bool) -> Vec<f64> {
    let mut grid = vec![EDT_INF; width * height];
    let max_dim = width.max(height);
    let mut col_f = vec![0.0; height];
    let mut col_d = vec![0.0; height];
    let mut v = vec![0usize; max_dim];
    let mut z = vec![0.0f64; max_dim + 1];

    for x in 0..width {
        for y in 0..height {
            col_f[y] = if mask[y * width + x] == feature_value { 0.0 } else { EDT_INF };
        }
        edt_1d(&col_f, &mut col_d, &mut v[..height], &mut z[..=height]);
        for y in 0..height {
            grid[y * width + x] = col_d[y];
        }
    }

    let mut row_f = vec![0.0; width];
    let mut row_d = vec![0.0; width];
    for y in 0..height {
        let row = y * width;
        row_f.copy_from_slice(&grid[row..row + width]);
        edt_1d(&row_f, &mut row_d, &mut v[..width], &mut z[..=width]);
        grid[row..row + width].copy_from_slice(&row_d);
    }
    grid
}

fn morph_dilate_in_place(mask: &mut [bool], width: usize, height: usize, radius: i32) {
    if radius <= 0 {
        return;
    }
    let threshold_sq = (radius * radius) as f64 + 0.25;
    let dist_sq = squared_distance_to_features(mask, width, height, true);
    for (pixel, &d2) in mask.iter_mut().zip(&dist_sq) {
        *pixel = d2 <= threshold_sq;
    }
}

fn morph_erode_in_place(mask: &mut [bool], width: usize, height: usize, radius: i32) {
    if radius <= 0 {
        return;
    }
    let threshold_sq = (radius * radius) as f64 + 0.25;
    let dist_sq = squared_distance_to_features(mask, width, height, false);
    for y in 0..height {
        let border_y = (y + 1).min(height - y);
        for x in 0..width {
            let border_x = (x + 1).min(width - x);
            let border_min = border_x.min(border_y) as f64;
            let border_sq = border_min * border_min;
            let idx = y * width + x;
            let effective_sq = dist_sq[idx].min(border_sq);
            mask[idx] = effective_sq > threshold_sq;
        }
    }
}

/// Equalize foreground stroke widths to a uniform thickness (`target_width`: `-1` = auto median,
/// `1..=32` = exact pixel thickness) using fast Zhang-Suen medial-axis thinning on the tight
/// foreground bounding box followed by O(W*H) Euclidean distance reconstruction.
fn equalize_stroke_width(mask: &mut [bool], width: usize, height: usize, target_width: i32) {
    if target_width == 0 || width < 3 || height < 3 {
        return;
    }
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            if mask[row + x] {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x > max_x || min_y > max_y {
        return;
    }

    // Pad bounding box so Zhang-Suen and dilated reconstruction never clip on borders.
    let pad = if target_width > 0 { ((target_width + 1) / 2).max(2) as usize } else { 8usize };
    let bx0 = min_x.saturating_sub(pad);
    let by0 = min_y.saturating_sub(pad);
    let bx1 = (max_x + 1 + pad).min(width);
    let by1 = (max_y + 1 + pad).min(height);
    let bw = bx1 - bx0 + 2;
    let bh = by1 - by0 + 2;
    let mut skel = vec![false; bw * bh];
    for y in by0..by1 {
        let src_row = y * width;
        let dst_row = (y - by0 + 1) * bw;
        for x in bx0..bx1 {
            skel[dst_row + (x - bx0 + 1)] = mask[src_row + x];
        }
    }

    let bg_dist_sq = if target_width < 0 {
        Some(squared_distance_to_features(&skel, bw, bh, false))
    } else {
        None
    };

    // Zhang-Suen 2-subiteration topological thinning (stops as soon as 1-px medial axis stabilizes).
    let mut to_clear = Vec::with_capacity(256);
    for _iter in 0..48 {
        let mut changed = false;
        for step in 0..2 {
            to_clear.clear();
            for y in 1..bh - 1 {
                let r_up = (y - 1) * bw;
                let r_cur = y * bw;
                let r_dn = (y + 1) * bw;
                for x in 1..bw - 1 {
                    if !skel[r_cur + x] {
                        continue;
                    }
                    let p2 = skel[r_up + x] as u8;
                    let p3 = skel[r_up + x + 1] as u8;
                    let p4 = skel[r_cur + x + 1] as u8;
                    let p5 = skel[r_dn + x + 1] as u8;
                    let p6 = skel[r_dn + x] as u8;
                    let p7 = skel[r_dn + x - 1] as u8;
                    let p8 = skel[r_cur + x - 1] as u8;
                    let p9 = skel[r_up + x - 1] as u8;

                    let b = p2 + p3 + p4 + p5 + p6 + p7 + p8 + p9;
                    if !(2..=6).contains(&b) {
                        continue;
                    }
                    let a = (p2 == 0 && p3 == 1) as u8
                        + (p3 == 0 && p4 == 1) as u8
                        + (p4 == 0 && p5 == 1) as u8
                        + (p5 == 0 && p6 == 1) as u8
                        + (p6 == 0 && p7 == 1) as u8
                        + (p7 == 0 && p8 == 1) as u8
                        + (p8 == 0 && p9 == 1) as u8
                        + (p9 == 0 && p2 == 1) as u8;
                    if a != 1 {
                        continue;
                    }
                    let cond = if step == 0 {
                        (p2 & p4 & p6) == 0 && (p4 & p6 & p8) == 0
                    } else {
                        (p2 & p4 & p8) == 0 && (p2 & p6 & p8) == 0
                    };
                    if cond {
                        to_clear.push(r_cur + x);
                    }
                }
            }
            if !to_clear.is_empty() {
                changed = true;
                for &idx in &to_clear {
                    skel[idx] = false;
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Prune redundant 2px staircase L-elbows after Zhang-Suen so diagonal skeletons stay 1px thin.
    let mut pruned = skel.clone();
    for y in 1..bh - 1 {
        let r_up = (y - 1) * bw;
        let r_cur = y * bw;
        let r_dn = (y + 1) * bw;
        for x in 1..bw - 1 {
            if !pruned[r_cur + x] {
                continue;
            }
            let n = pruned[r_up + x];
            let ne = pruned[r_up + x + 1];
            let e = pruned[r_cur + x + 1];
            let se = pruned[r_dn + x + 1];
            let s = pruned[r_dn + x];
            let sw = pruned[r_dn + x - 1];
            let w = pruned[r_cur + x - 1];
            let nw = pruned[r_up + x - 1];
            let count_8 = n as u8 + ne as u8 + e as u8 + se as u8 + s as u8 + sw as u8 + w as u8 + nw as u8;
            let is_elbow = (n && e && !s && !w && !sw)
                || (e && s && !w && !n && !nw)
                || (s && w && !n && !e && !ne)
                || (w && n && !e && !s && !se);
            if is_elbow && count_8 <= 3 {
                let (_, _, comps) = eight_neighbor_stats(&pruned, bw, x, y, true);
                if comps == 1 {
                    pruned[r_cur + x] = false;
                }
            }
        }
    }
    skel = pruned;

    let radius = if target_width > 0 {
        ((target_width.clamp(1, 32) as f64) - 1.0) * 0.5
    } else if let Some(ref d2) = bg_dist_sq {
        let mut radii: Vec<f64> = skel
            .iter()
            .enumerate()
            .filter_map(|(i, &s)| {
                if !s {
                    return None;
                }
                let raw = (d2[i].sqrt() - 1.0).max(0.0);
                if raw == 0.0 {
                    let x = i % bw;
                    let y = i / bw;
                    if x > 0 && x + 1 < bw && y > 0 && y + 1 < bh {
                        let has_horiz = d2[i - 1] > 0.0 || d2[i + 1] > 0.0;
                        let has_vert = d2[i - bw] > 0.0 || d2[i + bw] > 0.0;
                        if has_horiz && has_vert {
                            return Some(0.5);
                        }
                    }
                }
                Some(raw)
            })
            .collect();
        if radii.is_empty() {
            return;
        }
        radii.sort_unstable_by(|a, b| a.total_cmp(b));
        radii[radii.len() / 2]
    } else {
        return;
    };

    // Exact 2x2 brush when target width is 2px (symmetric circular EDT cannot represent width 2 on integer grid).
    if target_width == 2 || (target_width < 0 && (0.25..0.75).contains(&radius)) {
        for y in by0..by1 {
            mask[y * width + bx0..y * width + bx1].fill(false);
        }
        for sy in 1..bh - 1 {
            let src_row = sy * bw;
            for sx in 1..bw - 1 {
                if !skel[src_row + sx] {
                    continue;
                }
                let ox = bx0 + sx - 1;
                let oy = by0 + sy - 1;
                for dy in 0..=1 {
                    let py = oy + dy;
                    if py >= by1 {
                        continue;
                    }
                    for dx in 0..=1 {
                        let px = ox + dx;
                        if px < bx1 {
                            mask[py * width + px] = true;
                        }
                    }
                }
            }
        }
        return;
    }

    let rad_sq = radius * radius + 0.18;
    let skel_dist = squared_distance_to_features(&skel, bw, bh, true);

    for y in by0..by1 {
        let dst_row = y * width;
        let src_row = (y - by0 + 1) * bw;
        for x in bx0..bx1 {
            mask[dst_row + x] = skel_dist[src_row + (x - bx0 + 1)] <= rad_sq;
        }
    }
}

fn eight_neighbor_stats(mask: &[bool], width: usize, x: usize, y: usize, target: bool) -> (u8, u8, u8) {
    const OFFSETS: [(i32, i32); 8] = [
        (-1, -1), (0, -1), (1, -1), (1, 0),
        (1, 1), (0, 1), (-1, 1), (-1, 0),
    ];
    let mut coords = [(0i32, 0i32); 8];
    let mut same_8 = 0u8;
    let mut same_4 = 0u8;
    for (idx, &(dx, dy)) in OFFSETS.iter().enumerate() {
        let nx = (x as i32 + dx) as usize;
        let ny = (y as i32 + dy) as usize;
        if mask[ny * width + nx] == target {
            coords[same_8 as usize] = (dx, dy);
            same_8 += 1;
            if idx % 2 == 1 {
                same_4 += 1;
            }
        }
    }
    if same_8 <= 1 {
        return (same_8, same_4, same_8);
    }
    let n = same_8 as usize;
    let mut seen = [false; 8];
    let mut stack = [0usize; 8];
    let mut components = 0u8;
    for start in 0..n {
        if seen[start] {
            continue;
        }
        components += 1;
        seen[start] = true;
        let mut sp = 1usize;
        stack[0] = start;
        while sp > 0 {
            sp -= 1;
            let cur = stack[sp];
            let (cx, cy) = coords[cur];
            for next in 0..n {
                if !seen[next] {
                    let (nx, ny) = coords[next];
                    if (cx - nx).abs() <= 1 && (cy - ny).abs() <= 1 {
                        seen[next] = true;
                        stack[sp] = next;
                        sp += 1;
                    }
                }
            }
        }
    }
    (same_8, same_4, components)
}

fn smooth_binary_mask(mask: &mut Vec<bool>, width: usize, height: usize, passes: u8) {
    if width < 3 || height < 3 {
        return;
    }
    for _ in 0..passes {
        // Checkerboard half-passes preserve thin-stroke topology when smoothing adjacent staircases.
        for parity in 0..2 {
            for y in 1..height - 1 {
                for x in 1..width - 1 {
                    if (x + y) % 2 != parity {
                        continue;
                    }
                    let idx = y * width + x;
                    let current = mask[idx];
                    let (same_8, same_4, components) = eight_neighbor_stats(mask, width, x, y, current);
                    let flip = if same_8 == 0 {
                        true
                    } else if current {
                        // Smooth 1px staircase teeth while keeping 1px line endpoints (same_8==1),
                        // thin bridges (components>=2), and thick 90-degree corners (same_8>=3) intact.
                        same_8 == 2 && components == 1
                    } else {
                        // Fill 1px staircase notches and pinholes without bridging 1px gaps (components>=2).
                        same_8 <= 2 && same_4 <= 1 && components == 1
                    };
                    if flip {
                        mask[idx] = !current;
                    }
                }
            }
        }
    }
}

fn remove_small_components(
    mask: &mut [bool],
    width: usize,
    height: usize,
    minimum: usize,
    preserve_small_details: bool,
) {
    let mut visited = vec![false; mask.len()];
    let mut queue = Vec::new();
    let mut components: Vec<Vec<usize>> = Vec::new();

    for start in 0..mask.len() {
        if !mask[start] || visited[start] {
            continue;
        }
        queue.clear();
        let mut component = Vec::new();
        queue.push(start);
        visited[start] = true;

        let mut cursor = 0;
        while cursor < queue.len() {
            let index = queue[cursor];
            cursor += 1;
            component.push(index);
            let x = index % width;
            let y = index / width;
            let y0 = y.saturating_sub(1);
            let y1 = (y + 1).min(height - 1);
            let x0 = x.saturating_sub(1);
            let x1 = (x + 1).min(width - 1);
            for ny in y0..=y1 {
                for nx in x0..=x1 {
                    let neighbor = ny * width + nx;
                    if mask[neighbor] && !visited[neighbor] {
                        visited[neighbor] = true;
                        queue.push(neighbor);
                    }
                }
            }
        }
        components.push(component);
    }

    if !preserve_small_details {
        for component in components {
            if component.len() < minimum {
                for index in component {
                    mask[index] = false;
                }
            }
        }
        return;
    }

    let mut kept_mask = vec![false; mask.len()];
    let mut has_kept = false;
    let mut has_small_candidate = false;
    for component in &components {
        if component.len() >= minimum {
            has_kept = true;
            for &index in component {
                kept_mask[index] = true;
            }
        } else if component.len() >= 2 {
            has_small_candidate = true;
        }
    }

    const DETAIL_PROXIMITY_PX: f64 = 8.0;
    let dist_sq = if has_kept && has_small_candidate {
        Some(squared_distance_to_features(&kept_mask, width, height, true))
    } else {
        None
    };
    let max_dist_sq = DETAIL_PROXIMITY_PX * DETAIL_PROXIMITY_PX + 0.01;

    for component in components {
        if component.len() >= minimum {
            continue;
        }
        let keep = component.len() >= 2
            && dist_sq
                .as_ref()
                .is_some_and(|d2| component.iter().any(|&idx| d2[idx] <= max_dist_sq));
        if !keep {
            for index in component {
                mask[index] = false;
            }
        }
    }
}

fn mask_to_binary_image(width: usize, height: usize, mask: &[bool]) -> BinaryImage {
    let mut output = Vec::with_capacity(mask.len() * 4);
    for &is_black in mask {
        let value = if is_black { 0 } else { 255 };
        output.extend_from_slice(&[value, value, value, 255]);
    }
    BinaryImage { width, height, bgra: output }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svg::export_stamp_svg;

    fn pixels(values: &[u8]) -> Vec<u8> {
        values.iter().flat_map(|&v| [v, v, v, 255]).collect()
    }

    #[test]
    fn complete_stamp_pipeline_combines_threshold_and_thickness() {
        let source = pixels(&[255, 255, 255, 255, 100, 255, 255, 255, 255]);
        let result = prepare_stamp_bgra(
            3,
            3,
            &source,
            StampTraceOptions {
                threshold: 120,
                minimum_component_pixels: 0,
                invert: false,
                thickness_pixels: 1,
                ..StampTraceOptions::default()
            },
        )
        .unwrap();
        assert_eq!(result.bgra, pixels(&[255, 0, 255, 0, 0, 0, 255, 0, 255]));
    }

    #[test]
    fn threshold_converts_gray_to_strict_black_and_white() {
        let image = threshold_bgra(
            3,
            1,
            &pixels(&[0, 128, 255]),
            ThresholdOptions { threshold: 128, minimum_component_pixels: 0, invert: false },
        )
        .unwrap();
        assert_eq!(image.bgra, pixels(&[0, 0, 255]));
    }

    #[test]
    fn transparent_black_is_treated_as_white_background() {
        let image = threshold_bgra(1, 1, &[0, 0, 0, 0], ThresholdOptions::default()).unwrap();
        assert_eq!(image.bgra, pixels(&[255]));
    }

    #[test]
    fn speckle_removal_keeps_large_shapes_and_removes_isolated_pixels() {
        let source = pixels(&[
            0, 255, 255, 255, 255, 255, 255,
            255, 255, 255, 255, 255, 255, 255,
            255, 255, 0, 0, 0, 255, 255,
            255, 255, 0, 0, 0, 255, 255,
            255, 255, 0, 0, 0, 255, 255,
            255, 255, 255, 255, 255, 255, 255,
            255, 255, 255, 255, 255, 255, 0,
        ]);
        let image = threshold_bgra(
            7,
            7,
            &source,
            ThresholdOptions { threshold: 127, minimum_component_pixels: 2, invert: false },
        )
        .unwrap();
        assert_eq!(&image.bgra[0..4], &[255, 255, 255, 255]);
        assert_eq!(&image.bgra[192..196], &[255, 255, 255, 255]);
        assert_eq!(&image.bgra[96..100], &[0, 0, 0, 255]);
    }

    #[test]
    fn preserve_small_details_keeps_nearby_punctuation_while_dropping_far_dust() {
        let mut raw = vec![255u8; 25 * 10];
        // Large 4x4 block at x=2..6, y=2..6 (16 pixels)
        for y in 2..6 {
            for x in 2..6 {
                raw[y * 25 + x] = 0;
            }
        }
        // Small 2x2 dot right next to it at x=8..10, y=2..4 (4 pixels)
        for y in 2..4 {
            for x in 8..10 {
                raw[y * 25 + x] = 0;
            }
        }
        // Far 2x2 dust at x=22..24, y=7..9 (4 pixels)
        for y in 7..9 {
            for x in 22..24 {
                raw[y * 25 + x] = 0;
            }
        }
        let image = prepare_stamp_bgra(
            25,
            10,
            &pixels(&raw),
            StampTraceOptions {
                minimum_component_pixels: 10,
                preserve_small_details: true,
                ..StampTraceOptions::default()
            },
        )
        .unwrap();
        assert_eq!(image.bgra[(2 * 25 + 8) * 4], 0);
        assert_eq!(image.bgra[(7 * 25 + 22) * 4], 255);
    }

    #[test]
    fn invert_swaps_foreground_and_background() {
        let image = threshold_bgra(
            2,
            1,
            &pixels(&[0, 255]),
            ThresholdOptions { threshold: 127, minimum_component_pixels: 0, invert: true },
        )
        .unwrap();
        assert_eq!(image.bgra, pixels(&[255, 0]));
    }

    #[test]
    fn positive_thickness_expands_black_foreground() {
        let source = threshold_bgra(
            3,
            3,
            &pixels(&[255, 255, 255, 255, 0, 255, 255, 255, 255]),
            ThresholdOptions::default(),
        )
        .unwrap();
        let thick = adjust_thickness(&source, 1).unwrap();
        assert_eq!(thick.bgra, pixels(&[255, 0, 255, 0, 0, 0, 255, 0, 255]));
    }

    #[test]
    fn negative_thickness_contracts_black_foreground() {
        let source = threshold_bgra(
            5,
            5,
            &pixels(&[
                0, 0, 0, 0, 0,
                0, 0, 0, 0, 0,
                0, 0, 0, 0, 0,
                0, 0, 0, 0, 0,
                0, 0, 0, 0, 0,
            ]),
            ThresholdOptions::default(),
        )
        .unwrap();
        let thin = adjust_thickness(&source, -1).unwrap();
        assert_eq!(
            thin.bgra,
            pixels(&[
                255, 255, 255, 255, 255,
                255, 0, 0, 0, 255,
                255, 0, 0, 0, 255,
                255, 0, 0, 0, 255,
                255, 255, 255, 255, 255,
            ])
        );
    }

    #[test]
    fn zero_thickness_is_an_exact_noop() {
        let source = threshold_bgra(2, 1, &pixels(&[0, 255]), ThresholdOptions::default()).unwrap();
        assert_eq!(adjust_thickness(&source, 0).unwrap(), source);
    }

    #[test]
    fn adaptive_threshold_separates_text_under_uneven_shading() {
        // Left half bright (bg 240, text 160), right half dark shadow (bg 110, text 30).
        let mut raw = vec![240u8; 20 * 10];
        for y in 0..10 {
            for x in 10..20 {
                raw[y * 20 + x] = 110;
            }
        }
        for y in 3..7 {
            for x in 3..7 {
                raw[y * 20 + x] = 160;
            }
            for x in 13..17 {
                raw[y * 20 + x] = 30;
            }
        }
        let result = prepare_stamp_bgra(
            20,
            10,
            &pixels(&raw),
            StampTraceOptions {
                adaptive_threshold: true,
                adaptive_block_size: 11,
                adaptive_bias: 15,
                ..StampTraceOptions::default()
            },
        )
        .unwrap();
        assert_eq!(result.bgra[(4 * 20 + 4) * 4], 0);
        assert_eq!(result.bgra[(4 * 20 + 14) * 4], 0);
        assert_eq!(result.bgra[(0 * 20 + 0) * 4], 255);
        assert_eq!(result.bgra[(0 * 20 + 19) * 4], 255);
    }

    #[test]
    fn region_processing_applies_independent_threshold_and_merges_vector_holes() {
        // Build 40x20 image with two hollow "O" glyphs: left gray=180, right gray=60.
        let mut raw = vec![255u8; 40 * 20];
        for (ox, shade) in [(3usize, 180u8), (23usize, 60u8)] {
            for y in 4..16 {
                for x in ox..ox + 12 {
                    let inside_hole = (7..13).contains(&y) && (ox + 3..ox + 9).contains(&x);
                    if !inside_hole {
                        raw[y * 40 + x] = shade;
                    }
                }
            }
        }
        let regions = vec![StampRegion {
            id: 1,
            name: "Текст".into(),
            x: 1,
            y: 1,
            width: 18,
            height: 18,
            options: StampTraceOptions { threshold: 200, ..StampTraceOptions::default() },
            alphamax: Some(0.5),
            opttolerance: Some(0.1),
            smooth_max_step: None,
            subpixel_snap: None,
            smoothness: Some(2),
            curve_complexity: Some(10),
            detect_corners: Some(true),
            ..StampRegion::default()
        }];
        let (binary, geometry) = trace_stamp_with_regions(
            40,
            20,
            &pixels(&raw),
            StampTraceOptions { threshold: 100, ..StampTraceOptions::default() },
            StampVectorOptions::default(),
            &regions,
            None,
        )
        .unwrap();
        // Left hollow O (gray 180) must be captured by region threshold 200, with hole preserved.
        assert_eq!(binary.bgra[(5 * 40 + 5) * 4], 0);
        assert_eq!(binary.bgra[(9 * 40 + 7) * 4], 255);
        // Right hollow O (gray 60) captured by base threshold 100.
        assert_eq!(binary.bgra[(5 * 40 + 25) * 4], 0);
        assert_eq!(binary.bgra[(9 * 40 + 27) * 4], 255);
        let svg = export_stamp_svg(&VectorOutputInput::new(&geometry, 40, 20)).unwrap();
        assert_eq!(svg.matches("<path ").count(), 1);
        assert!(svg.contains("fill=\"#000000\""));
        assert!(svg.contains("fill-rule=\"evenodd\""));
    }

    #[test]
    fn transparent_png_export_has_transparent_background_and_black_ink() {
        let raw = pixels(&[255, 0, 255, 0]);
        let png = export_stamp_transparent_png(2, 2, Some(&raw), None, 1.0).unwrap();
        let decoded = crate::image_input::decode_png(&png).unwrap();
        assert!(decoded.has_alpha);
        assert_eq!(&decoded.bgra[0..4], &[0, 0, 0, 0]);
        assert_eq!(&decoded.bgra[4..8], &[0, 0, 0, 255]);
    }

    #[test]
    fn rejects_invalid_dimensions() {
        assert!(threshold_bgra(2, 2, &[0; 4], ThresholdOptions::default()).is_err());
    }

    #[test]
    fn uniform_stroke_width_equalizes_thin_and_thick_bars() {
        let w = 48usize;
        let h = 24usize;
        let mut raw = vec![255u8; w * h];
        // Thin 2px vertical bar on left (x=8..10) and thick 7px vertical bar on right (x=28..35).
        for y in 4..20 {
            for x in 8..10 {
                raw[y * w + x] = 0;
            }
            for x in 28..35 {
                raw[y * w + x] = 0;
            }
        }
        let res = prepare_stamp_bgra(
            w,
            h,
            &pixels(&raw),
            StampTraceOptions {
                uniform_stroke_width: 4,
                ..StampTraceOptions::default()
            },
        )
        .unwrap();
        let left_width: usize = (0..24).filter(|&x| res.bgra[(12 * w + x) * 4] == 0).count();
        let right_width: usize = (24..w).filter(|&x| res.bgra[(12 * w + x) * 4] == 0).count();
        assert!((3..=5).contains(&left_width), "expected left bar ~4px, got {left_width}");
        assert!((3..=5).contains(&right_width), "expected right bar ~4px, got {right_width}");
    }

    #[test]
    fn adaptive_threshold_keeps_thick_solid_ink_without_hollowing() {
        let w = 40usize;
        let h = 40usize;
        let mut raw = vec![245u8; w * h];
        // Solid 20x20 dark emblem wider than adaptive_block_size (9).
        for y in 10..30 {
            for x in 10..30 {
                raw[y * w + x] = 20;
            }
        }
        let res = prepare_stamp_bgra(
            w,
            h,
            &pixels(&raw),
            StampTraceOptions {
                threshold: 115,
                adaptive_threshold: true,
                adaptive_block_size: 9,
                adaptive_bias: 10,
                ..StampTraceOptions::default()
            },
        )
        .unwrap();
        // Center of thick emblem must remain solid black, outer paper must stay white.
        assert_eq!(res.bgra[(20 * w + 20) * 4], 0);
        assert_eq!(res.bgra[(2 * w + 2) * 4], 255);
    }

    #[test]
    fn preserve_small_details_drops_far_dust_inside_enclosing_ring() {
        let w = 40usize;
        let h = 40usize;
        let mut raw = vec![255u8; w * h];
        // Large enclosing stamp frame around x=2..38, y=2..38
        for x in 2..38 {
            raw[2 * w + x] = 0;
            raw[37 * w + x] = 0;
        }
        for y in 2..38 {
            raw[y * w + 2] = 0;
            raw[y * w + 37] = 0;
        }
        // 2x2 dot right next to the left border (x=5..7, y=10..12, dist=3px <= 8px)
        for y in 10..12 {
            for x in 5..7 {
                raw[y * w + x] = 0;
            }
        }
        // 2x2 dust speck in the empty center (x=19..21, y=19..21, dist=17px > 8px)
        for y in 19..21 {
            for x in 19..21 {
                raw[y * w + x] = 0;
            }
        }
        let res = prepare_stamp_bgra(
            w,
            h,
            &pixels(&raw),
            StampTraceOptions {
                minimum_component_pixels: 10,
                preserve_small_details: true,
                ..StampTraceOptions::default()
            },
        )
        .unwrap();
        assert_eq!(res.bgra[(10 * w + 5) * 4], 0, "nearby detail should be kept");
        assert_eq!(res.bgra[(19 * w + 19) * 4], 255, "far dust inside ring must be removed");
    }

    #[test]
    fn contour_smoothing_preserves_1px_stroke_ends_and_thick_corners() {
        let w = 16usize;
        let h = 16usize;
        let mut raw = vec![255u8; w * h];
        // 1px horizontal stroke x=2..10, y=3
        for x in 2..10 {
            raw[3 * w + x] = 0;
        }
        // Thick 5x5 square x=5..10, y=8..13
        for y in 8..13 {
            for x in 5..10 {
                raw[y * w + x] = 0;
            }
        }
        let res = prepare_stamp_bgra(
            w,
            h,
            &pixels(&raw),
            StampTraceOptions {
                contour_smoothing: 2,
                ..StampTraceOptions::default()
            },
        )
        .unwrap();
        assert_eq!(res.bgra[(3 * w + 2) * 4], 0, "1px stroke left endpoint must remain");
        assert_eq!(res.bgra[(3 * w + 9) * 4], 0, "1px stroke right endpoint must remain");
        assert_eq!(res.bgra[(8 * w + 5) * 4], 0, "thick 90-degree corner must remain");
    }

    #[test]
    fn uniform_stroke_width_2px_does_not_collapse_to_1px() {
        let w = 24usize;
        let h = 20usize;
        let mut raw = vec![255u8; w * h];
        for y in 3..17 {
            for x in 9..15 {
                raw[y * w + x] = 0;
            }
        }
        let res = prepare_stamp_bgra(
            w,
            h,
            &pixels(&raw),
            StampTraceOptions {
                uniform_stroke_width: 2,
                ..StampTraceOptions::default()
            },
        )
        .unwrap();
        let row_width: usize = (0..w).filter(|&x| res.bgra[(10 * w + x) * 4] == 0).count();
        assert_eq!(row_width, 2, "expected 2px uniform stroke, got {row_width}");
    }

    #[test]
    fn subpixel_snap_respects_filtered_luminance_when_contrast_is_applied() {
        let w = 12usize;
        let h = 12usize;
        let mut lum = vec![255u8; w * h];
        for y in 3..9 {
            for x in 3..9 {
                lum[y * w + x] = if x == 3 || x == 8 || y == 3 || y == 8 { 140 } else { 0 };
            }
        }
        let (mask, geometry) = trace_luma_with_regions(
            w,
            h,
            &lum,
            StampTraceOptions {
                threshold: 160,
                contrast: 40,
                ..StampTraceOptions::default()
            },
            StampVectorOptions {
                subpixel_snap: true,
                ..StampVectorOptions::default()
            },
            &[],
        )
        .unwrap();
        assert!(mask.iter().any(|&v| v));
        assert!(!geometry.regions.is_empty());
    }

    #[test]
    fn default_vector_options_trace_round_o_smoothly_like_inkscape() {
        let w = 48usize;
        let h = 48usize;
        let mut raw = vec![255u8; w * h];
        for y in 0..h {
            for x in 0..w {
                let dx = x as f64 + 0.5 - 24.0;
                let dy = y as f64 + 0.5 - 24.0;
                let r = (dx * dx + dy * dy).sqrt();
                if (10.0..=19.0).contains(&r) {
                    raw[y * w + x] = 0;
                }
            }
        }
        let (_, geometry) = trace_stamp_with_regions(
            w,
            h,
            &pixels(&raw),
            StampTraceOptions {
                threshold: 115,
                minimum_component_pixels: 2,
                ..StampTraceOptions::default()
            },
            StampVectorOptions::default(),
            &[],
            None,
        )
        .unwrap();
        assert_eq!(geometry.regions.len(), 2, "ring O should have outer + inner contour");
        // Smooth round ring must be represented predominantly by cubic Bezier curves, not faceted corners.
        assert!(geometry.cubics.len() >= 8, "expected smooth cubics on round O, got {}", geometry.cubics.len());
        let straight_edges = geometry
            .regions
            .iter()
            .flat_map(|r| r.edges.iter())
            .filter(|e| e[1] == 0)
            .count();
        assert_eq!(straight_edges, 0, "default Inkscape-aligned trace of round O must not emit corner facets");
    }

    #[test]
    fn polygon_region_masks_pixels_without_bleeding_bbox_corners() {
        let w = 24usize;
        let h = 24usize;
        let mut lum = vec![255u8; w * h];
        // Two square blocks: one at top-left (3..8, 3..8) outside triangle, one at center (10..15, 10..15) inside triangle.
        for y in 3..8 {
            for x in 3..8 {
                lum[y * w + x] = 160;
            }
        }
        for y in 10..15 {
            for x in 10..15 {
                lum[y * w + x] = 160;
            }
        }
        // Triangle covering center block only, even though its bounding box overlaps top-left block's bottom-right corner.
        let poly = vec![[9.0, 9.0], [18.0, 9.0], [12.0, 18.0]];
        let mut opts = StampTraceOptions::default();
        opts.threshold = 180;
        let region = StampRegion::from_polygon(1, "Poly".into(), RegionShape::Polygon, poly, opts, w, h).unwrap();
        let mask = prepare_mask_from_luma_with_regions(
            w,
            h,
            &lum,
            StampTraceOptions { threshold: 100, ..StampTraceOptions::default() },
            &[region],
        )
        .unwrap();
        assert!(!mask[5 * w + 5], "outside-polygon pixel inside bbox corner must keep base threshold");
        assert!(mask[12 * w + 12], "inside-polygon pixel must use region threshold");
    }

    #[test]
    fn straighten_hv_aligns_tilted_angular_letter_and_rotation_stays_isolated() {
        let w = 64usize;
        let h = 48usize;
        let mut lum = vec![255u8; w * h];
        // Left region: slightly tilted L-shape (~5 deg) at x=6..26, y=8..38
        let rad = 5.0_f64.to_radians();
        let (sin, cos) = rad.sin_cos();
        for y in 8..38 {
            for x in 6..26 {
                let lx = (x as f64 - 16.0) * cos + (y as f64 - 23.0) * sin;
                let ly = -(x as f64 - 16.0) * sin + (y as f64 - 23.0) * cos;
                let in_v = (-7.0..=-2.0).contains(&lx) && (-11.0..=11.0).contains(&ly);
                let in_h = (-7.0..=7.0).contains(&lx) && (6.0..=11.0).contains(&ly);
                if in_v || in_h {
                    lum[y * w + x] = 0;
                }
            }
        }
        // Right untouched block at x=42..54, y=14..32
        for y in 14..32 {
            for x in 42..54 {
                lum[y * w + x] = 0;
            }
        }

        let region = StampRegion::from_polygon(
            1,
            "TiltedL".into(),
            RegionShape::Rect,
            vec![[3.0, 5.0], [30.0, 5.0], [30.0, 42.0], [3.0, 42.0]],
            StampTraceOptions::default(),
            w,
            h,
        )
        .unwrap();
        let mut reg_straight = region.clone();
        reg_straight.straighten_hv = true;

        let (_, geo) = trace_luma_with_regions(
            w,
            h,
            &lum,
            StampTraceOptions::default(),
            StampVectorOptions::default(),
            &[reg_straight.clone()],
        )
        .unwrap();
        assert!(geo.regions.len() >= 2, "must preserve both outside untouched block and straightened region");
        // Strictly 90-deg orthogonal check relative to the letter's own tilted orientation: zero cubics and all edges parallel/perpendicular to each other.
        let mut isolated_lum = lum.clone();
        for y in 14..32 {
            for x in 42..54 {
                isolated_lum[y * w + x] = 255;
            }
        }
        let (_, rect_geo) = trace_luma_with_regions(
            w,
            h,
            &isolated_lum,
            StampTraceOptions::default(),
            StampVectorOptions::default(),
            &[reg_straight],
        )
        .unwrap();
        assert!(rect_geo.cubics.is_empty(), "straighten_hv must remove all Bezier curves");
        let mut ref_dir: Option<[f64; 2]> = None;
        for r in &rect_geo.regions {
            for edge in &r.edges {
                assert_eq!(edge[1], 0, "all edges must be straight lines");
                let n0 = &rect_geo.nodes[edge[3] as usize];
                let n1 = &rect_geo.nodes[edge[4] as usize];
                let dx = n1.x - n0.x;
                let dy = n1.y - n0.y;
                let len = dx.hypot(dy);
                if len < 1e-4 {
                    continue;
                }
                let u = [dx / len, dy / len];
                if let Some(ref_u) = ref_dir {
                    let dot = (u[0] * ref_u[0] + u[1] * ref_u[1]).abs();
                    let ortho_err = dot.min((1.0 - dot).abs());
                    assert!(
                        ortho_err < 1e-3,
                        "every straightened L-edge must be parallel or perpendicular to the letter frame (dot={dot:.4})"
                    );
                } else {
                    ref_dir = Some(u);
                }
            }
        }
        assert!(ref_dir.is_some());
    }

    #[test]
    fn mirror_symmetry_reconstructs_missing_half_inside_region() {
        let w = 24usize;
        let h = 24usize;
        let mut lum = vec![255u8; w * h];
        // Left half of a vertical symmetric mark at x=6..10, y=6..18; right half empty.
        for y in 6..18 {
            for x in 6..10 {
                lum[y * w + x] = 0;
            }
        }
        let mut region = StampRegion::from_polygon(
            1,
            "Sym".into(),
            RegionShape::Rect,
            vec![[4.0, 4.0], [20.0, 4.0], [20.0, 20.0], [4.0, 20.0]],
            StampTraceOptions::default(),
            w,
            h,
        )
        .unwrap();
        region.symmetry = Some(SymmetryMode::LeftToRight);
        let mask = prepare_mask_from_luma_with_regions(w, h, &lum, StampTraceOptions::default(), &[region]).unwrap();
        // Mirror across object ink center x=8 -> x=8..10 inside region must be black (not region center x=12 -> x=14..18).
        for y in 6..18 {
            for x in 8..10 {
                assert!(mask[y * w + x], "right half of object ({x},{y}) should mirror around object center x=8");
            }
        }
        assert!(!mask[10 * w + 16], "empty right margin far from object should stay background");
    }

    #[test]
    fn slanted_a_letter_keeps_slanted_legs_and_sharp_corners_when_straightened() {
        let mut geo = FittedGeometry {
            cubic_storage_slots: 0,
            cubics: vec![],
            nodes: vec![
                FitNode { x: 10.0, y: 30.0, kind: 0, cubic: -1 },
                FitNode { x: 18.0, y: 10.2, kind: 0, cubic: -1 },
                FitNode { x: 19.2, y: 9.8, kind: 0, cubic: -1 }, // tiny blunt apex cap
                FitNode { x: 27.0, y: 30.0, kind: 0, cubic: -1 },
            ],
            regions: vec![FitRegion {
                bgra: [0, 0, 0, 255],
                pixel_count: 100,
                color_index: 0,
                parent: -1,
                contour: vec![0, 1, 2, 3],
                boundary: vec![],
                edges: vec![
                    [0, 0, -1, 0, 1, 0, 1],
                    [1, 0, -1, 1, 2, 1, 2],
                    [2, 0, -1, 2, 3, 2, 3],
                    [3, 0, -1, 3, 0, 3, 0],
                ],
            }],
        };
        straighten_fitted_geometry(&mut geo);
        assert!(geo.cubics.is_empty());
        assert_eq!(geo.regions[0].contour.len(), 3, "blunt apex cap should collapse into sharp 3-corner triangle");
    }

    #[test]
    fn custom_stamp_color_exports_svg_pdf_and_png() {
        let color = parse_hex_rgb("#1d4ed8").unwrap();
        assert_eq!(color, [0x1D, 0x4E, 0xD8]);
        assert_eq!(format_rgb_hex(color), "#1D4ED8");

        let w = 16usize;
        let h = 16usize;
        let mut mask = vec![false; w * h];
        for y in 4..12 {
            for x in 4..12 {
                mask[y * w + x] = true;
            }
        }
        let geometry = crate::potrace::trace_binary_potrace(w, h, &mask, PotraceConfig::default()).unwrap();
        let input = VectorOutputInput::new(&geometry, w as i64, h as i64);
        let svg = crate::svg::export_stamp_svg_with_color(&input, color).unwrap();
        assert!(svg.contains("fill=\"#1d4ed8\""));
        let pdf = crate::pdf::export_stamp_pdf_with_color(&input, color).unwrap();
        let pdf_txt = String::from_utf8_lossy(&pdf);
        assert!(pdf_txt.contains(" rg\r\n") && !pdf_txt.contains("0 0 0 rg"));
        let png = export_stamp_transparent_png_with_color(w, h, None, Some(&geometry), 1.0, color).unwrap();
        assert!(png.starts_with(b"\x89PNG"));

        let w_43mm_pt = 43.0 * 72.0 / 25.4;
        let scaled_png = export_stamp_transparent_png_with_physical_size(
            1016,
            1016,
            Some(&vec![0u8; 1016 * 1016 * 4]),
            None,
            1.0,
            color,
            Some((w_43mm_pt, w_43mm_pt)),
        )
        .unwrap();
        let (dx, dy) = crate::pixel_input::extract_image_dpi(&scaled_png).expect("PNG pHYs should encode physical DPI");
        assert!((dx - 600.15).abs() < 1.0 && (dy - 600.15).abs() < 1.0, "got DPI {dx}x{dy}");
    }

    #[test]
    fn white_cutout_region_straighten_leaves_zero_seam_cuts() {
        let w = 64usize;
        let h = 64usize;
        let mut lum = vec![255u8; w * h];
        // Solid black stamp background from (4,4) to (60,60)
        for y in 4..60 {
            for x in 4..60 {
                lum[y * w + x] = 0;
            }
        }
        // White square cutout inside black ink (18..46, 18..46) with rounded corners
        for y in 18..46 {
            for x in 18..46 {
                let dx = if x < 22 { 22 - x } else if x > 41 { x - 41 } else { 0 };
                let dy = if y < 22 { 22 - y } else if y > 41 { y - 41 } else { 0 };
                if dx * dx + dy * dy <= 16 {
                    lum[y * w + x] = 255;
                }
            }
        }
        let mut region = StampRegion::from_polygon(
            1,
            "Cutout".into(),
            RegionShape::Polygon,
            vec![[10.0, 10.0], [54.0, 10.0], [54.0, 54.0], [10.0, 54.0]],
            StampTraceOptions::default(),
            w,
            h,
        )
        .unwrap();
        region.straighten_hv = true;

        let (_, geo) = trace_luma_with_regions(
            w,
            h,
            &lum,
            StampTraceOptions::default(),
            StampVectorOptions::default(),
            &[region],
        )
        .unwrap();
        assert_eq!(
            geo.regions.len(),
            2,
            "must have only outer black stamp + inner white cutout with ZERO seam cut contours (got {})",
            geo.regions.len()
        );
        let hole = geo.regions.iter().find(|r| r.bgra[0] >= 128).expect("inner white cutout must exist");
        assert!(hole.edges.iter().all(|e| e[1] == 0), "straightened white cutout must have no Bezier curves");
    }

    #[test]
    fn straighten_scales_cleanly_on_4k_rounded_letter() {
        // 500 x 700 px tilted rectangle (6 deg) on a 4K+ canvas with 12-16 px beveled corners
        let rad = 6.0_f64.to_radians();
        let (sin, cos) = rad.sin_cos();
        let rot = |u: f64, v: f64| -> [f64; 2] {
            [2400.0 + u * cos - v * sin, 2200.0 + u * sin + v * cos]
        };
        let hw = 250.0;
        let hh = 350.0;
        let bevel = 14.0;
        let pts = [
            rot(-hw + bevel, -hh),
            rot(hw - bevel, -hh),
            rot(hw, -hh + bevel),
            rot(hw, hh - bevel),
            rot(hw - bevel, hh),
            rot(-hw + bevel, hh),
            rot(-hw, hh - bevel),
            rot(-hw, -hh + bevel),
        ];
        let count = pts.len();
        let mut geo = FittedGeometry {
            cubic_storage_slots: 0,
            cubics: vec![],
            nodes: pts.iter().map(|&[x, y]| FitNode { x, y, kind: 0, cubic: -1 }).collect(),
            regions: vec![FitRegion {
                bgra: [0, 0, 0, 255],
                pixel_count: 350000,
                color_index: 0,
                parent: -1,
                contour: (0..count).collect(),
                boundary: vec![],
                edges: (0..count)
                    .map(|i| [i as i64, 0, -1, i as i64, ((i + 1) % count) as i64, i as i64, ((i + 1) % count) as i64])
                    .collect(),
            }],
        };
        straighten_fitted_geometry(&mut geo);
        assert!(geo.cubics.is_empty());
        assert_eq!(
            geo.regions[0].contour.len(),
            4,
            "all 4 beveled corners on 4K scale must collapse into 4 sharp orthogonal vertices"
        );
    }
}
