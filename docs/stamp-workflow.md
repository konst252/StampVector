# Stamp-focused workflow

## Purpose

Turn monochrome and near-monochrome raster artwork into a clean, black, transparent-background vector suitable for stamp and rubber engraving preparation.

## Main workflow

1. Open a raster image or a PDF and choose a PDF page.
2. Show the original and the vector preview side by side.
3. Adjust tracing parameters with a live preview.
4. Optionally select one or more regions with a rectangle or a freehand outline and use region-specific parameters (especially for lettering).
5. Compare the vector over the original with adjustable overlay opacity and preview color.
6. Undo changes or restore the original trace.
7. Export a black SVG with transparent background and no embedded raster data.

## Tracing controls

- Brightness threshold for converting gray pixels to black/white (`stamp_trace::prepare_stamp_bgra`, default `115` ≈ Inkscape `0.450`).
- Speckle removal (`turdsize`, default `2`), with `preserve_small_details` so punctuation and small lettering details near strokes are kept while distant noise specks are removed.
- Fast pure-Rust Potrace vectorization (`potrace::trace_binary_potrace_guided`) with Inkscape-compatible controls: `alphamax` corner smoothing (`0.00–1.34`, default `1.00`), `smooth_max_step` (`0..16` px, default `4`, smoothing tiny jagged steps while preserving large sharp font/frame corners), `subpixel_snap` (default `true`, snapping polygon vertices onto continuous grayscale edges), and `opttolerance` curve optimization (`0.00–1.00`, default `0.20`).
- Optional per-region or global uniform stroke equalization (`uniform_stroke_width`: `0` = off, `-1` = auto median, `2..32` = target stroke px) via Zhang-Suen topological thinning + Euclidean distance reconstruction on the active ink bounding box.
- Invert source.
- Element-width correction (expand/shrink filled black regions) implemented via O(W×H) exact squared Euclidean distance transform in source pixels (`-32..=32` in engine, `-16..=16` in StampVector UI).
- Opt-in additional filters available in the engine/CLI: local integral-image adaptive thresholding, median background denoise, contrast, sharpening, broken-line repair (morphological closing), and binary contour smoothing.
- Two-stage responsive preview: dragging sliders updates the fast raster preview in background without waiting for vector tracing, and releasing triggers Potrace tracing + caches rasterized `vector_preview` / `vector_mask` (`RenderImage` / GPU-tinted overlay) so pan and zoom stay smooth without CPU re-tessellation; changing settings preserves zoom and pan unless a new image or changed dimensions are loaded.
- CLI (`openvector-cli vectorize`) exposes full parity flags (`--stamp`, `--stamp-threshold`, `--stamp-min-pixels`, `--stamp-preserve-details`, `--stamp-invert`, `--stamp-thickness`, `--stamp-alphamax`, `--stamp-opttolerance`, `--stamp-regions`, `--pdf-page`, `--pdf-dpi`, etc.).
- Desktop on Windows (`openvector_gui::win2d`) runs a lightweight native Win32/GDI double-buffered 2D UI (`StretchDIBits` + `AlphaBlend` + `PolyBezier`) without DirectX 11/GPUI shader overhead, keeping instant startup and responsive pan/zoom on older PCs. Non-Windows desktop builds and WASI web builds (`browser::start_openvector`) use the GPUI `OpenVectorApp::enable_stamp_only_mode` UI backed by the exact same `openvector` Potrace engine, while `OpenVectorApp::with_preferences` preserves compatibility for automated GUI regression tests.

## Lettering and regions

- Rectangular region selection directly on the canvas (`Область` tool).
- Independent per-region preprocessing options (`threshold`, `minimum_component_pixels`, `preserve_small_details`, `invert`, `thickness_pixels`, and advanced filters) plus optional per-region curve smoothing/fitting (`smoothness`, `curve_complexity`, `detect_corners`).
- Highlighted/isolated region inspection and one-click zoom to region.
- Preserve the original letter shapes; do not OCR and replace text with fonts.
- Merge all traced regions into one `FittedGeometry` (`merge_fitted_geometries`) and export one compound `<path fill="#000000" fill-rule="evenodd">` SVG retaining holes/counters.

## Preview and interaction

- Three comparison modes sharing synchronized zoom and pan:
  1. **Рядом (Side-by-side)**: original on the left, processed raster + traced vector result on the right.
  2. **Переключение (Toggle)**: instant toggle (button or `Space`) between original and result.
  3. **Наложение (Overlay)**: traced vector overlaid on original with selectable color, opacity slider (`0%–100%`), and quick original/vector visibility toggles.
- Resizable right settings panel via draggable splitter.
- Undo/redo stack (`Ctrl+Z` / `Ctrl+Y`), reset settings, and restore-to-original actions.

## Input and Output

- Raster formats: PNG, JPEG, BMP, TIFF, GIF.
- PDF import (`pdf_input`): page count inspection and selectable page + rasterization DPI (150 / 300 / 600 DPI). On Windows uses built-in `Windows.Data.Pdf` WinRT API with no external DLLs; on Unix-like systems uses `pdftoppm` if available; WASI browser builds require PNG/raster conversion beforehand.
- Export formats in Stamp Workspace: clean `#000000` compound-path SVG (`fill-rule="evenodd"`, transparent background, no embedded raster/groups/gradients) and transparent-background PNG preview (`export_stamp_transparent_png`).
- CLI (`openvector-cli vectorize`) exposes parity flags (`--stamp`, `--stamp-threshold`, `--stamp-min-pixels`, `--stamp-preserve-details`, `--stamp-invert`, `--stamp-thickness`, `--stamp-adaptive`, `--stamp-regions`, `--pdf-page`, `--pdf-dpi`, etc.).

## Out of scope for the focused UI

- Batch processing.
- Multicolor tracing and palette editing.
- General-purpose segmentation and background-removal workflows.
- Manual recoloring and unrelated image-editing tools.
- Physical output-size setup.

## Repository findings and implementation constraints

- The existing OpenVector engine is a multi-stage image classification, segmentation, contour smoothing and curve-fitting pipeline. It does not expose Inkscape's brightness threshold, speckle, smooth-corners and optimize controls as direct one-to-one settings.
- A dedicated `export_stamp_svg` writer now emits one black compound `<path>` with `fill-rule="evenodd"`, intended to preserve holes/counters. Tests cover a simple shape and a nested black/white/black counter structure; full visual validation remains outstanding.
- The repository contains a PDF vector exporter, but the image-input decoder currently accepts PNG, BMP, JPEG, GIF and TIFF only. PDF page rasterization/import is a separate capability that must be added and tested.
- Preserve the existing engine and unrelated code until the focused workflow is verified. Hide unused features from the main UI rather than deleting shared processing components prematurely.

## Acceptance checks

- A black/white logo traces with no background and no embedded raster.
- Threshold and width-correction unit tests cover grayscale conversion, alpha compositing, inversion, speckle removal and simple morphology.
- Gray anti-aliased edges can be controlled by the threshold.
- Speckle removal does not silently erase small punctuation or letter counters at conservative settings.
- Lettering regions can use stricter fitting than the illustration.
- Overlay comparison makes contour drift visible at high zoom.
- Export contains one compound SVG path with correct holes and black fill.
- Undo/restore returns to the previous or original trace without reopening the source.
- PDF page selection rasterizes at sufficient resolution and produces the same downstream trace workflow as a raster input.
