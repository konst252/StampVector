//! Stamp-oriented monochrome preprocessing, region composition, and vector merging.
//!
//! Converts grayscale/color/transparent artwork to opaque black and white pixels.
//! Foreground is black. Supports speckle removal (with optional detail protection),
//! adaptive thresholding, noise reduction, contrast/sharpness, broken-line repair,
//! fast O(W*H) circular thickness dilation/erosion, binary contour smoothing,
//! per-region overrides, and merging traced geometries without losing letter holes.

use crate::bitmap_codecs::encode_png;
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

/// Independent processing region in source pixel coordinates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StampRegion {
    pub id: u64,
    pub name: String,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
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
            smooth_max_step: 4.0,
            subpixel_snap: true,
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

    Ok(black)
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
    let mut black = prepare_mask_from_luma(width, height, source_lum, base)?;
    for region in regions {
        let rx0 = region.x.min(width);
        let ry0 = region.y.min(height);
        let rx1 = region.x.saturating_add(region.width).min(width);
        let ry1 = region.y.saturating_add(region.height).min(height);
        if rx1 <= rx0 || ry1 <= ry0 {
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
        let processed = prepare_mask_from_luma(pw, ph, &crop, region.options)?;
        let inner_x = rx0 - px0;
        let inner_y = ry0 - py0;
        let rw = rx1 - rx0;
        for row in 0..(ry1 - ry0) {
            let src_start = (inner_y + row) * pw + inner_x;
            let dst_start = (ry0 + row) * width + rx0;
            black[dst_start..dst_start + rw].copy_from_slice(&processed[src_start..src_start + rw]);
        }
    }
    Ok(black)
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
    let composite_mask = prepare_mask_from_luma_with_regions(width, height, source_lum, base, regions)?;
    let geometry = trace_mask_with_regions(
        width,
        height,
        source_lum,
        base,
        &composite_mask,
        base_vector,
        regions,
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
    source_lum: &[u8],
    base: StampTraceOptions,
    composite_mask: &[bool],
    base_vector: StampVectorOptions,
    regions: &[StampRegion],
) -> Result<FittedGeometry, String> {
    let base_guide = can_subpixel_snap(base, base_vector).then_some(LumaEdgeGuide {
        width,
        height,
        lum: source_lum,
        threshold: base.threshold,
    });

    let custom_regions: Vec<&StampRegion> = regions
        .iter()
        .filter(|r| {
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
                    || r.options.threshold != base.threshold
                    || r.options.uniform_stroke_width != 0)
        })
        .collect();

    if custom_regions.is_empty() {
        return trace_binary_potrace_guided(
            width,
            height,
            composite_mask,
            potrace_config_for(base_vector),
            base_guide,
        );
    }

    let mut base_mask = composite_mask.to_vec();
    for r in &custom_regions {
        let rx0 = r.x.min(width);
        let ry0 = r.y.min(height);
        let rx1 = r.x.saturating_add(r.width).min(width);
        let ry1 = r.y.saturating_add(r.height).min(height);
        for y in ry0..ry1 {
            base_mask[y * width + rx0..y * width + rx1].fill(false);
        }
    }

    let mut parts: Vec<(FittedGeometry, f64, f64)> = Vec::new();
    if base_mask.iter().any(|&v| v) {
        let base_geo = trace_binary_potrace_guided(
            width,
            height,
            &base_mask,
            potrace_config_for(base_vector),
            base_guide,
        )?;
        parts.push((base_geo, 0.0, 0.0));
    }

    const PAD: usize = 2;
    for r in custom_regions {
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
        for row in 0..rh {
            for col in 0..rw {
                let src_idx = (ry0 + row) * width + (rx0 + col);
                let dst_idx = (row + PAD) * cw + (col + PAD);
                crop_lum[dst_idx] = source_lum[src_idx];
                if composite_mask[src_idx] {
                    has_ink = true;
                    canvas[dst_idx] = true;
                }
            }
        }
        if !has_ink {
            continue;
        }
        let region_vec = StampVectorOptions {
            alphamax: r.alphamax.unwrap_or(base_vector.alphamax),
            smooth_max_step: r.smooth_max_step.unwrap_or(base_vector.smooth_max_step),
            subpixel_snap: r.subpixel_snap.unwrap_or(base_vector.subpixel_snap),
            opttolerance: r.opttolerance.unwrap_or(base_vector.opttolerance),
            smoothness: r.smoothness.unwrap_or(base_vector.smoothness),
            curve_complexity: r.curve_complexity.unwrap_or(base_vector.curve_complexity),
            detect_corners: r.detect_corners.unwrap_or(base_vector.detect_corners),
            smoothing_anti_alias: base_vector.smoothing_anti_alias,
        };
        let region_guide = can_subpixel_snap(r.options, region_vec).then_some(LumaEdgeGuide {
            width: cw,
            height: ch,
            lum: &crop_lum,
            threshold: r.options.threshold,
        });
        let geo = trace_binary_potrace_guided(
            cw,
            ch,
            &canvas,
            potrace_config_for(region_vec),
            region_guide,
        )?;
        parts.push((geo, rx0 as f64 - PAD as f64, ry0 as f64 - PAD as f64));
    }

    if parts.is_empty() {
        return trace_binary_potrace_guided(
            width,
            height,
            composite_mask,
            potrace_config_for(base_vector),
            base_guide,
        );
    }
    merge_fitted_geometries(&parts)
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

/// Render traced black vector geometry into straight BGRA pixels (for fast GPU preview or PNG export).
pub fn render_stamp_vector_bgra(
    width: usize,
    height: usize,
    geometry: &FittedGeometry,
    scale: f64,
    transparent_bg: bool,
) -> Result<(usize, usize, Vec<u8>), String> {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let mut input = VectorOutputInput::new(geometry, width as i64, height as i64);
    input.layout = Layout::Cutouts;
    let options = read_vector_output(&input, "Stamp Raster").map_err(|e| e.to_string())?;
    let mut collector = BlackStampRasterCollector { fills: Vec::new() };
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
    if let Some(geometry) = geometry {
        let (out_w, out_h, bgra) = render_stamp_vector_bgra(width, height, geometry, scale, true)?;
        return encode_png(out_w as i64, out_h as i64, &bgra, true).map_err(|e| e.to_string());
    }
    let bgra = binary_bgra.ok_or("Сначала загрузите или обработайте изображение штампа.")?;
    if width == 0 || height == 0 || bgra.len() != width * height * 4 {
        return Err("Некорректные размеры растра для экспорта PNG.".into());
    }
    let mut transparent = Vec::with_capacity(bgra.len());
    for pixel in bgra.chunks_exact(4) {
        if pixel[0] < 128 {
            transparent.extend_from_slice(&[0, 0, 0, 255]);
        } else {
            transparent.extend_from_slice(&[0, 0, 0, 0]);
        }
    }
    encode_png(width as i64, height as i64, &transparent, true).map_err(|e| e.to_string())
}

struct BlackStampRasterCollector {
    fills: Vec<RasterPath>,
}

impl VectorWriter for BlackStampRasterCollector {
    type Error = VectorOutputError;
    fn accept_color(&mut self, color: &[u8; 4]) -> bool {
        color[3] > 10 && color[0] < 128 && color[1] < 128 && color[2] < 128
    }
    fn begin_shape(&mut self, _: &[u8; 4], _: bool) -> Result<(), Self::Error> {
        self.fills.push(RasterPath {
            color: [0, 0, 0, 255],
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
    for y in 0..height {
        let mut row_sum = 0u64;
        for x in 0..width {
            row_sum += lum[y * width + x] as u64;
            integral[(y + 1) * stride + (x + 1)] = integral[y * stride + (x + 1)] + row_sum;
        }
    }
    let radius = (options.adaptive_block_size.clamp(5, 151) / 2).max(1);
    let threshold_shift = (options.threshold as i32 - 128) / 2;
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
            let count = ((x1 - x0) * (y1 - y0)) as u64;
            let mean = (sum / count) as i32;
            let cutoff = (mean - options.adaptive_bias + threshold_shift).clamp(0, 255) as u8;
            mask[y * width + x] = lum[y * width + x] <= cutoff;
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

    let radius = if target_width > 0 {
        ((target_width.clamp(1, 32) as f64) - 1.0) * 0.5
    } else if let Some(ref d2) = bg_dist_sq {
        let mut radii: Vec<f64> = skel
            .iter()
            .enumerate()
            .filter_map(|(i, &s)| s.then(|| (d2[i].sqrt() - 1.0).max(0.0)))
            .collect();
        if radii.is_empty() {
            return;
        }
        radii.sort_unstable_by(|a, b| a.total_cmp(b));
        radii[radii.len() / 2]
    } else {
        return;
    };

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

fn smooth_binary_mask(mask: &mut Vec<bool>, width: usize, height: usize, passes: u8) {
    if width < 3 || height < 3 {
        return;
    }
    let mut next = mask.clone();
    for _ in 0..passes {
        next.copy_from_slice(mask);
        for y in 1..height - 1 {
            for x in 1..width - 1 {
                let idx = y * width + x;
                let current = mask[idx];
                let mut same_neighbors = 0u8;
                for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        let ny = (y as i32 + dy) as usize;
                        let nx = (x as i32 + dx) as usize;
                        if mask[ny * width + nx] == current {
                            same_neighbors += 1;
                        }
                    }
                }
                // Flip isolated staircase tips (>=6 disagreeing 8-neighbors) while keeping 1px strokes intact.
                if same_neighbors <= 2 {
                    next[idx] = !current;
                }
            }
        }
        std::mem::swap(mask, &mut next);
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
    let mut components: Vec<(Vec<usize>, [usize; 4])> = Vec::new();

    for start in 0..mask.len() {
        if !mask[start] || visited[start] {
            continue;
        }
        queue.clear();
        let mut component = Vec::new();
        queue.push(start);
        visited[start] = true;
        let mut min_x = width;
        let mut min_y = height;
        let mut max_x = 0usize;
        let mut max_y = 0usize;

        let mut cursor = 0;
        while cursor < queue.len() {
            let index = queue[cursor];
            cursor += 1;
            component.push(index);
            let x = index % width;
            let y = index / width;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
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
        components.push((component, [min_x, min_y, max_x, max_y]));
    }

    let large_boxes: Vec<[usize; 4]> = if preserve_small_details {
        components
            .iter()
            .filter(|(c, _)| c.len() >= minimum)
            .map(|(_, bbox)| *bbox)
            .collect()
    } else {
        Vec::new()
    };

    const DETAIL_PROXIMITY_PX: usize = 8;
    for (component, bbox) in components {
        if component.len() >= minimum {
            continue;
        }
        let keep = preserve_small_details
            && component.len() >= 2
            && large_boxes.iter().any(|lb| {
                bbox[0] <= lb[2] + DETAIL_PROXIMITY_PX
                    && bbox[2] + DETAIL_PROXIMITY_PX >= lb[0]
                    && bbox[1] <= lb[3] + DETAIL_PROXIMITY_PX
                    && bbox[3] + DETAIL_PROXIMITY_PX >= lb[1]
            });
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
}
