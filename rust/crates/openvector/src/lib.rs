#![cfg_attr(target_os = "wasi", feature(wasi_ext))]
//! OpenVector engine. Each module ports the JavaScript module of the same
//! name in `src/`, which is the verified differential reference. Native
//! capture fixtures in `test/fixtures` are the specification.

pub mod ai;
pub mod arctangent;
pub mod automatic_colors;
pub mod background_editor;
pub mod batch_queue;
pub mod batch_runner;
pub mod bitmap_codecs;
pub mod bitmap_export;
pub mod bitmap_raster;
pub mod blend_solver;
pub mod blending;
pub mod bmp_input;
pub mod contour_corners;
pub mod contour_fitting;
pub mod contour_initialization;
pub mod contour_neighborhoods;
pub mod contour_smoothing;
pub mod contours;
pub mod decimal_format;
pub mod document_controls;
pub mod dxf;
pub mod dxf_container;
pub mod editor_input;
pub mod emf;
pub mod eps;
pub mod export_options;
pub mod extended_arithmetic;
mod fast_fixed;
pub mod fitting;
pub mod gif_input;
pub mod image_classification;
pub mod image_document;
pub mod image_input;
pub mod image_measurement;
pub mod image_measurement_kernel;
pub mod image_pipeline;
pub mod image_preparation;
pub mod image_resize;
pub mod jpeg_coefficients;
pub mod jpeg_input;
pub mod palette;
pub mod pdf;
pub mod pdf_input;
pub mod pdf_vector;
pub mod pixel_input;
pub mod pixel_map;
pub mod potrace;
pub mod profile_palette;
pub mod region_data;
pub mod saved_profiles;
pub mod segmentation;
pub mod segmentation_editor;
pub mod segmentation_state;
pub mod settings;
pub mod settings_profile;
pub mod shadow_classification;
pub mod smoothing;
pub mod smoothing_repair;
pub mod stamp_trace;
pub mod source_history;
pub mod subpixel;
pub mod svg;
pub mod task_cancellation;
pub mod tiff_fax;
pub mod tiff_input;
pub mod tiff_legacy_codecs;
pub mod vector_file;
pub mod vector_output;

/// Browser instances each own a private filesystem and have no OS process ID.
pub fn filesystem_process_id() -> u32 {
    #[cfg(target_os = "wasi")]
    { 0 }
    #[cfg(not(target_os = "wasi"))]
    { std::process::id() }
}
