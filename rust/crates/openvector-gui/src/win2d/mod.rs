mod ffi;
mod paint;
mod worker;

use std::{
    ffi::c_void,
    path::{Path, PathBuf},
    sync::Arc,
};
use openvector::{
    contour_fitting::FittedGeometry,
    pdf::export_stamp_pdf_with_physical_size,
    pdf_input::PdfInfo,
    pixel_input::{MM_PER_INCH, POINTS_PER_INCH},
    stamp_trace::{
        detect_region_object_center_from_luma, export_stamp_transparent_png_with_physical_size,
        format_rgb_hex, render_stamp_vector_viewport_bgra,
        render_stamp_vector_viewport_premul_bgra, RegionShape, StampRegion, StampTraceOptions,
        StampVectorOptions, SymmetryMode, DEFAULT_STAMP_COLORS,
    },
    svg::{export_stamp_svg, export_stamp_svg_with_physical_size},
    vector_output::VectorOutputInput,
};
use ffi::*;
use paint::*;
use worker::{tint_mask_on_white, LoadedImage, ReleaseInfo, StampWorker, WorkerCommand, WorkerEvent, WM_APP_WORKER};

#[derive(Clone, Copy, Debug)]
struct CanvasView {
    zoom: f64,
    origin_x: f64,
    origin_y: f64,
    img_w: f64,
    img_h: f64,
    area_w: f64,
    area_h: f64,
}

impl Default for CanvasView {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            origin_x: 0.0,
            origin_y: 0.0,
            img_w: 0.0,
            img_h: 0.0,
            area_w: 0.0,
            area_h: 0.0,
        }
    }
}

impl CanvasView {
    fn fit_scale(&self) -> f64 {
        if self.img_w <= 0.0 || self.img_h <= 0.0 || self.area_w <= 0.0 || self.area_h <= 0.0 {
            return 1.0;
        }
        ((self.area_w - 24.0).max(32.0) / self.img_w)
            .min((self.area_h - 24.0).max(32.0) / self.img_h)
            .clamp(0.05, 32.0)
    }

    fn fit(&mut self) {
        let z = self.fit_scale();
        self.zoom = z;
        self.origin_x = (self.area_w - self.img_w * z) * 0.5;
        self.origin_y = (self.area_h - self.img_h * z) * 0.5;
    }

    fn zoom_at(&mut self, local_x: f64, local_y: f64, factor: f64) {
        let old_z = self.zoom.max(1e-6);
        let new_z = (old_z * factor).clamp(0.05, 32.0);
        let img_x = (local_x - self.origin_x) / old_z;
        let img_y = (local_y - self.origin_y) / old_z;
        self.zoom = new_z;
        self.origin_x = local_x - img_x * new_z;
        self.origin_y = local_y - img_y * new_z;
    }

    fn resized(&mut self, area_w: f64, area_h: f64) {
        let old_w = self.area_w;
        let old_h = self.area_h;
        self.area_w = area_w;
        self.area_h = area_h;
        if old_w > 0.0 && old_h > 0.0 {
            self.origin_x += (area_w - old_w) * 0.5;
            self.origin_y += (area_h - old_h) * 0.5;
        }
    }
}

const BG_DARK: u32 = 0x14161b;
const SURFACE: u32 = 0x1b1e26;
const RAISED: u32 = 0x232732;
const BORDER: u32 = 0x2b303c;
const CONTROL: u32 = 0x20242e;
const CONTROL_HOVER: u32 = 0x2c3240;
const CONTROL_BORDER: u32 = 0x343b49;
const SELECTED_BG: u32 = 0x243456;
const ACCENT: u32 = 0x3b6cf6;
const ACCENT_HOVER: u32 = 0x4c7cf8;
const TEXT: u32 = 0xf3f5f8;
const MUTED: u32 = 0x8e98ab;
const PAPER: u32 = 0xffffff;
const PAPER_BORDER: u32 = 0xcbd5e1;
const DANGER: u32 = 0xef4444;

const HEADER_H: i32 = 46;
const TAB_BAR_H: i32 = 30;
const PALETTE_BAR_H: i32 = 34;
const FOOTER_H: i32 = 28;
const LEFT_W: i32 = 216;
const SPLITTER_W: i32 = 5;

const DEFAULT_CONTOUR_COLOR: u32 = 0xff6b00;
const STARTUP_FILE_COOKIE: usize = 0x5356_3135;
const TIMER_TRACE_RELEASE: usize = 1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CompareMode {
    SideBySide,
    Toggle,
    Overlay,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Pan,
    SelectRegion,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SliderKey {
    Threshold,
    MinPixels,
    Alphamax,
    SmoothStep,
    Opttolerance,
    Thickness,
    OverlayOpacity,
}

impl SliderKey {
    fn is_raster_only(self) -> bool {
        matches!(self, Self::Threshold | Self::MinPixels | Self::Thickness)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PdfImportMode {
    Vector,
    Raster,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PaletteTarget {
    Fill,
    Contour,
    Overlay,
}

#[derive(Clone, PartialEq)]
struct Snapshot {
    options: StampTraceOptions,
    vector_options: StampVectorOptions,
    regions: Vec<StampRegion>,
    baked_regions: Vec<StampRegion>,
    selected_regions: Vec<u64>,
    fill_color: [u8; 3],
    vector_applied: bool,
    pure_vector_pdf: bool,
    pure_vector_geometry: Option<Arc<FittedGeometry>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HandleKind {
    Move,
    SymmetryAxis,
    ResizeNW,
    ResizeN,
    ResizeNE,
    ResizeE,
    ResizeSE,
    ResizeS,
    ResizeSW,
    ResizeW,
}

impl HandleKind {
    fn cursor(self, horizontal_sym: bool) -> usize {
        match self {
            Self::Move => IDC_SIZEALL,
            Self::SymmetryAxis => if horizontal_sym { IDC_SIZENS } else { IDC_SIZEWE },
            Self::ResizeNW | Self::ResizeSE => IDC_SIZENWSE,
            Self::ResizeNE | Self::ResizeSW => IDC_SIZENESW,
            Self::ResizeN | Self::ResizeS => IDC_SIZENS,
            Self::ResizeE | Self::ResizeW => IDC_SIZEWE,
        }
    }
}

struct RegionManipState {
    pane_idx: usize,
    kind: HandleKind,
    region_id: u64,
    start_img: [f64; 2],
    orig_regions: Vec<(u64, usize, usize, usize, usize, Vec<[f64; 2]>, Option<f64>, Option<[f64; 2]>)>,
    orig_full_regions: Vec<StampRegion>,
    changed: bool,
}

struct VectorViewportCache {
    geo_ptr: usize,
    fill_color: [u8; 3],
    paper_w: i32,
    paper_h: i32,
    ox_bits: u64,
    oy_bits: u64,
    zoom_bits: u64,
    bgra: Vec<u8>,
}

struct OverlayViewportCache {
    geo_ptr: usize,
    tint_rgb: [u8; 3],
    paper_w: i32,
    paper_h: i32,
    ox_bits: u64,
    oy_bits: u64,
    zoom_bits: u64,
    bmp: OverlayBitmap,
}

#[derive(Clone)]
enum RegionDrawState {
    Rect { pane_idx: usize, x0: i32, y0: i32, x1: i32, y1: i32 },
    Lasso { pane_idx: usize, points: Vec<[f64; 2]> },
    Polygon { pane_idx: usize, points: Vec<[f64; 2]>, hover: [f64; 2] },
}

struct PdfModal {
    path: PathBuf,
    bytes: Arc<Vec<u8>>,
    info: PdfInfo,
    page_1based: usize,
    mode: PdfImportMode,
    dpi: u32,
    preview_req_id: u64,
    preview_page: usize,
    preview: Option<(usize, usize, Arc<Vec<u8>>)>,
}

#[derive(Clone)]
struct DocumentTab {
    source: LoadedImage,
    result_w: usize,
    result_h: usize,
    result_bgra: Option<Arc<Vec<u8>>>,
    vector_mask: Option<Arc<Vec<u8>>>,
    geometry: Option<Arc<FittedGeometry>>,
    pure_vector_pdf: bool,
    options: StampTraceOptions,
    vector_options: StampVectorOptions,
    regions: Vec<StampRegion>,
    baked_regions: Vec<StampRegion>,
    next_region_id: u64,
    selected_regions: Vec<u64>,
    isolate_region_preview: bool,
    fill_color: [u8; 3],
    contour_color: u32,
    overlay_color: u32,
    overlay_enabled: bool,
    overlay_only_original: bool,
    overlay_only_vector: bool,
    overlay_opacity: f32,
    show_paths: bool,
    path_stroke_width: i32,
    compare_mode: CompareMode,
    toggle_show_original: bool,
    palette_target: PaletteTarget,
    vector_applied: bool,
    history: Vec<Snapshot>,
    history_index: usize,
    view: CanvasView,
    status: String,
    status_error: bool,
}

#[derive(Clone, PartialEq, Eq)]
enum HitAction {
    Open,
    Paste,
    SaveSvg,
    SavePdf,
    SavePng,
    CheckUpdates,
    About,
    SwitchTab(usize),
    CloseTab(usize),
    Compare(CompareMode),
    ToggleOverlayEnabled,
    ToggleOverlayOnlyOriginal,
    ToggleOverlayOnlyVector,
    Tool(Tool),
    RegionShapeMode(RegionShape),
    ZoomFit,
    Zoom100,
    ZoomStep(i32),
    ToggleShowPaths,
    SetPathStrokeWidth(i32),
    SelectRegion(Option<u64>),
    DeleteRegion(u64),
    DeleteAllRegions,
    ToggleIsolateRegion,
    ZoomToRegion(u64),
    ToggleStraightenHV,
    RotateDelta(i32),
    RotateReset,
    ApplySymmetry(SymmetryMode),
    SetPaletteTarget(PaletteTarget),
    SelectPaletteColor([u8; 3]),
    OpenColorSpectrum,
    ApplyVector,
    ToggleInvert,
    ToggleSubpixelSnap,
    ToggleAdvanced,
    StepOption(SliderKey, i32),
    Slider(SliderKey, i32, i32),
    Undo,
    Redo,
    ResetSettings,
    ResetLeftSettings,
    RestoreOriginal,
    Splitter,
    CanvasPane(usize),
    PdfMode(PdfImportMode),
    PdfPageDelta(i32),
    PdfDpi(u32),
    PdfConfirm,
    PdfCancel,
}

struct HitItem {
    id: u32,
    rect: Rect,
    action: HitAction,
    enabled: bool,
    cursor: usize,
}

struct AppState {
    hwnd: HWND,
    worker: StampWorker,
    fonts: FontSet,
    backbuffer: BackBuffer,

    client_w: i32,
    client_h: i32,
    panel_width: i32,

    // Document & render caches
    tabs: Vec<DocumentTab>,
    active_tab: usize,
    source: Option<LoadedImage>,
    result_w: usize,
    result_h: usize,
    result_bgra: Option<Arc<Vec<u8>>>,
    vector_mask: Option<Arc<Vec<u8>>>,
    geometry: Option<Arc<FittedGeometry>>,
    pure_vector_pdf: bool,
    overlay_cache: Option<(Arc<Vec<u8>>, u32, OverlayBitmap)>,
    overlay_vp_cache: Option<OverlayViewportCache>,
    vector_vp_cache: Option<VectorViewportCache>,

    // Tracing parameters
    options: StampTraceOptions,
    vector_options: StampVectorOptions,
    show_advanced: bool,
    regions: Vec<StampRegion>,
    baked_regions: Vec<StampRegion>,
    next_region_id: u64,
    selected_regions: Vec<u64>,
    isolate_region_preview: bool,
    region_shape: RegionShape,
    fill_color: [u8; 3],
    palette_target: PaletteTarget,
    palette_colors: Vec<[u8; 3]>,
    custom_colors: [u32; 16],
    vector_applied: bool,
    history: Vec<Snapshot>,
    history_index: usize,

    // View & comparison state
    view: CanvasView,
    pane_bounds: [Rect; 2],
    pane_count: usize,
    compare_mode: CompareMode,
    toggle_show_original: bool,
    overlay_enabled: bool,
    overlay_only_original: bool,
    overlay_only_vector: bool,
    overlay_color: u32,
    overlay_opacity: f32,
    show_paths: bool,
    path_stroke_width: i32,
    contour_color: u32,
    tool: Tool,

    // Interaction state
    hits: Vec<HitItem>,
    hover_id: Option<u32>,
    canvas_cursor: usize,
    active_slider: Option<(SliderKey, i32, i32, Rect)>,
    splitter_drag: Option<(i32, i32)>,
    pan_drag: Option<(i32, i32, f64, f64)>,
    region_draw: Option<RegionDrawState>,
    region_manip: Option<RegionManipState>,
    mouse_tracking: bool,

    // Status & modal
    pdf_modal: Option<PdfModal>,
    pdf_preview_seq: u64,
    status: String,
    status_error: bool,
    busy: bool,
    latest_gen: u64,
    pending_final_trace: bool,
}

impl AppState {
    fn new(hwnd: HWND) -> Self {
        let options = StampTraceOptions {
            threshold: 115,
            minimum_component_pixels: 2,
            ..StampTraceOptions::default()
        };
        let vector_options = StampVectorOptions::default();
        let initial = Snapshot {
            options,
            vector_options,
            regions: Vec::new(),
            baked_regions: Vec::new(),
            selected_regions: Vec::new(),
            fill_color: [0, 0, 0],
            vector_applied: false,
            pure_vector_pdf: false,
            pure_vector_geometry: None,
        };
        let mut palette_colors: Vec<[u8; 3]> = DEFAULT_STAMP_COLORS.iter().map(|c| c.0).collect();
        palette_colors.extend_from_slice(&[
            [0xFF, 0x6B, 0x00], // Bright Orange (contour default)
            [0x00, 0xE5, 0xFF], // Bright Cyan
            [0xFA, 0xCC, 0x15], // Vivid Yellow
            [0x1E, 0x3A, 0x8A], // Navy
            [0x99, 0x1B, 0x1B], // Burgundy
            [0x0F, 0x76, 0x6E], // Teal
            [0x33, 0x41, 0x55], // Slate
        ]);
        Self {
            hwnd,
            worker: StampWorker::start(hwnd),
            fonts: FontSet::new(),
            backbuffer: BackBuffer::new(),
            client_w: 1280,
            client_h: 800,
            panel_width: 318,
            tabs: Vec::new(),
            active_tab: 0,
            source: None,
            result_w: 0,
            result_h: 0,
            result_bgra: None,
            vector_mask: None,
            geometry: None,
            pure_vector_pdf: false,
            overlay_cache: None,
            overlay_vp_cache: None,
            vector_vp_cache: None,
            options,
            vector_options,
            show_advanced: false,
            regions: Vec::new(),
            baked_regions: Vec::new(),
            next_region_id: 1,
            selected_regions: Vec::new(),
            isolate_region_preview: false,
            region_shape: RegionShape::Rect,
            fill_color: [0, 0, 0],
            palette_target: PaletteTarget::Fill,
            palette_colors,
            custom_colors: [0x00ffffff; 16],
            vector_applied: false,
            history: vec![initial],
            history_index: 0,
            view: CanvasView::default(),
            pane_bounds: [Rect::default(); 2],
            pane_count: 2,
            compare_mode: CompareMode::SideBySide,
            toggle_show_original: false,
            overlay_enabled: true,
            overlay_only_original: false,
            overlay_only_vector: false,
            overlay_color: 0xef4444,
            overlay_opacity: 0.60,
            show_paths: false,
            path_stroke_width: 1,
            contour_color: DEFAULT_CONTOUR_COLOR,
            tool: Tool::Pan,
            hits: Vec::new(),
            hover_id: None,
            canvas_cursor: IDC_ARROW,
            active_slider: None,
            splitter_drag: None,
            pan_drag: None,
            region_draw: None,
            region_manip: None,
            mouse_tracking: false,
            pdf_modal: None,
            pdf_preview_seq: 0,
            status: "Готово".into(),
            status_error: false,
            busy: false,
            latest_gen: 0,
            pending_final_trace: false,
        }
    }

    fn has_tab_bar(&self) -> bool {
        !self.tabs.is_empty()
    }

    fn body_top(&self) -> i32 {
        HEADER_H + if self.has_tab_bar() { TAB_BAR_H } else { 0 }
    }

    fn sync_active_tab(&mut self) {
        if let (Some(src), Some(tab)) = (&self.source, self.tabs.get_mut(self.active_tab)) {
            tab.source = src.clone();
            tab.result_w = self.result_w;
            tab.result_h = self.result_h;
            tab.result_bgra = self.result_bgra.clone();
            tab.vector_mask = self.vector_mask.clone();
            tab.geometry = self.geometry.clone();
            tab.pure_vector_pdf = self.pure_vector_pdf;
            tab.options = self.options;
            tab.vector_options = self.vector_options;
            tab.regions = self.regions.clone();
            tab.baked_regions = self.baked_regions.clone();
            tab.next_region_id = self.next_region_id;
            tab.selected_regions = self.selected_regions.clone();
            tab.isolate_region_preview = self.isolate_region_preview;
            tab.fill_color = self.fill_color;
            tab.contour_color = self.contour_color;
            tab.overlay_color = self.overlay_color;
            tab.overlay_enabled = self.overlay_enabled;
            tab.overlay_only_original = self.overlay_only_original;
            tab.overlay_only_vector = self.overlay_only_vector;
            tab.overlay_opacity = self.overlay_opacity;
            tab.show_paths = self.show_paths;
            tab.path_stroke_width = self.path_stroke_width;
            tab.compare_mode = self.compare_mode;
            tab.toggle_show_original = self.toggle_show_original;
            tab.palette_target = self.palette_target;
            tab.vector_applied = self.vector_applied;
            tab.history = self.history.clone();
            tab.history_index = self.history_index;
            tab.view = self.view;
            tab.status = self.status.clone();
            tab.status_error = self.status_error;
        }
    }

    fn load_from_tab_index(&mut self, idx: usize) {
        let Some(tab) = self.tabs.get(idx).cloned() else {
            return;
        };
        self.active_tab = idx;
        self.source = Some(tab.source.clone());
        self.result_w = tab.result_w;
        self.result_h = tab.result_h;
        self.result_bgra = tab.result_bgra;
        self.vector_mask = tab.vector_mask;
        self.geometry = tab.geometry;
        self.pure_vector_pdf = tab.pure_vector_pdf;
        self.overlay_cache = None;
        self.vector_vp_cache = None;
        self.options = tab.options;
        self.vector_options = tab.vector_options;
        self.regions = tab.regions;
        self.baked_regions = tab.baked_regions;
        self.next_region_id = tab.next_region_id;
        self.selected_regions = tab.selected_regions;
        self.isolate_region_preview = tab.isolate_region_preview;
        self.fill_color = tab.fill_color;
        self.contour_color = tab.contour_color;
        self.overlay_color = tab.overlay_color;
        self.overlay_enabled = tab.overlay_enabled;
        self.overlay_only_original = tab.overlay_only_original;
        self.overlay_only_vector = tab.overlay_only_vector;
        self.overlay_opacity = tab.overlay_opacity;
        self.show_paths = tab.show_paths;
        self.path_stroke_width = tab.path_stroke_width;
        self.compare_mode = tab.compare_mode;
        self.toggle_show_original = tab.toggle_show_original;
        self.palette_target = tab.palette_target;
        self.vector_applied = tab.vector_applied;
        self.history = tab.history;
        self.history_index = tab.history_index;
        self.view = tab.view;
        self.status = tab.status;
        self.status_error = tab.status_error;
        self.region_draw = None;
        self.region_manip = None;
        self.busy = false;
        self.worker.submit_load(WorkerCommand::SetSource { image: tab.source });
        self.compute_layout();
    }

    fn switch_tab(&mut self, idx: usize) {
        if idx == self.active_tab || idx >= self.tabs.len() {
            return;
        }
        self.sync_active_tab();
        self.load_from_tab_index(idx);
    }

    fn close_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            self.tabs.clear();
            self.active_tab = 0;
            self.source = None;
            self.result_w = 0;
            self.result_h = 0;
            self.result_bgra = None;
            self.vector_mask = None;
            self.geometry = None;
            self.pure_vector_pdf = false;
            self.overlay_cache = None;
            self.vector_vp_cache = None;
            self.regions.clear();
            self.baked_regions.clear();
            self.selected_regions.clear();
            self.isolate_region_preview = false;
            self.fill_color = [0, 0, 0];
            self.contour_color = DEFAULT_CONTOUR_COLOR;
            self.overlay_color = 0xef4444;
            self.overlay_enabled = true;
            self.overlay_only_original = false;
            self.overlay_only_vector = false;
            self.overlay_opacity = 0.60;
            self.show_paths = false;
            self.path_stroke_width = 1;
            self.compare_mode = CompareMode::SideBySide;
            self.toggle_show_original = false;
            self.palette_target = PaletteTarget::Fill;
            self.vector_applied = false;
            self.region_draw = None;
            self.region_manip = None;
            self.status = "Готово".into();
            self.status_error = false;
            self.compute_layout();
            return;
        }
        self.sync_active_tab();
        self.tabs.remove(idx);
        let next_idx = if idx < self.active_tab {
            self.active_tab - 1
        } else {
            self.active_tab.min(self.tabs.len() - 1)
        };
        if idx == self.active_tab {
            self.load_from_tab_index(next_idx);
        } else {
            self.active_tab = next_idx;
            self.compute_layout();
        }
    }

    fn is_selected(&self, id: u64) -> bool {
        self.selected_regions.contains(&id)
    }

    fn primary_selected(&self) -> Option<u64> {
        self.selected_regions.last().copied()
    }

    fn active_preview_color(&self) -> [u8; 3] {
        if self.vector_applied { self.fill_color } else { [0, 0, 0] }
    }

    fn refresh_preview_colors(&mut self) {
        self.vector_vp_cache = None;
        if let Some(mask) = &self.vector_mask {
            let color = self.active_preview_color();
            self.result_bgra = Some(Arc::new(tint_mask_on_white(mask, color)));
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            options: self.options,
            vector_options: self.vector_options,
            regions: self.regions.clone(),
            baked_regions: self.baked_regions.clone(),
            selected_regions: self.selected_regions.clone(),
            fill_color: self.fill_color,
            vector_applied: self.vector_applied,
            pure_vector_pdf: self.pure_vector_pdf,
            pure_vector_geometry: if self.pure_vector_pdf { self.geometry.clone() } else { None },
        }
    }

    fn push_history(&mut self) {
        let snap = self.snapshot();
        if self.history.get(self.history_index) == Some(&snap) {
            return;
        }
        self.history.truncate(self.history_index + 1);
        self.history.push(snap);
        if self.history.len() > 64 {
            self.history.remove(0);
        }
        self.history_index = self.history.len() - 1;
    }

    fn region_has_edits(&self, r: &StampRegion) -> bool {
        r.options != self.options
            || r.alphamax.is_some()
            || r.opttolerance.is_some()
            || r.smooth_max_step.is_some()
            || r.subpixel_snap.is_some()
            || r.smoothness.is_some()
            || r.curve_complexity.is_some()
            || r.detect_corners.is_some()
            || r.straighten_hv
            || r.rotation_deg.abs() > 1e-4
            || r.symmetry.is_some()
    }

    fn bake_region(&mut self, mut region: StampRegion) {
        if self.region_has_edits(&region) {
            region.id = 0;
            self.baked_regions.push(region);
        }
    }

    fn combined_trace_regions(&self) -> Vec<StampRegion> {
        let mut combined = Vec::with_capacity(self.baked_regions.len() + self.regions.len());
        combined.extend(self.baked_regions.iter().cloned());
        combined.extend(self.regions.iter().cloned());
        combined
    }

    fn apply_snapshot(&mut self, snap: Snapshot) {
        let needs_trace = self.options != snap.options
            || self.vector_options != snap.vector_options
            || self.regions != snap.regions
            || self.baked_regions != snap.baked_regions;
        self.options = snap.options;
        self.vector_options = snap.vector_options;
        self.regions = snap.regions;
        self.baked_regions = snap.baked_regions;
        self.selected_regions = snap.selected_regions;
        self.fill_color = snap.fill_color;
        self.vector_applied = snap.vector_applied;
        self.pure_vector_pdf = snap.pure_vector_pdf;
        self.vector_vp_cache = None;
        if self.selected_regions.is_empty() {
            self.isolate_region_preview = false;
        }
        if snap.pure_vector_pdf {
            if let Some(geo) = snap.pure_vector_geometry {
                if let Some(src) = &self.source {
                    if let Ok((pw, ph, trans_bgra)) = openvector::stamp_trace::render_stamp_vector_bgra(
                        src.width,
                        src.height,
                        &geo,
                        1.0,
                        true,
                    ) {
                        let mask: Vec<u8> = trans_bgra.chunks_exact(4).map(|p| p[3]).collect();
                        self.result_w = pw;
                        self.result_h = ph;
                        self.vector_mask = Some(Arc::new(mask));
                        self.geometry = Some(geo);
                        self.refresh_preview_colors();
                        self.status_error = false;
                        self.status = "Вектор PDF восстановлен".into();
                        return;
                    }
                }
            }
        }
        if needs_trace {
            self.request_trace(true);
        } else {
            self.refresh_preview_colors();
            self.status_error = false;
            self.status = if self.vector_applied {
                format!("Применено · {}", format_rgb_hex(self.fill_color))
            } else {
                "Отмена применения вектора".into()
            };
        }
    }

    fn active_options(&self) -> (StampTraceOptions, f64, f64, f64, bool) {
        if let Some(id) = self.primary_selected() {
            if let Some(r) = self.regions.iter().find(|r| r.id == id) {
                return (
                    r.options,
                    r.alphamax.unwrap_or(self.vector_options.alphamax),
                    r.opttolerance.unwrap_or(self.vector_options.opttolerance),
                    r.smooth_max_step.unwrap_or(self.vector_options.smooth_max_step),
                    r.subpixel_snap.unwrap_or(self.vector_options.subpixel_snap),
                );
            }
        }
        (
            self.options,
            self.vector_options.alphamax,
            self.vector_options.opttolerance,
            self.vector_options.smooth_max_step,
            self.vector_options.subpixel_snap,
        )
    }

    fn slider_value(&self, key: SliderKey) -> i32 {
        let (opts, alphamax, opttol, smooth_step, _) = self.active_options();
        match key {
            SliderKey::Threshold => opts.threshold as i32,
            SliderKey::MinPixels => opts.minimum_component_pixels as i32,
            SliderKey::Alphamax => (alphamax * 100.0).round() as i32,
            SliderKey::SmoothStep => smooth_step.round() as i32,
            SliderKey::Opttolerance => (opttol * 100.0).round() as i32,
            SliderKey::Thickness => opts.thickness_pixels,
            SliderKey::OverlayOpacity => (self.overlay_opacity * 100.0).round() as i32,
        }
    }

    fn set_slider_value(&mut self, key: SliderKey, val: i32) {
        if key == SliderKey::OverlayOpacity {
            self.overlay_opacity = (val.clamp(0, 100) as f32) / 100.0;
            return;
        }
        if !self.selected_regions.is_empty() {
            let mut matched = false;
            for r in &mut self.regions {
                if !self.selected_regions.contains(&r.id) {
                    continue;
                }
                matched = true;
                match key {
                    SliderKey::Threshold => r.options.threshold = val.clamp(0, 255) as u8,
                    SliderKey::MinPixels => r.options.minimum_component_pixels = val.clamp(0, 100) as usize,
                    SliderKey::Alphamax => r.alphamax = Some((val.clamp(0, 134) as f64) / 100.0),
                    SliderKey::SmoothStep => r.smooth_max_step = Some(val.clamp(0, 16) as f64),
                    SliderKey::Opttolerance => r.opttolerance = Some((val.clamp(0, 100) as f64) / 100.0),
                    SliderKey::Thickness => r.options.thickness_pixels = val.clamp(-16, 16),
                    SliderKey::OverlayOpacity => {}
                }
            }
            if matched {
                return;
            }
        }
        match key {
            SliderKey::Threshold => self.options.threshold = val.clamp(0, 255) as u8,
            SliderKey::MinPixels => self.options.minimum_component_pixels = val.clamp(0, 100) as usize,
            SliderKey::Alphamax => self.vector_options.alphamax = (val.clamp(0, 134) as f64) / 100.0,
            SliderKey::SmoothStep => self.vector_options.smooth_max_step = val.clamp(0, 16) as f64,
            SliderKey::Opttolerance => self.vector_options.opttolerance = (val.clamp(0, 100) as f64) / 100.0,
            SliderKey::Thickness => self.options.thickness_pixels = val.clamp(-16, 16),
            SliderKey::OverlayOpacity => {}
        }
    }

    fn request_trace(&mut self, trace_vectors: bool) {
        if self.source.is_none() {
            return;
        }
        self.pure_vector_pdf = false;
        self.busy = true;
        self.status_error = false;
        self.status = if trace_vectors { "Трассировка…".into() } else { "Предпросмотр…".into() };
        self.latest_gen = self.worker.submit_trace(
            self.options,
            self.vector_options,
            self.combined_trace_regions(),
            trace_vectors,
        );
        self.invalidate();
    }

    fn invalidate(&self) {
        unsafe {
            InvalidateRect(self.hwnd, std::ptr::null(), 0);
        }
    }

    fn compute_layout(&mut self) {
        let cw = self.client_w.max(400);
        let ch = self.client_h.max(300);
        let max_right = (cw - LEFT_W - SPLITTER_W - 260).max(236);
        self.panel_width = self.panel_width.clamp(236, max_right.min(400));

        let center_x = LEFT_W;
        let center_y = self.body_top();
        let center_w = (cw - LEFT_W - SPLITTER_W - self.panel_width).max(160);
        let center_h = (ch - center_y - PALETTE_BAR_H - FOOTER_H).max(160);

        match self.compare_mode {
            CompareMode::SideBySide => {
                let half = (center_w - 4) / 2;
                self.pane_bounds[0] = Rect::new(center_x, center_y, half.max(80), center_h);
                self.pane_bounds[1] = Rect::new(center_x + half + 4, center_y, (center_w - half - 4).max(80), center_h);
                self.pane_count = 2;
            }
            CompareMode::Toggle | CompareMode::Overlay => {
                self.pane_bounds[0] = Rect::new(center_x, center_y, center_w, center_h);
                self.pane_bounds[1] = Rect::default();
                self.pane_count = 1;
            }
        }
        let pane = self.pane_bounds[0];
        let first_area = self.view.area_w <= 0.0;
        self.view.resized(pane.w as f64, pane.h as f64);
        if first_area && self.source.is_some() {
            self.fit();
        }
    }

    fn fit(&mut self) {
        self.view.fit();
    }

    fn fit_relative_zoom(&self) -> f64 {
        let fit = self.view.fit_scale();
        if fit.is_finite() && fit > 0.0 {
            self.view.zoom / fit
        } else {
            self.view.zoom
        }
    }

    fn open_file(&mut self, path: PathBuf) {
        self.busy = true;
        self.status_error = false;
        self.status = "Загрузка файла…".into();
        self.worker.submit_load(WorkerCommand::LoadFile {
            path,
            options: self.options,
            vector_options: self.vector_options,
        });
        self.invalidate();
    }

    fn open_dialog(&mut self) {
        let mut buf = vec![0u16; 1024];
        let filter = wide("Изображения и PDF\0*.png;*.jpg;*.jpeg;*.bmp;*.tif;*.tiff;*.gif;*.pdf\0Все файлы (*.*)\0*.*\0\0");
        let title = wide("Открыть макет или PDF — StampVector");
        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = self.hwnd;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
        if unsafe { GetOpenFileNameW(&mut ofn) } != 0 {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let path_str = String::from_utf16_lossy(&buf[..len]);
            if !path_str.is_empty() {
                self.open_or_focus_file(PathBuf::from(path_str));
            }
        }
    }

    fn open_or_focus_file(&mut self, path: PathBuf) {
        let is_pdf_file = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
        if !is_pdf_file {
            let norm = path.to_string_lossy().to_lowercase();
            self.sync_active_tab();
            if let Some(idx) = self.tabs.iter().position(|t| t.source.path.to_string_lossy().to_lowercase() == norm) {
                self.switch_tab(idx);
                self.invalidate();
                return;
            }
        }
        self.open_file(path);
    }

    fn save_svg_dialog(&mut self) {
        let Some(geo) = &self.geometry else {
            self.status_error = true;
            self.status = "Сначала дождитесь завершения трассировки.".into();
            self.invalidate();
            return;
        };
        let Some(src) = &self.source else {
            return;
        };
        let stem = src
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("stamp");
        let default_name = format!("{stem}_stamp.svg");
        let Some(out_path) = save_file_dialog(
            self.hwnd,
            "Сохранить SVG — StampVector",
            "SVG вектор (*.svg)\0*.svg\0\0",
            "svg",
            &default_name,
            src.path.parent(),
        ) else {
            return;
        };
        let input = VectorOutputInput::new(geo, src.width as i64, src.height as i64);
        let fill_rgb = self.active_preview_color();
        match export_stamp_svg_with_physical_size(&input, fill_rgb, Some(src.page_size_pt))
            .map_err(|e| e.to_string())
            .and_then(|svg| {
                std::fs::write(&out_path, svg).map_err(|e| format!("Ошибка записи {}: {e}", out_path.display()))
            }) {
            Ok(()) => {
                self.status_error = false;
                self.status = format!("SVG сохранён: {}", out_path.file_name().unwrap_or_default().to_string_lossy());
                reveal_in_explorer(&out_path);
            }
            Err(err) => {
                self.status_error = true;
                self.status = err;
            }
        }
        self.invalidate();
    }

    fn save_pdf_dialog(&mut self) {
        let Some(geo) = &self.geometry else {
            self.status_error = true;
            self.status = "Сначала дождитесь завершения трассировки.".into();
            self.invalidate();
            return;
        };
        let Some(src) = &self.source else {
            return;
        };
        let stem = src
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("stamp");
        let default_name = format!("{stem}_stamp.pdf");
        let Some(out_path) = save_file_dialog(
            self.hwnd,
            "Сохранить PDF — StampVector",
            "Векторный PDF (*.pdf)\0*.pdf\0\0",
            "pdf",
            &default_name,
            src.path.parent(),
        ) else {
            return;
        };
        let input = VectorOutputInput::new(geo, src.width as i64, src.height as i64);
        let fill_rgb = self.active_preview_color();
        match export_stamp_pdf_with_physical_size(&input, fill_rgb, Some(src.page_size_pt))
            .map_err(|e| e.to_string())
            .and_then(|pdf| {
                std::fs::write(&out_path, pdf).map_err(|e| format!("Ошибка записи {}: {e}", out_path.display()))
            }) {
            Ok(()) => {
                self.status_error = false;
                self.status = format!("PDF сохранён: {}", out_path.file_name().unwrap_or_default().to_string_lossy());
                reveal_in_explorer(&out_path);
            }
            Err(err) => {
                self.status_error = true;
                self.status = err;
            }
        }
        self.invalidate();
    }

    fn save_png_dialog(&mut self) {
        let Some(src) = &self.source else {
            return;
        };
        let stem = src
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("stamp");
        let default_name = format!("{stem}_transparent.png");
        let Some(out_path) = save_file_dialog(
            self.hwnd,
            "Сохранить прозрачный PNG — StampVector",
            "PNG изображение (*.png)\0*.png\0\0",
            "png",
            &default_name,
            src.path.parent(),
        ) else {
            return;
        };
        let fill_rgb = self.active_preview_color();
        let page_size_pt = Some(src.page_size_pt);
        let export_res = if let Some(geo) = &self.geometry {
            export_stamp_transparent_png_with_physical_size(src.width, src.height, None, Some(geo), 1.0, fill_rgb, page_size_pt)
        } else {
            let all_regions = self.combined_trace_regions();
            openvector::stamp_trace::prepare_mask_from_luma_with_regions(
                src.width,
                src.height,
                &src.full_luma,
                self.options,
                &all_regions,
            )
            .and_then(|mask| {
                let mut bgra = Vec::with_capacity(mask.len() * 4);
                for b in mask {
                    let v = if b { 0 } else { 255 };
                    bgra.extend_from_slice(&[v, v, v, 255]);
                }
                export_stamp_transparent_png_with_physical_size(src.width, src.height, Some(&bgra), None, 1.0, fill_rgb, page_size_pt)
            })
        };
        match export_res.and_then(|png| {
            std::fs::write(&out_path, png).map_err(|e| format!("Ошибка записи {}: {e}", out_path.display()))
        }) {
            Ok(()) => {
                self.status_error = false;
                self.status = format!("PNG сохранён: {}", out_path.file_name().unwrap_or_default().to_string_lossy());
                reveal_in_explorer(&out_path);
            }
            Err(err) => {
                self.status_error = true;
                self.status = err;
            }
        }
        self.invalidate();
    }

    fn paste_from_clipboard(&mut self) {
        match read_clipboard_payload(self.hwnd) {
            Ok(Some(ClipboardPayload::File(path))) => self.open_file(path),
            Ok(Some(ClipboardPayload::Encoded(bytes))) => {
                self.busy = true;
                self.status_error = false;
                self.status = "Вставка из буфера…".into();
                self.worker.submit_load(WorkerCommand::LoadEncodedBytes {
                    title: "Буфер обмена".into(),
                    bytes,
                    options: self.options,
                    vector_options: self.vector_options,
                });
                self.invalidate();
            }
            Ok(Some(ClipboardPayload::RawBgra { width, height, bgra })) => {
                self.busy = true;
                self.status_error = false;
                self.status = "Вставка из буфера…".into();
                self.worker.submit_load(WorkerCommand::LoadRawBgra {
                    title: "Буфер обмена".into(),
                    width,
                    height,
                    bgra,
                    options: self.options,
                    vector_options: self.vector_options,
                });
                self.invalidate();
            }
            Ok(None) => {
                self.status_error = true;
                self.status = "В буфере обмена нет изображения.".into();
                self.invalidate();
            }
            Err(err) => {
                self.status_error = true;
                self.status = err;
                self.invalidate();
            }
        }
    }

    fn handle_worker_events(&mut self) {
        for ev in self.worker.drain_events() {
            match ev {
                WorkerEvent::PdfInspected { path, bytes, info } => {
                    self.busy = false;
                    self.status_error = false;
                    self.status = format!("PDF: {} стр.", info.page_count);
                    self.pdf_preview_seq += 1;
                    let req_id = self.pdf_preview_seq;
                    self.worker.submit_load(WorkerCommand::RenderPdfPreview {
                        req_id,
                        bytes: bytes.clone(),
                        page_1based: 1,
                    });
                    self.pdf_modal = Some(PdfModal {
                        path,
                        bytes,
                        info,
                        page_1based: 1,
                        mode: PdfImportMode::Vector,
                        dpi: 300,
                        preview_req_id: req_id,
                        preview_page: 1,
                        preview: None,
                    });
                }
                WorkerEvent::PdfPreviewReady { req_id, page_1based, width, height, bgra } => {
                    if let Some(pdf) = &mut self.pdf_modal {
                        if pdf.preview_req_id == req_id && pdf.page_1based == page_1based {
                            pdf.preview_page = page_1based;
                            pdf.preview = Some((width, height, bgra));
                        }
                    }
                }
                WorkerEvent::PdfVectorLoaded {
                    image,
                    geometry,
                    result_w,
                    result_h,
                    result_bgra,
                    mask,
                    elapsed_ms,
                    contours,
                    stitched_joins,
                } => {
                    if self.source.is_some() {
                        self.sync_active_tab();
                        self.tabs.push(DocumentTab {
                            source: image.clone(),
                            result_w,
                            result_h,
                            result_bgra: Some(result_bgra.clone()),
                            vector_mask: Some(mask.clone()),
                            geometry: Some(geometry.clone()),
                            pure_vector_pdf: true,
                            options: self.options,
                            vector_options: self.vector_options,
                            regions: Vec::new(),
                            baked_regions: Vec::new(),
                            next_region_id: 1,
                            selected_regions: Vec::new(),
                            isolate_region_preview: false,
                            fill_color: [0, 0, 0],
                            contour_color: DEFAULT_CONTOUR_COLOR,
                            overlay_color: 0xef4444,
                            overlay_enabled: true,
                            overlay_only_original: false,
                            overlay_only_vector: false,
                            overlay_opacity: 0.60,
                            show_paths: false,
                            path_stroke_width: 1,
                            compare_mode: self.compare_mode,
                            toggle_show_original: false,
                            palette_target: PaletteTarget::Fill,
                            vector_applied: true,
                            history: Vec::new(),
                            history_index: 0,
                            view: CanvasView::default(),
                            status: String::new(),
                            status_error: false,
                        });
                        self.active_tab = self.tabs.len() - 1;
                    }
                    self.busy = false;
                    self.regions.clear();
                    self.baked_regions.clear();
                    self.selected_regions.clear();
                    self.isolate_region_preview = false;
                    self.fill_color = [0, 0, 0];
                    self.contour_color = DEFAULT_CONTOUR_COLOR;
                    self.overlay_color = 0xef4444;
                    self.overlay_enabled = true;
                    self.overlay_only_original = false;
                    self.overlay_only_vector = false;
                    self.overlay_opacity = 0.60;
                    self.show_paths = false;
                    self.path_stroke_width = 1;
                    self.toggle_show_original = false;
                    self.vector_applied = true;
                    self.pure_vector_pdf = true;
                    self.palette_target = PaletteTarget::Fill;
                    self.vector_vp_cache = None;
                    self.next_region_id = 1;
                    self.result_w = result_w;
                    self.result_h = result_h;
                    self.result_bgra = Some(result_bgra);
                    self.vector_mask = Some(mask);
                    self.geometry = Some(geometry);
                    self.overlay_cache = None;
                    self.view.img_w = image.width as f64;
                    self.view.img_h = image.height as f64;
                    self.source = Some(image.clone());
                    self.history = vec![self.snapshot()];
                    self.history_index = 0;
                    if self.tabs.is_empty() {
                        self.tabs.push(DocumentTab {
                            source: image,
                            result_w,
                            result_h,
                            result_bgra: self.result_bgra.clone(),
                            vector_mask: self.vector_mask.clone(),
                            geometry: self.geometry.clone(),
                            pure_vector_pdf: true,
                            options: self.options,
                            vector_options: self.vector_options,
                            regions: Vec::new(),
                            baked_regions: Vec::new(),
                            next_region_id: 1,
                            selected_regions: Vec::new(),
                            isolate_region_preview: false,
                            fill_color: [0, 0, 0],
                            contour_color: DEFAULT_CONTOUR_COLOR,
                            overlay_color: 0xef4444,
                            overlay_enabled: true,
                            overlay_only_original: false,
                            overlay_only_vector: false,
                            overlay_opacity: 0.60,
                            show_paths: false,
                            path_stroke_width: 1,
                            compare_mode: self.compare_mode,
                            toggle_show_original: false,
                            palette_target: PaletteTarget::Fill,
                            vector_applied: true,
                            history: self.history.clone(),
                            history_index: 0,
                            view: self.view,
                            status: String::new(),
                            status_error: false,
                        });
                        self.active_tab = 0;
                    }
                    self.compute_layout();
                    self.fit();
                    self.status_error = false;
                    self.status = format!("Вектор PDF · {elapsed_ms} мс · {contours} контуров · {stitched_joins} сшивок");
                    self.sync_active_tab();
                }
                WorkerEvent::Loaded { image } => {
                    if self.source.is_some() {
                        self.sync_active_tab();
                        self.tabs.push(DocumentTab {
                            source: image.clone(),
                            result_w: 0,
                            result_h: 0,
                            result_bgra: None,
                            vector_mask: None,
                            geometry: None,
                            pure_vector_pdf: false,
                            options: self.options,
                            vector_options: self.vector_options,
                            regions: Vec::new(),
                            baked_regions: Vec::new(),
                            next_region_id: 1,
                            selected_regions: Vec::new(),
                            isolate_region_preview: false,
                            fill_color: [0, 0, 0],
                            contour_color: DEFAULT_CONTOUR_COLOR,
                            overlay_color: 0xef4444,
                            overlay_enabled: true,
                            overlay_only_original: false,
                            overlay_only_vector: false,
                            overlay_opacity: 0.60,
                            show_paths: false,
                            path_stroke_width: 1,
                            compare_mode: self.compare_mode,
                            toggle_show_original: false,
                            palette_target: PaletteTarget::Fill,
                            vector_applied: false,
                            history: Vec::new(),
                            history_index: 0,
                            view: CanvasView::default(),
                            status: String::new(),
                            status_error: false,
                        });
                        self.active_tab = self.tabs.len() - 1;
                    }
                    self.regions.clear();
                    self.baked_regions.clear();
                    self.selected_regions.clear();
                    self.isolate_region_preview = false;
                    self.fill_color = [0, 0, 0];
                    self.contour_color = DEFAULT_CONTOUR_COLOR;
                    self.overlay_color = 0xef4444;
                    self.overlay_enabled = true;
                    self.overlay_only_original = false;
                    self.overlay_only_vector = false;
                    self.overlay_opacity = 0.60;
                    self.show_paths = false;
                    self.path_stroke_width = 1;
                    self.toggle_show_original = false;
                    self.palette_target = PaletteTarget::Fill;
                    self.vector_applied = false;
                    self.pure_vector_pdf = false;
                    self.vector_vp_cache = None;
                    self.next_region_id = 1;
                    self.result_w = 0;
                    self.result_h = 0;
                    self.result_bgra = None;
                    self.vector_mask = None;
                    self.geometry = None;
                    self.overlay_cache = None;
                    self.view.img_w = image.width as f64;
                    self.view.img_h = image.height as f64;
                    self.source = Some(image.clone());
                    self.history = vec![self.snapshot()];
                    self.history_index = 0;
                    if self.tabs.is_empty() {
                        self.tabs.push(DocumentTab {
                            source: image,
                            result_w: 0,
                            result_h: 0,
                            result_bgra: None,
                            vector_mask: None,
                            geometry: None,
                            pure_vector_pdf: false,
                            options: self.options,
                            vector_options: self.vector_options,
                            regions: Vec::new(),
                            baked_regions: Vec::new(),
                            next_region_id: 1,
                            selected_regions: Vec::new(),
                            isolate_region_preview: false,
                            fill_color: [0, 0, 0],
                            contour_color: DEFAULT_CONTOUR_COLOR,
                            overlay_color: 0xef4444,
                            overlay_enabled: true,
                            overlay_only_original: false,
                            overlay_only_vector: false,
                            overlay_opacity: 0.60,
                            show_paths: false,
                            path_stroke_width: 1,
                            compare_mode: self.compare_mode,
                            toggle_show_original: false,
                            palette_target: PaletteTarget::Fill,
                            vector_applied: false,
                            history: self.history.clone(),
                            history_index: 0,
                            view: self.view,
                            status: String::new(),
                            status_error: false,
                        });
                        self.active_tab = 0;
                    }
                    self.compute_layout();
                    self.fit();
                    self.status_error = false;
                    self.status = "Трассировка…".into();
                    self.sync_active_tab();
                }
                WorkerEvent::Traced {
                    gen_id,
                    result_w,
                    result_h,
                    result_bgra,
                    mask,
                    geometry,
                    elapsed_ms,
                    contours,
                } => {
                    if gen_id < self.latest_gen {
                        continue;
                    }
                    self.latest_gen = gen_id;
                    self.busy = false;
                    self.vector_vp_cache = None;
                    self.result_w = result_w;
                    self.result_h = result_h;
                    let tinted = if self.vector_applied && self.fill_color != [0, 0, 0] {
                        Arc::new(tint_mask_on_white(&mask, self.fill_color))
                    } else {
                        result_bgra
                    };
                    self.result_bgra = Some(tinted);
                    self.vector_mask = Some(mask);
                    if let Some(geo) = geometry {
                        self.geometry = Some(geo);
                        self.status_error = false;
                        self.status = format!("Готово · {elapsed_ms} мс · {contours} контуров");
                    } else if gen_id >= self.latest_gen {
                        self.status_error = false;
                        self.status = format!("Предпросмотр · {elapsed_ms} мс");
                    }
                }
                WorkerEvent::UpdateChecked(res) => {
                    self.busy = false;
                    self.status_error = false;
                    self.status = "Готово".into();
                    self.invalidate();
                    if let Some((url, file_name)) = show_update_result(self.hwnd, res) {
                        self.busy = true;
                        self.status_error = false;
                        self.status = format!("Загрузка обновления {file_name}…");
                        self.worker.submit_load(WorkerCommand::DownloadUpdateInstaller { url, file_name });
                    }
                }
                WorkerEvent::UpdateInstallerReady(res) => {
                    self.busy = false;
                    match res {
                        Ok(installer_path) => {
                            self.status_error = false;
                            self.status = "Запуск установщика обновления…".into();
                            launch_file(&installer_path);
                        }
                        Err(err) => {
                            self.status_error = true;
                            self.status = err.clone();
                            let title = wide("Ошибка загрузки обновления");
                            let msg = wide(&format!("{err}\n\nОткрыть страницу релизов GitHub вручную?"));
                            if unsafe { MessageBoxW(self.hwnd, msg.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONWARNING) } == IDYES {
                                open_url_in_browser("https://github.com/konst252/StampVector/releases/latest");
                            }
                        }
                    }
                }
                WorkerEvent::Error(err) => {
                    self.busy = false;
                    self.status_error = true;
                    self.status = err;
                }
            }
        }
        self.invalidate();
    }

    fn ensure_overlay_bitmap(&mut self, screen_dc: HDC) {
        let Some(mask) = &self.vector_mask else {
            self.overlay_cache = None;
            return;
        };
        if self.result_w == 0 || self.result_h == 0 {
            return;
        }
        let tint_color = if self.vector_applied {
            ((self.fill_color[0] as u32) << 16)
                | ((self.fill_color[1] as u32) << 8)
                | (self.fill_color[2] as u32)
        } else {
            self.overlay_color
        };
        if let Some((cached_mask, cached_color, _)) = &self.overlay_cache {
            if Arc::ptr_eq(cached_mask, mask) && *cached_color == tint_color {
                return;
            }
        }
        if let Some(bmp) = OverlayBitmap::from_mask(screen_dc, self.result_w, self.result_h, mask, tint_color) {
            self.overlay_cache = Some((mask.clone(), tint_color, bmp));
        }
    }

    fn screen_to_img(&self, pane_idx: usize, sx: i32, sy: i32) -> [f64; 2] {
        let vp = self.pane_bounds[pane_idx.min(self.pane_count.saturating_sub(1))];
        [
            ((sx - vp.x) as f64 - self.view.origin_x) / self.view.zoom,
            ((sy - vp.y) as f64 - self.view.origin_y) / self.view.zoom,
        ]
    }

    fn toggle_select_region_id(&mut self, id: u64, multi: bool) {
        if multi {
            if let Some(pos) = self.selected_regions.iter().position(|&x| x == id) {
                self.selected_regions.remove(pos);
            } else {
                self.selected_regions.push(id);
            }
        } else {
            self.selected_regions = vec![id];
        }
        if self.selected_regions.is_empty() {
            self.isolate_region_preview = false;
        }
    }

    fn delete_selected_regions(&mut self) {
        if self.selected_regions.is_empty() {
            return;
        }
        let selected = self.selected_regions.clone();
        let to_bake: Vec<StampRegion> = self
            .regions
            .iter()
            .filter(|r| selected.contains(&r.id))
            .cloned()
            .collect();
        for r in to_bake {
            self.bake_region(r);
        }
        self.regions.retain(|r| !selected.contains(&r.id));
        self.selected_regions.clear();
        self.isolate_region_preview = false;
        self.push_history();
        self.request_trace(true);
    }

    fn finish_polygon_region(&mut self, shape: RegionShape, points: Vec<[f64; 2]>) {
        let Some(src) = &self.source else {
            return;
        };
        let simplified = if shape == RegionShape::Lasso && points.len() > 8 {
            simplify_polyline(&points, 1.2)
        } else {
            points
        };
        let id = self.next_region_id;
        let name = match shape {
            RegionShape::Rect => format!("Область {id}"),
            RegionShape::Lasso => format!("Лассо {id}"),
            RegionShape::Polygon => format!("Полигон {id}"),
        };
        if let Some(region) = StampRegion::from_polygon(id, name, shape, simplified, self.options, src.width, src.height) {
            self.next_region_id += 1;
            self.regions.push(region);
            self.selected_regions = vec![id];
            self.push_history();
            self.request_trace(true);
        }
    }

    fn region_sym_axis_coord(&self, r: &StampRegion) -> Option<(f64, bool)> {
        let mode = r.symmetry?;
        let horizontal = matches!(mode, SymmetryMode::TopToBottom | SymmetryMode::BottomToTop);
        if let Some(ax) = r.symmetry_axis {
            return Some((ax, horizontal));
        }
        let center = if let Some(src) = &self.source {
            detect_region_object_center_from_luma(src.width, src.height, &src.full_luma, r)
        } else {
            r.center()
        };
        Some((if horizontal { center[1] } else { center[0] }, horizontal))
    }

    fn hit_region_manip(&self, pane_idx: usize, sx: i32, sy: i32) -> Option<(u64, HandleKind, usize)> {
        if self.selected_regions.is_empty() {
            return None;
        }
        let vp = self.pane_bounds[pane_idx.min(self.pane_count.saturating_sub(1))];
        if !vp.contains(sx, sy) {
            return None;
        }
        let to_sx = |ix: f64| vp.x + (self.view.origin_x + ix * self.view.zoom).round() as i32;
        let to_sy = |iy: f64| vp.y + (self.view.origin_y + iy * self.view.zoom).round() as i32;

        if let Some(pid) = self.primary_selected() {
            if let Some(r) = self.regions.iter().find(|r| r.id == pid) {
                let x0 = to_sx(r.x as f64);
                let y0 = to_sy(r.y as f64);
                let x1 = to_sx((r.x + r.width) as f64);
                let y1 = to_sy((r.y + r.height) as f64);

                if let Some((ax, horizontal)) = self.region_sym_axis_coord(r) {
                    if horizontal {
                        let ay = to_sy(ax);
                        if sx >= x0 - 4 && sx <= x1 + 4 && (sy - ay).abs() <= 6 {
                            return Some((r.id, HandleKind::SymmetryAxis, IDC_SIZENS));
                        }
                    } else {
                        let ax_s = to_sx(ax);
                        if sy >= y0 - 4 && sy <= y1 + 4 && (sx - ax_s).abs() <= 6 {
                            return Some((r.id, HandleKind::SymmetryAxis, IDC_SIZEWE));
                        }
                    }
                }

                let xm = (x0 + x1) / 2;
                let ym = (y0 + y1) / 2;
                let handles = [
                    (x0, y0, HandleKind::ResizeNW, IDC_SIZENWSE),
                    (xm, y0, HandleKind::ResizeN, IDC_SIZENS),
                    (x1, y0, HandleKind::ResizeNE, IDC_SIZENESW),
                    (x1, ym, HandleKind::ResizeE, IDC_SIZEWE),
                    (x1, y1, HandleKind::ResizeSE, IDC_SIZENWSE),
                    (xm, y1, HandleKind::ResizeS, IDC_SIZENS),
                    (x0, y1, HandleKind::ResizeSW, IDC_SIZENESW),
                    (x0, ym, HandleKind::ResizeW, IDC_SIZEWE),
                ];
                for &(hx, hy, kind, cursor) in &handles {
                    if (sx - hx).abs() <= 7 && (sy - hy).abs() <= 7 {
                        return Some((r.id, kind, cursor));
                    }
                }
            }
        }

        if !matches!(self.region_draw, Some(RegionDrawState::Polygon { .. })) {
            let pt = self.screen_to_img(pane_idx, sx, sy);
            if let Some(r) = self
                .regions
                .iter()
                .rev()
                .find(|r| self.selected_regions.contains(&r.id) && r.contains_point(pt[0], pt[1]))
            {
                return Some((r.id, HandleKind::Move, IDC_SIZEALL));
            }
        }
        None
    }

    fn execute_action(&mut self, action: HitAction) {
        match action {
            HitAction::Open => self.open_dialog(),
            HitAction::Paste => self.paste_from_clipboard(),
            HitAction::SaveSvg => self.save_svg_dialog(),
            HitAction::SavePdf => self.save_pdf_dialog(),
            HitAction::SavePng => self.save_png_dialog(),
            HitAction::CheckUpdates => {
                self.status_error = false;
                self.status = "Проверка обновлений на GitHub…".into();
                self.worker.submit_load(WorkerCommand::CheckUpdates);
            }
            HitAction::About => show_about_dialog(self.hwnd),
            HitAction::SwitchTab(idx) => self.switch_tab(idx),
            HitAction::CloseTab(idx) => self.close_tab(idx),
            HitAction::Compare(mode) => {
                self.compare_mode = mode;
                if mode == CompareMode::Overlay && !self.vector_applied {
                    self.palette_target = PaletteTarget::Overlay;
                }
                self.compute_layout();
            }
            HitAction::ToggleOverlayEnabled => {
                self.overlay_enabled = !self.overlay_enabled;
                self.overlay_only_original = false;
                self.overlay_only_vector = false;
            }
            HitAction::ToggleOverlayOnlyOriginal => {
                self.overlay_only_original = !self.overlay_only_original;
                if self.overlay_only_original {
                    self.overlay_only_vector = false;
                }
            }
            HitAction::ToggleOverlayOnlyVector => {
                self.overlay_only_vector = !self.overlay_only_vector;
                if self.overlay_only_vector {
                    self.overlay_only_original = false;
                    self.overlay_enabled = true;
                }
            }
            HitAction::Tool(t) => {
                self.tool = t;
                self.region_draw = None;
            }
            HitAction::RegionShapeMode(shape) => {
                self.region_shape = shape;
                self.tool = Tool::SelectRegion;
                self.region_draw = None;
            }
            HitAction::ZoomFit => self.fit(),
            HitAction::Zoom100 => {
                if self.source.is_some() {
                    let cx = self.view.area_w * 0.5;
                    let cy = self.view.area_h * 0.5;
                    let factor = 1.0 / self.view.zoom.max(1e-6);
                    self.view.zoom_at(cx, cy, factor);
                }
            }
            HitAction::ZoomStep(dir) => {
                if self.source.is_some() {
                    let factor = if dir > 0 { 1.25 } else { 1.0 / 1.25 };
                    self.view.zoom_at(self.view.area_w * 0.5, self.view.area_h * 0.5, factor);
                }
            }
            HitAction::ToggleShowPaths => {
                self.show_paths = !self.show_paths;
                if self.show_paths && !self.vector_applied {
                    self.palette_target = PaletteTarget::Contour;
                }
            }
            HitAction::SetPathStrokeWidth(width) => {
                self.path_stroke_width = width.clamp(1, 2);
            }
            HitAction::SelectRegion(None) => {
                self.selected_regions.clear();
                self.isolate_region_preview = false;
            }
            HitAction::SelectRegion(Some(id)) => {
                let ctrl = unsafe { GetKeyState(VK_CONTROL) } < 0;
                self.toggle_select_region_id(id, ctrl);
            }
            HitAction::DeleteRegion(id) => {
                if let Some(pos) = self.regions.iter().position(|r| r.id == id) {
                    let removed = self.regions.remove(pos);
                    self.bake_region(removed);
                }
                self.selected_regions.retain(|&x| x != id);
                if self.selected_regions.is_empty() {
                    self.isolate_region_preview = false;
                }
                self.push_history();
                self.request_trace(true);
            }
            HitAction::ResetLeftSettings => {
                let had_regions = !self.regions.is_empty() || !self.baked_regions.is_empty();
                self.compare_mode = CompareMode::SideBySide;
                self.toggle_show_original = false;
                self.overlay_enabled = true;
                self.overlay_only_original = false;
                self.overlay_only_vector = false;
                self.overlay_color = 0xef4444;
                self.overlay_opacity = 0.60;
                self.show_paths = false;
                self.path_stroke_width = 1;
                self.contour_color = DEFAULT_CONTOUR_COLOR;
                self.tool = Tool::Pan;
                self.region_shape = RegionShape::Rect;
                self.region_draw = None;
                self.region_manip = None;
                self.selected_regions.clear();
                self.isolate_region_preview = false;
                self.regions.clear();
                self.baked_regions.clear();
                self.compute_layout();
                if self.source.is_some() {
                    self.fit();
                }
                if had_regions {
                    self.push_history();
                    self.request_trace(true);
                } else {
                    self.status_error = false;
                    self.status = "Настройки левой панели сброшены".into();
                }
            }
            HitAction::DeleteAllRegions => {
                if !self.regions.is_empty() {
                    let existing = std::mem::take(&mut self.regions);
                    for r in existing {
                        self.bake_region(r);
                    }
                    self.selected_regions.clear();
                    self.isolate_region_preview = false;
                    self.region_draw = None;
                    self.region_manip = None;
                    self.push_history();
                    self.request_trace(true);
                }
            }
            HitAction::ToggleIsolateRegion => {
                self.isolate_region_preview = !self.isolate_region_preview;
            }
            HitAction::ZoomToRegion(id) => {
                if let Some(r) = self.regions.iter().find(|r| r.id == id).cloned() {
                    let pad = 24.0;
                    let rw = (r.width as f64 + pad * 2.0).max(20.0);
                    let rh = (r.height as f64 + pad * 2.0).max(20.0);
                    let scale = (self.view.area_w / rw).min(self.view.area_h / rh).clamp(0.05, 32.0);
                    let rcx = r.x as f64 + r.width as f64 * 0.5;
                    let rcy = r.y as f64 + r.height as f64 * 0.5;
                    self.view.zoom = scale;
                    self.view.origin_x = self.view.area_w * 0.5 - rcx * scale;
                    self.view.origin_y = self.view.area_h * 0.5 - rcy * scale;
                }
            }
            HitAction::ToggleStraightenHV => {
                if !self.selected_regions.is_empty() {
                    let all_on = self
                        .regions
                        .iter()
                        .filter(|r| self.selected_regions.contains(&r.id))
                        .all(|r| r.straighten_hv);
                    for r in &mut self.regions {
                        if self.selected_regions.contains(&r.id) {
                            r.straighten_hv = !all_on;
                        }
                    }
                    self.push_history();
                    self.request_trace(true);
                }
            }
            HitAction::RotateDelta(delta) => {
                if !self.selected_regions.is_empty() {
                    let mut min_x = f64::INFINITY;
                    let mut min_y = f64::INFINITY;
                    let mut max_x = f64::NEG_INFINITY;
                    let mut max_y = f64::NEG_INFINITY;
                    for r in self.regions.iter().filter(|r| self.selected_regions.contains(&r.id)) {
                        min_x = min_x.min(r.x as f64);
                        min_y = min_y.min(r.y as f64);
                        max_x = max_x.max((r.x + r.width) as f64);
                        max_y = max_y.max((r.y + r.height) as f64);
                    }
                    let group_pivot = [(min_x + max_x) * 0.5, (min_y + max_y) * 0.5];
                    for r in &mut self.regions {
                        if self.selected_regions.contains(&r.id) {
                            if r.pivot.is_none() || r.rotation_deg.abs() <= 1e-4 {
                                r.pivot = Some(group_pivot);
                            }
                            r.rotation_deg = (r.rotation_deg + delta as f64).clamp(-180.0, 180.0);
                        }
                    }
                    self.push_history();
                    self.request_trace(true);
                }
            }
            HitAction::RotateReset => {
                if !self.selected_regions.is_empty() {
                    for r in &mut self.regions {
                        if self.selected_regions.contains(&r.id) {
                            r.rotation_deg = 0.0;
                            r.pivot = None;
                        }
                    }
                    self.push_history();
                    self.request_trace(true);
                }
            }
            HitAction::ApplySymmetry(mode) => {
                if !self.selected_regions.is_empty() {
                    let all_same = self
                        .regions
                        .iter()
                        .filter(|r| self.selected_regions.contains(&r.id))
                        .all(|r| r.symmetry == Some(mode));
                    let next = if all_same { None } else { Some(mode) };
                    let horizontal = matches!(mode, SymmetryMode::TopToBottom | SymmetryMode::BottomToTop);
                    let src_opt = self.source.clone();
                    for r in &mut self.regions {
                        if self.selected_regions.contains(&r.id) {
                            r.symmetry = next;
                            if next.is_some() {
                                let center = if let Some(src) = &src_opt {
                                    detect_region_object_center_from_luma(src.width, src.height, &src.full_luma, r)
                                } else {
                                    r.center()
                                };
                                r.symmetry_axis = Some(if horizontal { center[1] } else { center[0] });
                            } else {
                                r.symmetry_axis = None;
                            }
                        }
                    }
                    self.push_history();
                    self.request_trace(true);
                }
            }
            HitAction::SetPaletteTarget(target) => {
                self.palette_target = target;
            }
            HitAction::SelectPaletteColor(rgb) => {
                let col_u32 = ((rgb[0] as u32) << 16) | ((rgb[1] as u32) << 8) | (rgb[2] as u32);
                match self.palette_target {
                    PaletteTarget::Fill => {
                        if self.vector_applied {
                            self.fill_color = rgb;
                            self.refresh_preview_colors();
                            self.push_history();
                            self.status_error = false;
                            self.status = format!("Заливка вектора: {}", format_rgb_hex(rgb));
                        }
                    }
                    PaletteTarget::Contour => {
                        self.contour_color = col_u32;
                        self.show_paths = true;
                        self.status_error = false;
                        self.status = format!("Цвет контура: {}", format_rgb_hex(rgb));
                    }
                    PaletteTarget::Overlay => {
                        self.overlay_color = col_u32;
                        self.overlay_enabled = true;
                        self.status_error = false;
                        self.status = format!("Цвет наложения: {}", format_rgb_hex(rgb));
                    }
                }
            }
            HitAction::OpenColorSpectrum => {
                let target_enabled = match self.palette_target {
                    PaletteTarget::Fill => self.vector_applied,
                    PaletteTarget::Contour | PaletteTarget::Overlay => self.source.is_some(),
                };
                if target_enabled {
                    let cur_rgb = match self.palette_target {
                        PaletteTarget::Fill => self.fill_color,
                        PaletteTarget::Contour => [
                            ((self.contour_color >> 16) & 0xff) as u8,
                            ((self.contour_color >> 8) & 0xff) as u8,
                            (self.contour_color & 0xff) as u8,
                        ],
                        PaletteTarget::Overlay => [
                            ((self.overlay_color >> 16) & 0xff) as u8,
                            ((self.overlay_color >> 8) & 0xff) as u8,
                            (self.overlay_color & 0xff) as u8,
                        ],
                    };
                    let initial_cref = ((cur_rgb[2] as u32) << 16)
                        | ((cur_rgb[1] as u32) << 8)
                        | (cur_rgb[0] as u32);
                    let mut cc = CHOOSECOLORW {
                        lStructSize: std::mem::size_of::<CHOOSECOLORW>() as u32,
                        hwndOwner: self.hwnd,
                        hInstance: 0,
                        rgbResult: initial_cref,
                        lpCustColors: self.custom_colors.as_mut_ptr(),
                        Flags: CC_RGBINIT | CC_FULLOPEN,
                        lCustData: 0,
                        lpfnHook: std::ptr::null(),
                        lpTemplateName: std::ptr::null(),
                    };
                    if unsafe { ChooseColorW(&mut cc) } != 0 {
                        let rgb = [
                            (cc.rgbResult & 0xff) as u8,
                            ((cc.rgbResult >> 8) & 0xff) as u8,
                            ((cc.rgbResult >> 16) & 0xff) as u8,
                        ];
                        if !self.palette_colors.contains(&rgb) {
                            self.palette_colors.push(rgb);
                        }
                        let col_u32 = ((rgb[0] as u32) << 16) | ((rgb[1] as u32) << 8) | (rgb[2] as u32);
                        match self.palette_target {
                            PaletteTarget::Fill => {
                                self.fill_color = rgb;
                                self.refresh_preview_colors();
                                self.push_history();
                                self.status = format!("Добавлен цвет заливки: {}", format_rgb_hex(rgb));
                            }
                            PaletteTarget::Contour => {
                                self.contour_color = col_u32;
                                self.show_paths = true;
                                self.status = format!("Добавлен цвет контура: {}", format_rgb_hex(rgb));
                            }
                            PaletteTarget::Overlay => {
                                self.overlay_color = col_u32;
                                self.overlay_enabled = true;
                                self.status = format!("Добавлен цвет наложения: {}", format_rgb_hex(rgb));
                            }
                        }
                        self.status_error = false;
                    }
                }
            }
            HitAction::ApplyVector => {
                if self.geometry.is_some() {
                    self.vector_applied = true;
                    self.fill_color = [0, 0, 0];
                    self.palette_target = PaletteTarget::Fill;
                    if self.compare_mode == CompareMode::Overlay {
                        self.overlay_enabled = true;
                        self.overlay_only_original = false;
                    }
                    self.refresh_preview_colors();
                    self.push_history();
                    self.status_error = false;
                    self.status = "Готовый вектор применён (#000000) · выберите цвет снизу".into();
                }
            }
            HitAction::ToggleInvert => {
                if !self.selected_regions.is_empty() {
                    for r in &mut self.regions {
                        if self.selected_regions.contains(&r.id) {
                            r.options.invert = !r.options.invert;
                        }
                    }
                } else {
                    self.options.invert = !self.options.invert;
                }
                self.push_history();
                self.request_trace(true);
            }
            HitAction::ToggleSubpixelSnap => {
                if !self.selected_regions.is_empty() {
                    for r in &mut self.regions {
                        if self.selected_regions.contains(&r.id) {
                            let cur = r.subpixel_snap.unwrap_or(self.vector_options.subpixel_snap);
                            r.subpixel_snap = Some(!cur);
                        }
                    }
                } else {
                    self.vector_options.subpixel_snap = !self.vector_options.subpixel_snap;
                }
                self.push_history();
                self.request_trace(true);
            }
            HitAction::ToggleAdvanced => {
                self.show_advanced = !self.show_advanced;
            }
            HitAction::StepOption(key, delta) => {
                let (min, max) = slider_bounds(key);
                let next = (self.slider_value(key) + delta).clamp(min, max);
                self.set_slider_value(key, next);
                if key != SliderKey::OverlayOpacity {
                    self.push_history();
                    self.request_trace(true);
                }
            }
            HitAction::Undo => {
                if self.history_index > 0 {
                    self.history_index -= 1;
                    let snap = self.history[self.history_index].clone();
                    self.apply_snapshot(snap);
                }
            }
            HitAction::Redo => {
                if self.history_index + 1 < self.history.len() {
                    self.history_index += 1;
                    let snap = self.history[self.history_index].clone();
                    self.apply_snapshot(snap);
                }
            }
            HitAction::ResetSettings => {
                if !self.selected_regions.is_empty() {
                    for r in &mut self.regions {
                        if self.selected_regions.contains(&r.id) {
                            r.options = self.options;
                            r.alphamax = None;
                            r.opttolerance = None;
                            r.smooth_max_step = None;
                            r.subpixel_snap = None;
                            r.straighten_hv = false;
                            r.rotation_deg = 0.0;
                            r.pivot = None;
                            r.symmetry = None;
                            r.symmetry_axis = None;
                        }
                    }
                } else {
                    self.options = StampTraceOptions {
                        threshold: 115,
                        minimum_component_pixels: 2,
                        ..StampTraceOptions::default()
                    };
                    self.vector_options = StampVectorOptions::default();
                    self.fill_color = [0, 0, 0];
                    self.vector_applied = false;
                }
                self.push_history();
                self.request_trace(true);
            }
            HitAction::RestoreOriginal => {
                if let Some(first) = self.history.first().cloned() {
                    self.history = vec![first.clone()];
                    self.history_index = 0;
                    self.apply_snapshot(first);
                }
            }
            HitAction::PdfMode(mode) => {
                if let Some(pdf) = &mut self.pdf_modal {
                    pdf.mode = mode;
                }
            }
            HitAction::PdfPageDelta(d) => {
                let mut preview_cmd = None;
                if let Some(pdf) = &mut self.pdf_modal {
                    let next = (pdf.page_1based as i32 + d).clamp(1, pdf.info.page_count as i32) as usize;
                    if next != pdf.page_1based {
                        pdf.page_1based = next;
                        pdf.preview = None;
                        self.pdf_preview_seq += 1;
                        let req_id = self.pdf_preview_seq;
                        pdf.preview_req_id = req_id;
                        preview_cmd = Some(WorkerCommand::RenderPdfPreview {
                            req_id,
                            bytes: pdf.bytes.clone(),
                            page_1based: next,
                        });
                    }
                }
                if let Some(cmd) = preview_cmd {
                    self.worker.submit_load(cmd);
                }
            }
            HitAction::PdfDpi(dpi) => {
                if let Some(pdf) = &mut self.pdf_modal {
                    pdf.dpi = dpi;
                }
            }
            HitAction::PdfConfirm => {
                if let Some(pdf) = self.pdf_modal.take() {
                    self.busy = true;
                    self.status_error = false;
                    match pdf.mode {
                        PdfImportMode::Vector => {
                            self.status = format!("Векторный импорт стр. {} PDF…", pdf.page_1based);
                            self.worker.submit_load(WorkerCommand::LoadPdfVectorPage {
                                path: pdf.path,
                                bytes: pdf.bytes,
                                page_1based: pdf.page_1based,
                            });
                        }
                        PdfImportMode::Raster => {
                            self.status = format!("Рендеринг стр. {} PDF ({} DPI)…", pdf.page_1based, pdf.dpi);
                            self.worker.submit_load(WorkerCommand::LoadPdfPage {
                                path: pdf.path,
                                bytes: pdf.bytes,
                                page_1based: pdf.page_1based,
                                dpi: pdf.dpi,
                                options: self.options,
                                vector_options: self.vector_options,
                            });
                        }
                    }
                }
            }
            HitAction::PdfCancel => {
                self.pdf_modal = None;
            }
            HitAction::Slider(..) | HitAction::Splitter | HitAction::CanvasPane(_) => {}
        }
        self.invalidate();
    }

    fn paint(&mut self, hdc: HDC) {
        self.compute_layout();
        self.ensure_overlay_bitmap(hdc);
        if !self.backbuffer.ensure(hdc, self.client_w, self.client_h) {
            return;
        }
        self.hits.clear();

        let w = self.backbuffer.width;
        let h = self.backbuffer.height;
        let mem_dc = self.backbuffer.mem_dc;
        let hover = self.hover_id;
        let mut next_id = 1u32;

        // 1. Background fill
        let top_y = self.body_top();
        let body_h = (ch_palette_y(h) - top_y).max(160);
        {
            let buf = self.backbuffer.pixels_mut();
            fill_rect(buf, w, h, Rect::new(0, 0, w, h), BG_DARK);
            fill_rect(buf, w, h, Rect::new(0, 0, w, HEADER_H), SURFACE);
            fill_rect(buf, w, h, Rect::new(0, HEADER_H - 1, w, 1), BORDER);
            if top_y > HEADER_H {
                fill_rect(buf, w, h, Rect::new(0, HEADER_H, w, TAB_BAR_H), SURFACE);
                fill_rect(buf, w, h, Rect::new(0, top_y - 1, w, 1), BORDER);
            }
            fill_rect(buf, w, h, Rect::new(0, ch_palette_y(h), w, PALETTE_BAR_H), SURFACE);
            fill_rect(buf, w, h, Rect::new(0, ch_palette_y(h), w, 1), BORDER);
            fill_rect(buf, w, h, Rect::new(0, ch_footer_y(h), w, FOOTER_H), SURFACE);
            fill_rect(buf, w, h, Rect::new(0, ch_footer_y(h), w, 1), BORDER);
            fill_rect(buf, w, h, Rect::new(0, top_y, LEFT_W, body_h), SURFACE);
            fill_rect(buf, w, h, Rect::new(LEFT_W - 1, top_y, 1, body_h), BORDER);

            let right_x = w - self.panel_width;
            fill_rect(buf, w, h, Rect::new(right_x - SPLITTER_W, top_y, SPLITTER_W, body_h), BG_DARK);
            fill_rect(buf, w, h, Rect::new(right_x - 1, top_y, 1, body_h), BORDER);
            fill_rect(buf, w, h, Rect::new(right_x, top_y, self.panel_width, body_h), SURFACE);
            draw_seal_logo(buf, w, h, Rect::new(12, 11, 24, 24));
        }

        self.hits.push(HitItem {
            id: next_id,
            rect: Rect::new(w - self.panel_width - SPLITTER_W, top_y, SPLITTER_W + 2, body_h),
            action: HitAction::Splitter,
            enabled: true,
            cursor: IDC_SIZEWE,
        });
        next_id += 1;

        // 2. Canvas viewports (images + overlays via fast GDI StretchDIBits + AlphaBlend)
        if self.source.is_none() {
            let center_w = (w - LEFT_W - SPLITTER_W - self.panel_width).max(160);
            let center_h = body_h;
            let card_w = 420.min(center_w - 20);
            let card_h = 150;
            let card = Rect::new(
                LEFT_W + (center_w - card_w).max(0) / 2,
                top_y + (center_h - card_h).max(0) / 2,
                card_w,
                card_h,
            );
            {
                let buf = self.backbuffer.pixels_mut();
                rounded_rect(buf, w, h, card, 10.0, SURFACE, Some(BORDER));
            }
            draw_text(
                mem_dc,
                self.fonts.bold,
                Rect::new(card.x + 16, card.y + 20, card.w - 32, 24),
                "Откройте изображение или PDF-файл",
                TEXT,
                DT_CENTER | DT_SINGLELINE,
            );
            draw_text(
                mem_dc,
                self.fonts.small,
                Rect::new(card.x + 16, card.y + 48, card.w - 32, 36),
                "Перетащите файл сюда, нажмите Ctrl+O или вставьте из буфера (Ctrl+V)",
                MUTED,
                DT_CENTER | DT_WORDBREAK,
            );
            let btn = Rect::new(card.x + (card.w - 190) / 2, card.y + 96, 190, 32);
            self.draw_btn(&mut next_id, hover, btn, "Открыть файл / PDF", true, false, true, HitAction::Open);
        } else {
            // Paint side-by-side divider if 2 panes
            if self.pane_count == 2 {
                let div_x = self.pane_bounds[0].right();
                let buf = self.backbuffer.pixels_mut();
                fill_rect(buf, w, h, Rect::new(div_x, top_y, 4, body_h), BORDER);
            }
            for pane_idx in 0..self.pane_count {
                let vp = self.pane_bounds[pane_idx];
                self.hits.push(HitItem {
                    id: next_id,
                    rect: vp,
                    action: HitAction::CanvasPane(pane_idx),
                    enabled: true,
                    cursor: if self.tool == Tool::SelectRegion { IDC_CROSS } else { IDC_SIZEALL },
                });
                next_id += 1;

                self.paint_viewport_pane(mem_dc, pane_idx, vp);
            }

            // Zoom % badge bottom-right of canvas
            let zoom_text = format!("{:.0}%", self.fit_relative_zoom() * 100.0);
            let last_vp = self.pane_bounds[self.pane_count - 1];
            let badge = Rect::new(last_vp.right() - 72, last_vp.bottom() - 32, 60, 22);
            {
                let buf = self.backbuffer.pixels_mut();
                rounded_rect(buf, w, h, badge, 5.0, RAISED, Some(BORDER));
            }
            draw_text(mem_dc, self.fonts.mono, badge, &zoom_text, MUTED, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }

        // 3. Header controls
        draw_text(mem_dc, self.fonts.bold, Rect::new(42, 0, 128, HEADER_H), &format!("StampVector {}", env!("CARGO_PKG_VERSION")), TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        self.draw_btn(&mut next_id, hover, Rect::new(174, 8, 146, 30), "Открыть файл / PDF", true, false, false, HitAction::Open);
        self.draw_btn(&mut next_id, hover, Rect::new(328, 8, 128, 30), "Вставить (Ctrl+V)", true, false, false, HitAction::Paste);
        let center_x = (w / 2).clamp(468 + 42, (w - 246 - 42).max(468 + 42));
        let undo_btn = Rect::new(center_x - 40, 8, 36, 30);
        let redo_btn = Rect::new(center_x + 4, 8, 36, 30);
        let can_undo_hdr = self.history_index > 0;
        let can_redo_hdr = self.history_index + 1 < self.history.len();
        self.draw_btn(&mut next_id, hover, undo_btn, "", can_undo_hdr, false, false, HitAction::Undo);
        paint_undo_redo_icon(mem_dc, undo_btn, false, if can_undo_hdr { TEXT } else { MUTED });
        self.draw_btn(&mut next_id, hover, redo_btn, "", can_redo_hdr, false, false, HitAction::Redo);
        paint_undo_redo_icon(mem_dc, redo_btn, true, if can_redo_hdr { TEXT } else { MUTED });
        self.draw_btn(&mut next_id, hover, Rect::new(w - 234, 8, 108, 30), "Обновления", true, false, false, HitAction::CheckUpdates);
        self.draw_btn(&mut next_id, hover, Rect::new(w - 118, 8, 106, 30), "О программе", true, false, false, HitAction::About);

        // 3b. Document Tab Bar (if tabs exist)
        if self.has_tab_bar() {
            self.paint_tab_bar(&mut next_id, hover);
        }

        // 4. Left Sidebar (Compare mode, Tools/Zoom, Regions)
        self.paint_left_panel(&mut next_id, hover);

        // 5. Right Sidebar (Inkscape-style parameters, Undo/Redo, Export)
        self.paint_right_panel(&mut next_id, hover);

        // 6. Bottom single-row color palette bar
        self.paint_bottom_palette(&mut next_id, hover);

        // 7. Status Bar
        let fy = ch_footer_y(h);
        let info = if let Some(src) = &self.source {
            let mm_factor = MM_PER_INCH / POINTS_PER_INCH;
            let w_mm = format!("{:.1}", src.page_size_pt.0 * mm_factor).replace('.', ",");
            let h_mm = format!("{:.1}", src.page_size_pt.1 * mm_factor).replace('.', ",");
            format!("{}  ·  {} × {} пикс. ({w_mm} × {h_mm} мм)  ·  {}", src.display_name, src.width, src.height, self.status)
        } else {
            self.status.clone()
        };
        draw_text(
            mem_dc,
            self.fonts.small,
            Rect::new(12, fy, w - 24, FOOTER_H),
            &info,
            if self.status_error { DANGER } else { MUTED },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );

        // 7. PDF Import Modal (if open)
        if self.pdf_modal.is_some() {
            self.paint_pdf_modal(&mut next_id, hover);
        }

        // 8. Final zero-flicker BitBlt to window
        unsafe {
            BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        }
    }

    fn paint_viewport_pane(&mut self, mem_dc: HDC, pane_idx: usize, vp: Rect) {
        let Some(src) = self.source.clone() else {
            return;
        };
        let bw = self.backbuffer.width;
        let bh = self.backbuffer.height;
        let px = vp.x + self.view.origin_x.round() as i32;
        let py = vp.y + self.view.origin_y.round() as i32;
        let pw = ((src.width as f64) * self.view.zoom).round() as i32;
        let ph = ((src.height as f64) * self.view.zoom).round() as i32;

        // Clip paper sheet to viewport
        let paper = Rect::new(
            px.max(vp.x),
            py.max(vp.y),
            (px + pw).min(vp.right()) - px.max(vp.x),
            (py + ph).min(vp.bottom()) - py.max(vp.y),
        );
        if paper.w > 0 && paper.h > 0 {
            let buf = self.backbuffer.pixels_mut();
            fill_rect(buf, bw, bh, paper, PAPER);
            stroke_rect(buf, bw, bh, paper, 1, PAPER_BORDER);
        }

        let overlay_mode = self.compare_mode == CompareMode::Overlay;
        let show_orig = match self.compare_mode {
            CompareMode::SideBySide => pane_idx == 0,
            CompareMode::Toggle => self.toggle_show_original,
            CompareMode::Overlay => !self.overlay_only_vector,
        };
        let overlay_tint_rgb = if self.vector_applied {
            self.fill_color
        } else {
            [
                ((self.overlay_color >> 16) & 0xff) as u8,
                ((self.overlay_color >> 8) & 0xff) as u8,
                (self.overlay_color & 0xff) as u8,
            ]
        };

        if show_orig {
            blit_bgra_image(mem_dc, vp, px, py, pw, ph, src.display_w as i32, src.display_h as i32, &src.display_bgra);
        } else {
            let use_vector_render = if overlay_mode {
                self.geometry.is_some()
            } else {
                self.vector_applied && self.geometry.is_some()
            };
            let render_rgb = if overlay_mode { overlay_tint_rgb } else { self.fill_color };
            if use_vector_render && paper.w > 0 && paper.h > 0 {
                if let Some(geo) = self.geometry.clone() {
                    let local_ox = self.view.origin_x + vp.x as f64 - paper.x as f64;
                    let local_oy = self.view.origin_y + vp.y as f64 - paper.y as f64;
                    let geo_ptr = Arc::as_ptr(&geo) as usize;
                    let ox_bits = local_ox.to_bits();
                    let oy_bits = local_oy.to_bits();
                    let zoom_bits = self.view.zoom.to_bits();
                    let cache_hit = self.vector_vp_cache.as_ref().is_some_and(|c| {
                        c.geo_ptr == geo_ptr
                            && c.fill_color == render_rgb
                            && c.paper_w == paper.w
                            && c.paper_h == paper.h
                            && c.ox_bits == ox_bits
                            && c.oy_bits == oy_bits
                            && c.zoom_bits == zoom_bits
                    });
                    if !cache_hit {
                        match render_stamp_vector_viewport_bgra(
                            src.width,
                            src.height,
                            &geo,
                            paper.w as usize,
                            paper.h as usize,
                            local_ox,
                            local_oy,
                            self.view.zoom,
                            render_rgb,
                        ) {
                            Ok(bgra) => {
                                self.vector_vp_cache = Some(VectorViewportCache {
                                    geo_ptr,
                                    fill_color: render_rgb,
                                    paper_w: paper.w,
                                    paper_h: paper.h,
                                    ox_bits,
                                    oy_bits,
                                    zoom_bits,
                                    bgra,
                                });
                            }
                            Err(_) => {
                                self.vector_vp_cache = None;
                            }
                        }
                    }
                    if let Some(c) = &self.vector_vp_cache {
                        blit_bgra_image(mem_dc, vp, paper.x, paper.y, paper.w, paper.h, paper.w, paper.h, &c.bgra);
                    } else {
                        paint_vector_filled_gdi(mem_dc, paper, local_ox, local_oy, self.view.zoom, &geo, render_rgb);
                    }
                }
            } else if let Some(res) = &self.result_bgra {
                blit_bgra_image(mem_dc, vp, px, py, pw, ph, self.result_w as i32, self.result_h as i32, res);
            } else {
                blit_bgra_image(mem_dc, vp, px, py, pw, ph, src.display_w as i32, src.display_h as i32, &src.display_bgra);
            }
        }

        if overlay_mode && self.overlay_enabled && !self.overlay_only_original && !self.overlay_only_vector {
            let mut blended_vector = false;
            if paper.w > 0 && paper.h > 0 {
                if let Some(geo) = self.geometry.clone() {
                    let local_ox = self.view.origin_x + vp.x as f64 - paper.x as f64;
                    let local_oy = self.view.origin_y + vp.y as f64 - paper.y as f64;
                    let geo_ptr = Arc::as_ptr(&geo) as usize;
                    let ox_bits = local_ox.to_bits();
                    let oy_bits = local_oy.to_bits();
                    let zoom_bits = self.view.zoom.to_bits();
                    let cache_hit = self.overlay_vp_cache.as_ref().is_some_and(|c| {
                        c.geo_ptr == geo_ptr
                            && c.tint_rgb == overlay_tint_rgb
                            && c.paper_w == paper.w
                            && c.paper_h == paper.h
                            && c.ox_bits == ox_bits
                            && c.oy_bits == oy_bits
                            && c.zoom_bits == zoom_bits
                    });
                    if !cache_hit {
                        self.overlay_vp_cache = render_stamp_vector_viewport_premul_bgra(
                            src.width,
                            src.height,
                            &geo,
                            paper.w as usize,
                            paper.h as usize,
                            local_ox,
                            local_oy,
                            self.view.zoom,
                            overlay_tint_rgb,
                        )
                        .ok()
                        .and_then(|bgra| OverlayBitmap::from_premul_bgra(mem_dc, paper.w as usize, paper.h as usize, &bgra))
                        .map(|bmp| OverlayViewportCache {
                            geo_ptr,
                            tint_rgb: overlay_tint_rgb,
                            paper_w: paper.w,
                            paper_h: paper.h,
                            ox_bits,
                            oy_bits,
                            zoom_bits,
                            bmp,
                        });
                    }
                    if let Some(c) = &self.overlay_vp_cache {
                        blend_overlay_image(mem_dc, vp, paper.x, paper.y, paper.w, paper.h, &c.bmp, self.overlay_opacity);
                        blended_vector = true;
                    }
                }
            }
            if !blended_vector {
                if let Some((_, _, ref overlay_bmp)) = self.overlay_cache {
                    blend_overlay_image(mem_dc, vp, px, py, pw, ph, overlay_bmp, self.overlay_opacity);
                }
            }
        }

        let draw_contours = self.show_paths && (self.compare_mode != CompareMode::SideBySide || pane_idx == 1);
        if draw_contours {
            if let Some(geo) = &self.geometry {
                paint_vector_contours(mem_dc, vp, self.view.origin_x, self.view.origin_y, self.view.zoom, geo, self.contour_color, self.path_stroke_width);
            }
        }

        // Isolate selected region dimming + region borders (rect, lasso, or polygon)
        {
            let primary_rect = if self.isolate_region_preview {
                self.primary_selected()
                    .and_then(|id| self.regions.iter().find(|x| x.id == id))
                    .map(|r| (r.x, r.y, r.width, r.height))
            } else {
                None
            };
            let selected_ids = &self.selected_regions;
            let buf = self.backbuffer.pixels_mut();
            if let Some((rx, ry, rw, rh)) = primary_rect {
                let rx0 = (vp.x + (self.view.origin_x + rx as f64 * self.view.zoom).round() as i32).max(vp.x);
                let ry0 = (vp.y + (self.view.origin_y + ry as f64 * self.view.zoom).round() as i32).max(vp.y);
                let rx1 = (vp.x + (self.view.origin_x + (rx + rw) as f64 * self.view.zoom).round() as i32).min(vp.right());
                let ry1 = (vp.y + (self.view.origin_y + (ry + rh) as f64 * self.view.zoom).round() as i32).min(vp.bottom());
                fill_alpha_rect(buf, bw, bh, Rect::new(vp.x, vp.y, vp.w, (ry0 - vp.y).max(0)), 0x000000, 0.45);
                fill_alpha_rect(buf, bw, bh, Rect::new(vp.x, ry1, vp.w, (vp.bottom() - ry1).max(0)), 0x000000, 0.45);
                fill_alpha_rect(buf, bw, bh, Rect::new(vp.x, ry0, (rx0 - vp.x).max(0), (ry1 - ry0).max(0)), 0x000000, 0.45);
                fill_alpha_rect(buf, bw, bh, Rect::new(rx1, ry0, (vp.right() - rx1).max(0), (ry1 - ry0).max(0)), 0x000000, 0.45);
            }
            for r in &self.regions {
                let sel = selected_ids.contains(&r.id);
                if r.polygon.len() < 3 {
                    let rx = vp.x + (self.view.origin_x + r.x as f64 * self.view.zoom).round() as i32;
                    let ry = vp.y + (self.view.origin_y + r.y as f64 * self.view.zoom).round() as i32;
                    let rw = ((r.width as f64) * self.view.zoom).round() as i32;
                    let rh = ((r.height as f64) * self.view.zoom).round() as i32;
                    if rx < vp.right() && ry < vp.bottom() && rx + rw > vp.x && ry + rh > vp.y {
                        stroke_rect(buf, bw, bh, Rect::new(rx, ry, rw.max(2), rh.max(2)), 2, if sel { ACCENT } else { 0x64748b });
                    }
                }
            }
            if let Some(RegionDrawState::Rect { pane_idx: d_pane, x0, y0, x1, y1 }) = &self.region_draw {
                if *d_pane == pane_idx {
                    let dr = Rect::new((*x0).min(*x1), (*y0).min(*y1), (x1 - x0).abs(), (y1 - y0).abs());
                    fill_alpha_rect(buf, bw, bh, dr, ACCENT, 0.14);
                    stroke_rect(buf, bw, bh, dr, 2, ACCENT);
                }
            }
        }

        // Vector polylines for Lasso / Polygon regions, plus pivot crosshair & live draw previews
        for r in &self.regions {
            if r.polygon.len() >= 3 {
                let sel = self.is_selected(r.id);
                let screen_pts: Vec<POINT> = r
                    .polygon
                    .iter()
                    .map(|&[ix, iy]| POINT {
                        x: vp.x + (self.view.origin_x + ix * self.view.zoom).round() as i32,
                        y: vp.y + (self.view.origin_y + iy * self.view.zoom).round() as i32,
                    })
                    .collect();
                paint_polyline(mem_dc, vp, &screen_pts, true, if sel { ACCENT } else { 0x64748b }, 2);
            }
        }
        if let Some(pid) = self.primary_selected() {
            if let Some(r) = self.regions.iter().find(|r| r.id == pid) {
                let x0 = vp.x + (self.view.origin_x + r.x as f64 * self.view.zoom).round() as i32;
                let y0 = vp.y + (self.view.origin_y + r.y as f64 * self.view.zoom).round() as i32;
                let x1 = vp.x + (self.view.origin_x + (r.x + r.width) as f64 * self.view.zoom).round() as i32;
                let y1 = vp.y + (self.view.origin_y + (r.y + r.height) as f64 * self.view.zoom).round() as i32;

                // Draggable symmetry axis line centered on the object
                if let Some((ax, horizontal)) = self.region_sym_axis_coord(r) {
                    if horizontal {
                        let ay = vp.y + (self.view.origin_y + ax * self.view.zoom).round() as i32;
                        paint_dashed_line(mem_dc, vp, x0, ay, x1, ay, 0xf59e0b);
                    } else {
                        let ax_s = vp.x + (self.view.origin_x + ax * self.view.zoom).round() as i32;
                        paint_dashed_line(mem_dc, vp, ax_s, y0, ax_s, y1, 0xf59e0b);
                    }
                }

                // 8 mouse resize handles on primary selected region
                let xm = (x0 + x1) / 2;
                let ym = (y0 + y1) / 2;
                let handles = [(x0, y0), (xm, y0), (x1, y0), (x1, ym), (x1, y1), (xm, y1), (x0, y1), (x0, ym)];
                let buf = self.backbuffer.pixels_mut();
                for &(hx, hy) in &handles {
                    if vp.contains(hx, hy) {
                        fill_rect(buf, bw, bh, Rect::new(hx - 4, hy - 4, 8, 8), 0xffffff);
                        stroke_rect(buf, bw, bh, Rect::new(hx - 4, hy - 4, 8, 8), 1, ACCENT);
                    }
                }
            }
        }
        if !self.selected_regions.is_empty() {
            let mut min_x = f64::INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            for r in self.regions.iter().filter(|r| self.is_selected(r.id)) {
                min_x = min_x.min(r.x as f64);
                min_y = min_y.min(r.y as f64);
                max_x = max_x.max((r.x + r.width) as f64);
                max_y = max_y.max((r.y + r.height) as f64);
            }
            let cx = vp.x + (self.view.origin_x + (min_x + max_x) * 0.5 * self.view.zoom).round() as i32;
            let cy = vp.y + (self.view.origin_y + (min_y + max_y) * 0.5 * self.view.zoom).round() as i32;
            paint_crosshair(mem_dc, vp, cx, cy, 0xf59e0b);
        }
        match &self.region_draw {
            Some(RegionDrawState::Lasso { pane_idx: d_pane, points }) if *d_pane == pane_idx => {
                let screen_pts: Vec<POINT> = points
                    .iter()
                    .map(|&[ix, iy]| POINT {
                        x: vp.x + (self.view.origin_x + ix * self.view.zoom).round() as i32,
                        y: vp.y + (self.view.origin_y + iy * self.view.zoom).round() as i32,
                    })
                    .collect();
                paint_polyline(mem_dc, vp, &screen_pts, true, ACCENT, 2);
            }
            Some(RegionDrawState::Polygon { pane_idx: d_pane, points, hover }) if *d_pane == pane_idx => {
                let mut screen_pts: Vec<POINT> = points
                    .iter()
                    .map(|&[ix, iy]| POINT {
                        x: vp.x + (self.view.origin_x + ix * self.view.zoom).round() as i32,
                        y: vp.y + (self.view.origin_y + iy * self.view.zoom).round() as i32,
                    })
                    .collect();
                screen_pts.push(POINT {
                    x: vp.x + (self.view.origin_x + hover[0] * self.view.zoom).round() as i32,
                    y: vp.y + (self.view.origin_y + hover[1] * self.view.zoom).round() as i32,
                });
                paint_polyline(mem_dc, vp, &screen_pts, false, ACCENT, 2);
                let buf = self.backbuffer.pixels_mut();
                for (i, &[ix, iy]) in points.iter().enumerate() {
                    let sx = vp.x + (self.view.origin_x + ix * self.view.zoom).round() as i32;
                    let sy = vp.y + (self.view.origin_y + iy * self.view.zoom).round() as i32;
                    if vp.contains(sx, sy) {
                        fill_rect(buf, bw, bh, Rect::new(sx - 3, sy - 3, 7, 7), if i == 0 { 0xf59e0b } else { 0xffffff });
                        stroke_rect(buf, bw, bh, Rect::new(sx - 3, sy - 3, 7, 7), 1, ACCENT);
                    }
                }
            }
            _ => {}
        }

        // Region badges text
        for r in &self.regions {
            let sel = self.is_selected(r.id);
            let rx = vp.x + (self.view.origin_x + r.x as f64 * self.view.zoom).round() as i32;
            let ry = vp.y + (self.view.origin_y + r.y as f64 * self.view.zoom).round() as i32;
            if vp.contains(rx.max(vp.x), (ry - 10).max(vp.y)) {
                let tag = Rect::new(rx.max(vp.x), (ry - 20).max(vp.y + 2), 92, 18);
                {
                    let buf = self.backbuffer.pixels_mut();
                    rounded_rect(buf, bw, bh, tag, 3.0, if sel { ACCENT } else { 0x475569 }, None);
                }
                draw_text(mem_dc, self.fonts.small, tag, &r.name, 0xffffff, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
        }

        // Top-left pane badge
        let result_label = if self.vector_applied {
            match self.compare_mode {
                CompareMode::SideBySide => "Готовый вектор",
                CompareMode::Toggle => "Готовый вектор (Space)",
                CompareMode::Overlay => "Наложение",
            }
        } else {
            match self.compare_mode {
                CompareMode::SideBySide => "Предпросмотр трассировки",
                CompareMode::Toggle => "Предпросмотр (Space)",
                CompareMode::Overlay => "Наложение",
            }
        };
        let label = match self.compare_mode {
            CompareMode::SideBySide => if pane_idx == 0 { "Исходник" } else { result_label },
            CompareMode::Toggle => if self.toggle_show_original { "Исходник (Space)" } else { result_label },
            CompareMode::Overlay => "Наложение",
        };
        let pill = Rect::new(vp.x + 8, vp.y + 8, 174, 22);
        {
            let buf = self.backbuffer.pixels_mut();
            rounded_rect(buf, bw, bh, pill, 4.0, SURFACE, Some(BORDER));
        }
        draw_text(mem_dc, self.fonts.small, pill, label, TEXT, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }

    fn paint_tab_bar(&mut self, next_id: &mut u32, hover: Option<u32>) {
        let w = self.backbuffer.width;
        let ty = HEADER_H + 3;
        let th = TAB_BAR_H - 6;
        let tab_count = self.tabs.len();
        if tab_count == 0 {
            return;
        }
        let max_w = (w - 48).max(140);
        let tab_w = (max_w / tab_count as i32).clamp(120, 220);
        let mut tx = 10;
        let titles: Vec<String> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if i == self.active_tab {
                    self.source
                        .as_ref()
                        .map_or_else(|| t.source.display_name.clone(), |s| s.display_name.clone())
                } else {
                    t.source.display_name.clone()
                }
            })
            .collect();
        for (i, title) in titles.iter().enumerate() {
            if tx + tab_w > w - 38 {
                break;
            }
            let active = i == self.active_tab;
            let body_r = Rect::new(tx, ty, tab_w - 24, th);
            let close_r = Rect::new(tx + tab_w - 22, ty, 20, th);
            self.draw_btn(next_id, hover, body_r, title, true, active, false, HitAction::SwitchTab(i));
            self.draw_btn(next_id, hover, close_r, "×", true, false, false, HitAction::CloseTab(i));
            tx += tab_w + 6;
        }
        if tx + 28 <= w - 8 {
            self.draw_btn(next_id, hover, Rect::new(tx, ty, 26, th), "+", true, false, false, HitAction::Open);
        }
    }

    fn paint_left_panel(&mut self, next_id: &mut u32, hover: Option<u32>) {
        let mem_dc = self.backbuffer.mem_dc;
        let x = 10;
        let pw = LEFT_W - 20;
        let mut y = self.body_top() + 10;

        draw_text(mem_dc, self.fonts.small, Rect::new(x, y, pw, 16), "СРАВНЕНИЕ", MUTED, DT_LEFT | DT_SINGLELINE);
        y += 20;
        self.draw_btn(next_id, hover, Rect::new(x, y, pw, 26), "2 окна", true, self.compare_mode == CompareMode::SideBySide, false, HitAction::Compare(CompareMode::SideBySide));
        y += 30;
        self.draw_btn(next_id, hover, Rect::new(x, y, pw, 26), "1 окно", true, self.compare_mode == CompareMode::Toggle, false, HitAction::Compare(CompareMode::Toggle));
        y += 30;
        self.draw_btn(next_id, hover, Rect::new(x, y, pw, 26), "Наложение", true, self.compare_mode == CompareMode::Overlay, false, HitAction::Compare(CompareMode::Overlay));
        y += 32;

        if self.compare_mode == CompareMode::Overlay {
            let ov_label = if self.overlay_enabled { "Наложение: вкл" } else { "Наложение: выкл" };
            self.draw_btn(next_id, hover, Rect::new(x, y, pw, 25), ov_label, true, self.overlay_enabled, false, HitAction::ToggleOverlayEnabled);
            y += 29;
            let hw = (pw - 6) / 2;
            self.draw_btn(next_id, hover, Rect::new(x, y, hw, 25), "Ориг.", true, self.overlay_only_original, false, HitAction::ToggleOverlayOnlyOriginal);
            self.draw_btn(next_id, hover, Rect::new(x + hw + 6, y, hw, 25), "Вектор", true, self.overlay_only_vector, false, HitAction::ToggleOverlayOnlyVector);
            y += 30;
            let pct_str = format!("{:.0}%", self.overlay_opacity * 100.0);
            y = self.draw_slider(next_id, hover, x, y, pw, "Непрозрачность", &pct_str, SliderKey::OverlayOpacity, 0, 100, 10);
        }

        y += 6;
        draw_text(mem_dc, self.fonts.small, Rect::new(x, y, pw, 16), "ИНСТРУМЕНТ И МАСШТАБ", MUTED, DT_LEFT | DT_SINGLELINE);
        y += 20;
        let hw = (pw - 6) / 2;
        self.draw_btn(next_id, hover, Rect::new(x, y, hw, 26), "Рука", true, self.tool == Tool::Pan, false, HitAction::Tool(Tool::Pan));
        self.draw_btn(next_id, hover, Rect::new(x + hw + 6, y, hw, 26), "Область", self.source.is_some(), self.tool == Tool::SelectRegion, false, HitAction::Tool(Tool::SelectRegion));
        y += 29;
        let sw3 = (pw - 8) / 3;
        self.draw_btn(next_id, hover, Rect::new(x, y, sw3, 24), "Прям.", self.source.is_some(), self.tool == Tool::SelectRegion && self.region_shape == RegionShape::Rect, false, HitAction::RegionShapeMode(RegionShape::Rect));
        self.draw_btn(next_id, hover, Rect::new(x + sw3 + 4, y, sw3, 24), "Лассо", self.source.is_some(), self.tool == Tool::SelectRegion && self.region_shape == RegionShape::Lasso, false, HitAction::RegionShapeMode(RegionShape::Lasso));
        self.draw_btn(next_id, hover, Rect::new(x + (sw3 + 4) * 2, y, pw - (sw3 + 4) * 2, 24), "Полигон", self.source.is_some(), self.tool == Tool::SelectRegion && self.region_shape == RegionShape::Polygon, false, HitAction::RegionShapeMode(RegionShape::Polygon));
        y += 28;
        self.draw_btn(next_id, hover, Rect::new(x, y, hw, 25), "Вписать", self.source.is_some(), false, false, HitAction::ZoomFit);
        self.draw_btn(next_id, hover, Rect::new(x + hw + 6, y, hw, 25), "1:1", self.source.is_some(), false, false, HitAction::Zoom100);
        y += 29;
        self.draw_btn(next_id, hover, Rect::new(x, y, 32, 24), "-", self.source.is_some(), false, false, HitAction::ZoomStep(-1));
        let zoom_pct = if self.source.is_some() { format!("{:.0}%", self.fit_relative_zoom() * 100.0) } else { "—".into() };
        draw_text(mem_dc, self.fonts.mono, Rect::new(x + 34, y, pw - 68, 24), &zoom_pct, MUTED, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        self.draw_btn(next_id, hover, Rect::new(x + pw - 32, y, 32, 24), "+", self.source.is_some(), false, false, HitAction::ZoomStep(1));
        y += 28;
        self.draw_btn(next_id, hover, Rect::new(x, y, pw, 25), "Показать контуры", self.geometry.is_some(), self.show_paths, false, HitAction::ToggleShowPaths);
        y += 28;
        self.draw_btn(next_id, hover, Rect::new(x, y, hw, 24), "1 пикс.", self.geometry.is_some(), self.path_stroke_width == 1, false, HitAction::SetPathStrokeWidth(1));
        self.draw_btn(next_id, hover, Rect::new(x + hw + 6, y, hw, 24), "2 пикс.", self.geometry.is_some(), self.path_stroke_width == 2, false, HitAction::SetPathStrokeWidth(2));
        y += 28;
        self.draw_btn(next_id, hover, Rect::new(x, y, pw, 25), "Сбросить настройки", true, false, false, HitAction::ResetLeftSettings);
        y += 30;

        draw_text(mem_dc, self.fonts.small, Rect::new(x, y, pw, 16), "ОБЛАСТИ (CTRL+КЛИК)", MUTED, DT_LEFT | DT_SINGLELINE);
        y += 19;
        let all_w = if self.regions.is_empty() { pw } else { (pw - 4) / 2 };
        self.draw_btn(next_id, hover, Rect::new(x, y, all_w, 24), "Весь макет", true, self.selected_regions.is_empty(), false, HitAction::SelectRegion(None));
        if !self.regions.is_empty() {
            self.draw_btn(next_id, hover, Rect::new(x + all_w + 4, y, pw - all_w - 4, 24), "Удалить все", true, false, false, HitAction::DeleteAllRegions);
        }
        y += 27;

        let max_y = ch_palette_y(self.client_h) - 32;
        let regions = self.regions.clone();
        for r in regions {
            if y + 25 > max_y {
                break;
            }
            let sel = self.is_selected(r.id);
            self.draw_btn(next_id, hover, Rect::new(x, y, pw - 28, 23), &r.name, true, sel, false, HitAction::SelectRegion(Some(r.id)));
            self.draw_btn(next_id, hover, Rect::new(x + pw - 24, y, 24, 23), "×", true, false, false, HitAction::DeleteRegion(r.id));
            y += 26;
        }
        if let Some(sel_id) = self.primary_selected() {
            if y + 25 <= ch_palette_y(self.client_h) - 4 {
                self.draw_btn(next_id, hover, Rect::new(x, y, hw, 24), "Фокус", true, self.isolate_region_preview, false, HitAction::ToggleIsolateRegion);
                self.draw_btn(next_id, hover, Rect::new(x + hw + 6, y, hw, 24), "Найти", true, false, false, HitAction::ZoomToRegion(sel_id));
            }
        }
    }

    fn paint_bottom_palette(&mut self, next_id: &mut u32, hover: Option<u32>) {
        let w = self.backbuffer.width;
        let py = ch_palette_y(self.backbuffer.height);
        let target = self.palette_target;
        let sy = py + (PALETTE_BAR_H - 22) / 2;

        // Unified target switcher pills: Заливка | Контур | Наложение
        let targets = [
            (PaletteTarget::Fill, "Заливка", ((self.fill_color[0] as u32) << 16) | ((self.fill_color[1] as u32) << 8) | (self.fill_color[2] as u32), 78),
            (PaletteTarget::Contour, "Контур", self.contour_color, 74),
            (PaletteTarget::Overlay, "Наложение", self.overlay_color, 96),
        ];
        let mut sx = 10;
        for (tgt, label, dot_col, bw_btn) in targets {
            let r = Rect::new(sx, sy, bw_btn, 22);
            self.draw_btn(next_id, hover, r, &format!("  {label}"), true, target == tgt, false, HitAction::SetPaletteTarget(tgt));
            let bw_buf = self.backbuffer.width;
            let bh_buf = self.backbuffer.height;
            let buf = self.backbuffer.pixels_mut();
            rounded_rect(buf, bw_buf, bh_buf, Rect::new(sx + 6, sy + 6, 10, 10), 2.0, dot_col, Some(0xffffff));
            sx += bw_btn + 4;
        }
        sx += 6;

        let enabled = match target {
            PaletteTarget::Fill => self.vector_applied,
            PaletteTarget::Contour | PaletteTarget::Overlay => self.source.is_some(),
        };
        let active_rgb = match target {
            PaletteTarget::Fill => self.fill_color,
            PaletteTarget::Contour => [
                ((self.contour_color >> 16) & 0xff) as u8,
                ((self.contour_color >> 8) & 0xff) as u8,
                (self.contour_color & 0xff) as u8,
            ],
            PaletteTarget::Overlay => [
                ((self.overlay_color >> 16) & 0xff) as u8,
                ((self.overlay_color >> 8) & 0xff) as u8,
                (self.overlay_color & 0xff) as u8,
            ],
        };

        let sw_w = 26;
        let sw_h = 22;
        let bw_buf = self.backbuffer.width;
        let bh_buf = self.backbuffer.height;
        let max_sx = w - 156;
        for &rgb in &self.palette_colors {
            if sx + sw_w > max_sx {
                break;
            }
            let col_u32 = ((rgb[0] as u32) << 16) | ((rgb[1] as u32) << 8) | (rgb[2] as u32);
            let sr = Rect::new(sx, sy, sw_w, sw_h);
            let active = enabled && active_rgb == rgb;
            let hovered = enabled && hover == Some(*next_id);
            {
                let buf = self.backbuffer.pixels_mut();
                rounded_rect(
                    buf,
                    bw_buf,
                    bh_buf,
                    sr,
                    4.0,
                    col_u32,
                    Some(if active { 0xffffff } else if hovered { MUTED } else { CONTROL_BORDER }),
                );
            }
            self.hits.push(HitItem {
                id: *next_id,
                rect: sr,
                action: HitAction::SelectPaletteColor(rgb),
                enabled,
                cursor: if enabled { IDC_HAND } else { IDC_ARROW },
            });
            *next_id += 1;
            sx += sw_w + 5;
        }

        let spec_rect = Rect::new(sx + 6, sy, 136, sw_h);
        self.draw_btn(next_id, hover, spec_rect, "+ Спектр цветов…", enabled, false, false, HitAction::OpenColorSpectrum);
    }

    fn paint_right_panel(&mut self, next_id: &mut u32, hover: Option<u32>) {
        let mem_dc = self.backbuffer.mem_dc;
        let rx = self.client_w - self.panel_width + 12;
        let pw = self.panel_width - 24;
        let mut y = self.body_top() + 8;

        let panel_title = if self.selected_regions.len() > 1 {
            format!("Выбрано областей: {}", self.selected_regions.len())
        } else if let Some(r) = self.primary_selected().and_then(|id| self.regions.iter().find(|r| r.id == id)) {
            format!("Область: {}", r.name)
        } else {
            "Параметры макета".into()
        };
        draw_text(mem_dc, self.fonts.bold, Rect::new(rx, y, pw - 106, 20), &panel_title, TEXT, DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS);
        if let Some(src) = &self.source {
            let mm_factor = MM_PER_INCH / POINTS_PER_INCH;
            let w_mm = format!("{:.1}", src.page_size_pt.0 * mm_factor).replace('.', ",");
            let h_mm = format!("{:.1}", src.page_size_pt.1 * mm_factor).replace('.', ",");
            let dims = format!("{w_mm}×{h_mm} мм");
            draw_text(mem_dc, self.fonts.mono, Rect::new(rx + pw - 104, y, 104, 20), &dims, MUTED, DT_RIGHT | DT_SINGLELINE);
        }
        y += 22;

        draw_text(mem_dc, self.fonts.small, Rect::new(rx, y, pw, 15), "ТРАССИРОВКА (КАК В INKSCAPE)", MUTED, DT_LEFT | DT_SINGLELINE);
        y += 17;

        let (opts, alphamax, opttol, smooth_step, subpixel_snap) = self.active_options();
        let thr_val = format!("{:.3}", opts.threshold as f64 / 255.0).replace('.', ",");
        y = self.draw_slider(next_id, hover, rx, y, pw, "Порог яркости", &thr_val, SliderKey::Threshold, 0, 255, 2);

        let hw = (pw - 6) / 2;
        self.draw_checkbox(next_id, hover, rx, y, hw, "Обратить", opts.invert, HitAction::ToggleInvert);
        y = self.draw_checkbox(next_id, hover, rx + hw + 6, y, pw - hw - 6, "Субпикс.", subpixel_snap, HitAction::ToggleSubpixelSnap);

        let alp_val = format!("{alphamax:.2}").replace('.', ",");
        y = self.draw_slider(next_id, hover, rx, y, pw, "Сглаживание углов", &alp_val, SliderKey::Alphamax, 0, 134, 5);

        let step_i = smooth_step.round() as i32;
        let step_val = if step_i <= 0 { "Все".into() } else { format!("≤{step_i} пикс") };
        y = self.draw_slider(next_id, hover, rx, y, pw, "Шаг зубцов (пикс.)", &step_val, SliderKey::SmoothStep, 0, 16, 1);

        let thk_val = format!("{:+}", opts.thickness_pixels);
        y = self.draw_slider(next_id, hover, rx, y, pw, "Толщина линий", &thk_val, SliderKey::Thickness, -16, 16, 1);

        let adv_label = if self.show_advanced { "Дополнительно (скрыть) ▾" } else { "Дополнительно ▸" };
        self.draw_btn(next_id, hover, Rect::new(rx, y, pw, 22), adv_label, true, self.show_advanced, false, HitAction::ToggleAdvanced);
        y += 26;

        if self.show_advanced {
            let spk_val = format!("{}", opts.minimum_component_pixels);
            y = self.draw_slider(next_id, hover, rx, y, pw, "Пятна (мин. пикс.)", &spk_val, SliderKey::MinPixels, 0, 100, 1);

            let opt_val = format!("{opttol:.3}").replace('.', ",");
            y = self.draw_slider(next_id, hover, rx, y, pw, "Оптимизация", &opt_val, SliderKey::Opttolerance, 0, 100, 2);
        }

        // ─── GEOMETRY TOOLS (selected regions only) ───
        y += 2;
        let has_sel = !self.selected_regions.is_empty();
        draw_text(mem_dc, self.fonts.small, Rect::new(rx, y, pw, 15), "ГЕОМЕТРИЯ ВЫДЕЛЕННЫХ ОБЛАСТЕЙ", MUTED, DT_LEFT | DT_SINGLELINE);
        y += 17;
        let straight_on = has_sel && self.regions.iter().filter(|r| self.is_selected(r.id)).all(|r| r.straighten_hv);
        self.draw_btn(next_id, hover, Rect::new(rx, y, pw, 24), "Выпрямить углы / контуры", has_sel, straight_on, false, HitAction::ToggleStraightenHV);
        y += 27;

        let rot_deg = self
            .primary_selected()
            .and_then(|id| self.regions.iter().find(|r| r.id == id))
            .map(|r| r.rotation_deg)
            .unwrap_or(0.0);
        let rot_txt = if rot_deg.abs() < 0.05 { "0°".into() } else { format!("{rot_deg:+.0}°") };
        draw_text(mem_dc, self.fonts.small, Rect::new(rx, y, 56, 24), "Поворот:", if has_sel { TEXT } else { MUTED }, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        let rx0 = rx + 58;
        let rw_rem = pw - 58;
        let bw4 = (rw_rem - 42 - 16) / 4;
        self.draw_btn(next_id, hover, Rect::new(rx0, y, bw4, 24), "-5°", has_sel, false, false, HitAction::RotateDelta(-5));
        self.draw_btn(next_id, hover, Rect::new(rx0 + bw4 + 3, y, bw4, 24), "-1°", has_sel, false, false, HitAction::RotateDelta(-1));
        draw_text(mem_dc, self.fonts.mono, Rect::new(rx0 + (bw4 + 3) * 2, y, 40, 24), &rot_txt, if has_sel { TEXT } else { MUTED }, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        self.draw_btn(next_id, hover, Rect::new(rx0 + (bw4 + 3) * 2 + 42, y, bw4, 24), "+1°", has_sel, false, false, HitAction::RotateDelta(1));
        let reset_x = rx0 + (bw4 + 3) * 3 + 42;
        self.draw_btn(next_id, hover, Rect::new(reset_x, y, (rx + pw - reset_x).max(26), 24), "0°", has_sel && rot_deg.abs() > 0.05, false, false, HitAction::RotateReset);
        y += 27;

        let sym_mode = self.primary_selected().and_then(|id| self.regions.iter().find(|r| r.id == id)).and_then(|r| r.symmetry);
        draw_text(mem_dc, self.fonts.small, Rect::new(rx, y, 66, 24), "Симметрия:", if has_sel { TEXT } else { MUTED }, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        let sx0 = rx + 68;
        let sw4 = (pw - 68 - 9) / 4;
        self.draw_btn(next_id, hover, Rect::new(sx0, y, sw4, 24), "Л→П", has_sel, sym_mode == Some(SymmetryMode::LeftToRight), false, HitAction::ApplySymmetry(SymmetryMode::LeftToRight));
        self.draw_btn(next_id, hover, Rect::new(sx0 + sw4 + 3, y, sw4, 24), "П→Л", has_sel, sym_mode == Some(SymmetryMode::RightToLeft), false, HitAction::ApplySymmetry(SymmetryMode::RightToLeft));
        self.draw_btn(next_id, hover, Rect::new(sx0 + (sw4 + 3) * 2, y, sw4, 24), "В→Н", has_sel, sym_mode == Some(SymmetryMode::TopToBottom), false, HitAction::ApplySymmetry(SymmetryMode::TopToBottom));
        self.draw_btn(next_id, hover, Rect::new(sx0 + (sw4 + 3) * 3, y, (rx + pw) - (sx0 + (sw4 + 3) * 3), 24), "Н→В", has_sel, sym_mode == Some(SymmetryMode::BottomToTop), false, HitAction::ApplySymmetry(SymmetryMode::BottomToTop));
        y += 30;

        // ─── APPLY VECTOR TO OBJECT ───
        draw_text(mem_dc, self.fonts.small, Rect::new(rx, y, pw, 15), "ВЕКТОРИЗАЦИЯ", MUTED, DT_LEFT | DT_SINGLELINE);
        y += 18;
        let apply_label = if self.vector_applied {
            format!("✓ Готовый вектор ({})", format_rgb_hex(self.fill_color))
        } else {
            "Применить вектор к объекту".into()
        };
        self.draw_btn(next_id, hover, Rect::new(rx, y, pw, 36), &apply_label, self.geometry.is_some(), self.vector_applied, !self.vector_applied, HitAction::ApplyVector);
        y += 42;

        // ─── UNDO / EXPORT ───
        draw_text(mem_dc, self.fonts.small, Rect::new(rx, y, pw, 15), "ПРАВКИ И ГОТОВЫЙ МАКЕТ", MUTED, DT_LEFT | DT_SINGLELINE);
        y += 17;
        let can_undo = self.history_index > 0;
        let can_redo = self.history_index + 1 < self.history.len();
        self.draw_btn(next_id, hover, Rect::new(rx, y, hw, 24), "Отменить (Ctrl+Я)", can_undo, false, false, HitAction::Undo);
        self.draw_btn(next_id, hover, Rect::new(rx + hw + 6, y, hw, 24), "Повторить", can_redo, false, false, HitAction::Redo);
        y += 27;
        self.draw_btn(next_id, hover, Rect::new(rx, y, hw, 24), "Сбросить", true, false, false, HitAction::ResetSettings);
        self.draw_btn(next_id, hover, Rect::new(rx + hw + 6, y, hw, 24), "К оригиналу", can_undo, false, false, HitAction::RestoreOriginal);
        y += 29;

        self.draw_btn(next_id, hover, Rect::new(rx, y, pw, 28), "Сохранить SVG", self.geometry.is_some(), false, true, HitAction::SaveSvg);
        y += 31;
        self.draw_btn(next_id, hover, Rect::new(rx, y, hw, 26), "Сохранить PDF", self.geometry.is_some(), false, false, HitAction::SavePdf);
        self.draw_btn(next_id, hover, Rect::new(rx + hw + 6, y, hw, 26), "PNG (прозр.)", self.source.is_some(), false, false, HitAction::SavePng);
    }

    fn paint_pdf_modal(&mut self, next_id: &mut u32, hover: Option<u32>) {
        let Some(pdf) = self.pdf_modal.take() else {
            return;
        };
        let bw = self.backbuffer.width;
        let bh = self.backbuffer.height;
        let mem_dc = self.backbuffer.mem_dc;

        let card_w = 640;
        let card_h = 374;
        let cx = (bw - card_w) / 2;
        let cy = (bh - card_h) / 2;
        let card = Rect::new(cx, cy, card_w, card_h);
        {
            let buf = self.backbuffer.pixels_mut();
            fill_alpha_rect(buf, bw, bh, Rect::new(0, 0, bw, bh), 0x000000, 0.55);
            rounded_rect(buf, bw, bh, card, 8.0, RAISED, Some(CONTROL_BORDER));
        }

        let name = pdf.path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "PDF".into());
        draw_text(mem_dc, self.fonts.bold, Rect::new(cx + 16, cy + 14, card_w - 32, 22), &format!("Параметры импорта PDF · {name}"), TEXT, DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS);

        // Two Inkscape-style mode tabs on top
        let tab_y = cy + 44;
        let tab_w = 188;
        self.draw_btn(next_id, hover, Rect::new(cx + 16, tab_y, tab_w, 28), "Вектор (единая кривая)", true, pdf.mode == PdfImportMode::Vector, false, HitAction::PdfMode(PdfImportMode::Vector));
        self.draw_btn(next_id, hover, Rect::new(cx + 16 + tab_w + 6, tab_y, tab_w + 16, 28), "Растр (сканы и шрифты)", true, pdf.mode == PdfImportMode::Raster, false, HitAction::PdfMode(PdfImportMode::Raster));

        // Left settings/description column
        let lx = cx + 16;
        let lw = 368;
        let ly = tab_y + 42;
        if pdf.mode == PdfImportMode::Vector {
            draw_text(
                mem_dc,
                self.fonts.regular,
                Rect::new(lx, ly, lw, 160),
                "Прямой парсер векторных кривых PDF (Figma, Illustrator, Corel) без растрирования.\n\n• Незамкнутые отрезки автоматически сшиваются.\n• Толщина обводок переводится в замкнутый контур.\n• Пересечения объединяются в единую кривую SVG.\n\nПримечание: текст должен быть переведён в кривые до экспорта PDF (иначе выберите вкладку «Растр»).",
                TEXT,
                DT_LEFT | DT_WORDBREAK,
            );
        } else {
            let (w_pt, h_pt) = pdf.info.page_sizes_pt.get(pdf.page_1based.saturating_sub(1)).copied().unwrap_or((595.0, 842.0));
            let (px_w, px_h) = openvector::pdf_input::pdf_render_dimensions(w_pt, h_pt, pdf.dpi);
            draw_text(mem_dc, self.fonts.regular, Rect::new(lx, ly, 108, 26), "Качество DPI:", MUTED, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            self.draw_btn(next_id, hover, Rect::new(lx + 112, ly, 58, 26), "150", true, pdf.dpi == 150, false, HitAction::PdfDpi(150));
            self.draw_btn(next_id, hover, Rect::new(lx + 174, ly, 58, 26), "300", true, pdf.dpi == 300, false, HitAction::PdfDpi(300));
            self.draw_btn(next_id, hover, Rect::new(lx + 236, ly, 58, 26), "600", true, pdf.dpi == 600, false, HitAction::PdfDpi(600));
            self.draw_btn(next_id, hover, Rect::new(lx + 298, ly, 66, 26), "1200", true, pdf.dpi == 1200, false, HitAction::PdfDpi(1200));
            draw_text(mem_dc, self.fonts.small, Rect::new(lx, ly + 36, lw, 20), &format!("Итоговый растр: {px_w} × {px_h} пикс."), MUTED, DT_LEFT | DT_SINGLELINE);
            draw_text(
                mem_dc,
                self.fonts.small,
                Rect::new(lx, ly + 62, lw, 96),
                "Растрирование страницы через системный движок Windows и последующая трассировка Potrace. Подходит для сканированных документов и PDF со шрифтами не в кривых.",
                MUTED,
                DT_LEFT | DT_WORDBREAK,
            );
        }

        // Right column: page preview box + `< 1 / N >` pagination like Inkscape
        let px = cx + card_w - 224;
        let py_box = tab_y + 2;
        let pbox = Rect::new(px, py_box, 206, 224);
        {
            let buf = self.backbuffer.pixels_mut();
            rounded_rect(buf, bw, bh, pbox, 4.0, SURFACE, Some(CONTROL_BORDER));
        }
        if let Some((pw_img, ph_img, ref pbgra)) = pdf.preview {
            let pad = 8;
            let avail_w = (pbox.w - pad * 2).max(16) as f64;
            let avail_h = (pbox.h - pad * 2).max(16) as f64;
            let scale = (avail_w / pw_img.max(1) as f64).min(avail_h / ph_img.max(1) as f64);
            let dw = (pw_img as f64 * scale).round().max(1.0) as i32;
            let dh = (ph_img as f64 * scale).round().max(1.0) as i32;
            let dx = pbox.x + (pbox.w - dw) / 2;
            let dy = pbox.y + (pbox.h - dh) / 2;
            blit_bgra_image(mem_dc, pbox, dx, dy, dw, dh, pw_img as i32, ph_img as i32, pbgra);
        } else {
            draw_text(mem_dc, self.fonts.small, pbox, "Загрузка превью…", MUTED, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }

        let nav_y = py_box + pbox.h + 10;
        let page = pdf.page_1based;
        let total = pdf.info.page_count;
        self.draw_btn(next_id, hover, Rect::new(px + 22, nav_y, 34, 26), "<", page > 1, false, false, HitAction::PdfPageDelta(-1));
        draw_text(mem_dc, self.fonts.regular, Rect::new(px + 60, nav_y, 86, 26), &format!("{page} / {total}"), TEXT, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        self.draw_btn(next_id, hover, Rect::new(px + 150, nav_y, 34, 26), ">", page < total, false, false, HitAction::PdfPageDelta(1));

        self.draw_btn(next_id, hover, Rect::new(cx + card_w - 220, cy + card_h - 46, 94, 30), "Отмена", true, false, false, HitAction::PdfCancel);
        self.draw_btn(next_id, hover, Rect::new(cx + card_w - 118, cy + card_h - 46, 102, 30), "OK", true, false, true, HitAction::PdfConfirm);
        self.pdf_modal = Some(pdf);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_btn(
        &mut self,
        next_id: &mut u32,
        hover: Option<u32>,
        r: Rect,
        label: &str,
        enabled: bool,
        selected: bool,
        primary: bool,
        action: HitAction,
    ) {
        let id = *next_id;
        *next_id += 1;
        let hovered = enabled && hover == Some(id);
        let fill = if primary {
            if !enabled { 0x26324d } else if hovered { ACCENT_HOVER } else { ACCENT }
        } else if selected {
            SELECTED_BG
        } else if hovered {
            CONTROL_HOVER
        } else {
            CONTROL
        };
        let border = if primary {
            if enabled { ACCENT } else { BORDER }
        } else if selected {
            ACCENT
        } else {
            CONTROL_BORDER
        };
        let text_col = if !enabled { MUTED } else { TEXT };
        let bw = self.backbuffer.width;
        let bh = self.backbuffer.height;
        {
            let buf = self.backbuffer.pixels_mut();
            rounded_rect(buf, bw, bh, r, 5.0, fill, Some(border));
        }
        draw_text(self.backbuffer.mem_dc, self.fonts.regular, r, label, text_col, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        self.hits.push(HitItem {
            id,
            rect: r,
            action,
            enabled,
            cursor: if enabled { IDC_HAND } else { IDC_ARROW },
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_checkbox(
        &mut self,
        next_id: &mut u32,
        hover: Option<u32>,
        x: i32,
        y: i32,
        pw: i32,
        label: &str,
        checked: bool,
        action: HitAction,
    ) -> i32 {
        let id = *next_id;
        *next_id += 1;
        let row_rect = Rect::new(x, y, pw, 25);
        let hovered = hover == Some(id);
        let bw = self.backbuffer.width;
        let bh = self.backbuffer.height;
        {
            let buf = self.backbuffer.pixels_mut();
            rounded_rect(buf, bw, bh, row_rect, 5.0, if hovered { CONTROL_HOVER } else { CONTROL }, Some(CONTROL_BORDER));
            let chk = Rect::new(x + 8, y + 6, 13, 13);
            rounded_rect(buf, bw, bh, chk, 3.0, if checked { ACCENT } else { SURFACE }, Some(if checked { ACCENT } else { CONTROL_BORDER }));
            if checked {
                fill_rect(buf, bw, bh, Rect::new(chk.x + 3, chk.y + 3, 7, 7), 0xffffff);
            }
        }
        draw_text(self.backbuffer.mem_dc, self.fonts.regular, Rect::new(x + 26, y, pw - 32, 25), label, TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        self.hits.push(HitItem { id, rect: row_rect, action, enabled: true, cursor: IDC_HAND });
        y + 29
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_slider(
        &mut self,
        next_id: &mut u32,
        hover: Option<u32>,
        x: i32,
        y: i32,
        w: i32,
        label: &str,
        value_text: &str,
        key: SliderKey,
        min: i32,
        max: i32,
        step: i32,
    ) -> i32 {
        let mem_dc = self.backbuffer.mem_dc;
        draw_text(mem_dc, self.fonts.regular, Rect::new(x, y, w - 92, 22), label, TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        self.draw_btn(next_id, hover, Rect::new(x + w - 90, y + 1, 20, 20), "-", true, false, false, HitAction::StepOption(key, -step));
        draw_text(mem_dc, self.fonts.mono, Rect::new(x + w - 68, y + 1, 46, 20), value_text, TEXT, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        self.draw_btn(next_id, hover, Rect::new(x + w - 20, y + 1, 20, 20), "+", true, false, false, HitAction::StepOption(key, step));

        let track_r = Rect::new(x, y + 22, w, 14);
        let val = self.slider_value(key).clamp(min, max);
        let frac = if max > min { (val - min) as f32 / (max - min) as f32 } else { 0.0 };
        let fill_w = ((w - 8) as f32 * frac).round() as i32;
        let thumb_cx = x as f32 + 4.0 + (w - 8) as f32 * frac;
        let thumb_cy = y as f32 + 29.0;
        let bw = self.backbuffer.width;
        let bh = self.backbuffer.height;
        let hovered = hover == Some(*next_id) || self.active_slider.is_some_and(|(k, ..)| k == key);
        {
            let buf = self.backbuffer.pixels_mut();
            rounded_rect(buf, bw, bh, Rect::new(x, y + 27, w, 4), 2.0, BORDER, None);
            if fill_w > 0 {
                rounded_rect(buf, bw, bh, Rect::new(x, y + 27, fill_w + 4, 4), 2.0, ACCENT, None);
            }
            circle_aa(buf, bw, bh, thumb_cx, thumb_cy, if hovered { 7.0 } else { 6.0 }, ACCENT, Some(0xffffff));
        }
        self.hits.push(HitItem {
            id: *next_id,
            rect: track_r,
            action: HitAction::Slider(key, min, max),
            enabled: true,
            cursor: IDC_HAND,
        });
        *next_id += 1;
        y + 41
    }
}

fn ch_palette_y(h: i32) -> i32 {
    (h - FOOTER_H - PALETTE_BAR_H).max(HEADER_H)
}

fn ch_footer_y(h: i32) -> i32 {
    (h - FOOTER_H).max(HEADER_H)
}

fn slider_bounds(key: SliderKey) -> (i32, i32) {
    match key {
        SliderKey::Threshold => (0, 255),
        SliderKey::MinPixels => (0, 100),
        SliderKey::Alphamax => (0, 134),
        SliderKey::SmoothStep => (0, 16),
        SliderKey::Opttolerance => (0, 100),
        SliderKey::Thickness => (-16, 16),
        SliderKey::OverlayOpacity => (0, 100),
    }
}

fn reveal_in_explorer(path: &Path) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const ASFW_ANY: u32 = 0xFFFF_FFFF;

    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut clean = abs.to_string_lossy().into_owned();
    if let Some(stripped) = clean.strip_prefix("\\\\?\\") {
        clean = stripped.to_owned();
    }
    let Some(parent) = Path::new(&clean).parent().map(|p| p.to_path_buf()) else {
        return;
    };
    let dir_str = parent.to_string_lossy().into_owned();
    unsafe {
        AllowSetForegroundWindow(ASFW_ANY);
    }

    std::thread::spawn(move || {
        let script = r#"
$ProgressPreference = 'SilentlyContinue'
$target = $env:SV_REVEAL_TARGET
$dir = $env:SV_REVEAL_DIR.Replace('/', '\').TrimEnd('\')
$name = [IO.Path]::GetFileName($target)
try {
    $shell = New-Object -ComObject Shell.Application
    foreach ($w in $shell.Windows()) {
        try {
            $folder = $w.Document.Folder
            $p = $folder.Self.Path
            if ($p -and ($p.Replace('/', '\').TrimEnd('\') -ieq $dir)) {
                try {
                    $item = $folder.ParseName($name)
                    if ($item) {
                        $w.Document.SelectItem($item, 29)
                    }
                } catch {}
                Write-Output ("HWND:" + [string]$w.HWND)
                exit 0
            }
        } catch {}
    }
} catch {}
"#;
        let existing_hwnd: Option<HWND> = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script])
            .env("SV_REVEAL_TARGET", &clean)
            .env("SV_REVEAL_DIR", &dir_str)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()
            .and_then(|out| {
                let text = String::from_utf8_lossy(&out.stdout);
                text.lines().find_map(|line| {
                    line.trim()
                        .strip_prefix("HWND:")
                        .and_then(|s| s.trim().parse::<isize>().ok())
                        .filter(|&h| h != 0)
                        .map(|h| h as HWND)
                })
            });

        if let Some(hwnd) = existing_hwnd {
            unsafe {
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                BringWindowToTop(hwnd);
                SetForegroundWindow(hwnd);
            }
            return;
        }

        let op = wide("open");
        let exe = wide("explorer.exe");
        let params = wide(&format!("/select,\"{clean}\""));
        unsafe {
            ShellExecuteW(0, op.as_ptr(), exe.as_ptr(), params.as_ptr(), std::ptr::null(), SW_SHOWNORMAL);
        }
    });
}

fn open_url_in_browser(url: &str) {
    let op = wide("open");
    let target = wide(url);
    unsafe {
        ShellExecuteW(0, op.as_ptr(), target.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
    }
}

fn parse_semver(tag: &str) -> Option<(u64, u64, u64)> {
    let clean = tag.trim().trim_start_matches(['v', 'V']);
    let mut parts = clean.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").split('-').next()?.parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").split('-').next()?.parse::<u64>().ok()?;
    Some((major, minor, patch))
}

fn launch_file(path: &Path) {
    let op = wide("open");
    let target = wide(&path.to_string_lossy());
    unsafe {
        ShellExecuteW(0, op.as_ptr(), target.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
    }
}

fn show_update_result(hwnd: HWND, res: Result<Option<ReleaseInfo>, String>) -> Option<(String, String)> {
    let current_ver = env!("CARGO_PKG_VERSION");
    let title = wide("Обновление StampVector");
    match res {
        Ok(Some(info)) => {
            let tag = &info.tag;
            let newer = match (parse_semver(tag), parse_semver(current_ver)) {
                (Some(latest), Some(cur)) => latest > cur,
                _ => tag.trim_start_matches(['v', 'V']) != current_ver,
            };
            if newer {
                if let (Some(dl_url), Some(name)) = (info.setup_url, info.setup_name) {
                    let msg = wide(&format!(
                        "Доступна новая версия StampVector {tag} (установлена v{current_ver}).\n\nСкачать и запустить русский установщик ({name})?\nПри установке программа предложит закрыть текущее окно."
                    ));
                    if unsafe { MessageBoxW(hwnd, msg.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONINFORMATION) } == IDYES {
                        return Some((dl_url, name));
                    }
                } else {
                    let msg = wide(&format!(
                        "Доступна новая версия StampVector {tag} (установлена v{current_ver}).\n\nОткрыть страницу скачивания на GitHub?"
                    ));
                    if unsafe { MessageBoxW(hwnd, msg.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONINFORMATION) } == IDYES {
                        open_url_in_browser(&info.html_url);
                    }
                }
            } else {
                let msg = wide(&format!(
                    "У вас установлена актуальная версия StampVector v{current_ver} (последний релиз: {tag})."
                ));
                unsafe { MessageBoxW(hwnd, msg.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION) };
            }
        }
        Ok(None) => {
            let msg = wide(&format!(
                "Текущая версия: v{current_ver}.\nОпубликованных релизов на GitHub Releases пока нет.\n\nОткрыть страницу сборок GitHub Actions?"
            ));
            if unsafe { MessageBoxW(hwnd, msg.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONINFORMATION) } == IDYES {
                open_url_in_browser("https://github.com/konst252/StampVector/actions/workflows/russian-windows-portable.yml");
            }
        }
        Err(err) => {
            let msg = wide(&format!(
                "Не удалось проверить обновления: {err}\n\nОткрыть страницу релизов на GitHub вручную?"
            ));
            if unsafe { MessageBoxW(hwnd, msg.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONWARNING) } == IDYES {
                open_url_in_browser("https://github.com/konst252/StampVector/releases");
            }
        }
    }
    None
}

fn slider_value_from_x(r: Rect, mx: i32, min: i32, max: i32) -> i32 {
    let frac = ((mx - (r.x + 4)) as f64 / (r.w - 8).max(1) as f64).clamp(0.0, 1.0);
    (min as f64 + frac * (max - min) as f64).round() as i32
}

fn save_file_dialog(
    hwnd: HWND,
    title: &str,
    filter: &str,
    def_ext: &str,
    default_name: &str,
    initial_dir: Option<&Path>,
) -> Option<PathBuf> {
    let valid_dir = initial_dir.filter(|d| !d.as_os_str().is_empty() && d.is_dir());
    let prefill = match valid_dir {
        Some(dir) => dir.join(default_name).to_string_lossy().into_owned(),
        None => default_name.to_owned(),
    };
    let mut buf = vec![0u16; 1024];
    for (i, ch) in prefill.encode_utf16().enumerate().take(buf.len() - 1) {
        buf[i] = ch;
    }
    let init_dir_w = valid_dir.map(|d| wide(&d.to_string_lossy()));
    let title_w = wide(title);
    let filter_w = wide(filter);
    let ext_w = wide(def_ext);
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = hwnd;
    ofn.lpstrFilter = filter_w.as_ptr();
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = buf.len() as u32;
    ofn.lpstrInitialDir = init_dir_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
    ofn.lpstrTitle = title_w.as_ptr();
    ofn.lpstrDefExt = ext_w.as_ptr();
    ofn.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    if unsafe { GetSaveFileNameW(&mut ofn) } != 0 {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    } else {
        None
    }
}

fn show_about_dialog(hwnd: HWND) {
    let title = wide(&format!("О программе StampVector v{}", env!("CARGO_PKG_VERSION")));
    let text = wide(&format!(
        "StampVector v{} — лёгкое 2D-приложение для быстрой векторизации печатей, штампов и логотипов.\n\n\
         • Быстрый движок Potrace и нативный 2D-рендер без тяжёлых 3D-шейдеров\n\
         • Настройки в стиле Inkscape: порог яркости, инверсия, пятна, сглаживание углов, оптимизация, толщина линий\n\
         • Импорт PNG/JPG/BMP/TIFF/GIF, буфер обмена (Ctrl+V) и страницы PDF\n\
         • Экспорт в чистый чёрный SVG, векторный PDF и PNG с прозрачным фоном\n\n\
         Основано на движке OpenVector. Лицензия AGPL-3.0.",
        env!("CARGO_PKG_VERSION"),
    ));
    unsafe {
        MessageBoxW(hwnd, text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION);
    }
}

enum ClipboardPayload {
    File(PathBuf),
    Encoded(Vec<u8>),
    RawBgra { width: usize, height: usize, bgra: Vec<u8> },
}

fn read_clipboard_payload(hwnd: HWND) -> Result<Option<ClipboardPayload>, String> {
    unsafe {
        let png_fmt = RegisterClipboardFormatW(wide("PNG").as_ptr());
        if OpenClipboard(hwnd) == 0 {
            return Err("Не удалось открыть буфер обмена Windows.".into());
        }
        let result = (|| -> Result<Option<ClipboardPayload>, String> {
            if png_fmt != 0 && IsClipboardFormatAvailable(png_fmt) != 0 {
                let h = GetClipboardData(png_fmt);
                if h != 0 {
                    let size = GlobalSize(h);
                    let ptr = GlobalLock(h) as *const u8;
                    if !ptr.is_null() && size > 8 {
                        let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
                        GlobalUnlock(h);
                        return Ok(Some(ClipboardPayload::Encoded(bytes)));
                    }
                    GlobalUnlock(h);
                }
            }
            for fmt in [CF_DIBV5, CF_DIB] {
                if IsClipboardFormatAvailable(fmt) != 0 {
                    let h = GetClipboardData(fmt);
                    if h != 0 {
                        let size = GlobalSize(h);
                        let ptr = GlobalLock(h) as *const u8;
                        if !ptr.is_null() && size >= std::mem::size_of::<BITMAPINFOHEADER>() {
                            let data = std::slice::from_raw_parts(ptr, size).to_vec();
                            GlobalUnlock(h);
                            if let Some((w, h_px, bgra)) = decode_dib(&data) {
                                return Ok(Some(ClipboardPayload::RawBgra { width: w, height: h_px, bgra }));
                            }
                        } else {
                            GlobalUnlock(h);
                        }
                    }
                }
            }
            if IsClipboardFormatAvailable(CF_HDROP) != 0 {
                let h = GetClipboardData(CF_HDROP);
                if h != 0 {
                    let count = DragQueryFileW(h, u32::MAX, std::ptr::null_mut(), 0);
                    if count > 0 {
                        let len = DragQueryFileW(h, 0, std::ptr::null_mut(), 0) as usize;
                        let mut buf = vec![0u16; len + 1];
                        DragQueryFileW(h, 0, buf.as_mut_ptr(), buf.len() as u32);
                        return Ok(Some(ClipboardPayload::File(PathBuf::from(String::from_utf16_lossy(&buf[..len])))));
                    }
                }
            }
            Ok(None)
        })();
        CloseClipboard();
        result
    }
}

fn decode_dib(data: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    if data.len() < 40 {
        return None;
    }
    let bi_size = u32::from_le_bytes(data[0..4].try_into().ok()?) as usize;
    let width = i32::from_le_bytes(data[4..8].try_into().ok()?);
    let height_raw = i32::from_le_bytes(data[8..12].try_into().ok()?);
    let bpp = u16::from_le_bytes(data[14..16].try_into().ok()?) as usize;
    let comp = u32::from_le_bytes(data[16..20].try_into().ok()?);
    let clr_used = u32::from_le_bytes(data[32..36].try_into().ok()?) as usize;
    if width <= 0 || height_raw == 0 || !matches!(bpp, 24 | 32 | 8) {
        return None;
    }
    let w = width as usize;
    let h = height_raw.unsigned_abs() as usize;
    let top_down = height_raw < 0;
    let masks_bytes = if comp == BI_BITFIELDS && bi_size == 40 { 12 } else { 0 };
    let pal_bytes = if bpp == 8 { (if clr_used == 0 { 256 } else { clr_used }) * 4 } else { 0 };
    let px_off = bi_size + masks_bytes + pal_bytes;
    let stride = ((w * bpp + 31) / 32) * 4;
    if px_off + stride * h > data.len() {
        return None;
    }
    let pal = &data[bi_size + masks_bytes..px_off];
    let pixels = &data[px_off..];
    let mut out = vec![255u8; w * h * 4];
    let mut any_alpha_nonzero = false;
    for y in 0..h {
        let src_row = if top_down { y } else { h - 1 - y };
        let row = &pixels[src_row * stride..];
        for x in 0..w {
            let di = (y * w + x) * 4;
            match bpp {
                32 => {
                    let si = x * 4;
                    let a = row[si + 3];
                    if a != 0 {
                        any_alpha_nonzero = true;
                    }
                    out[di..di + 4].copy_from_slice(&[row[si], row[si + 1], row[si + 2], a]);
                }
                24 => {
                    let si = x * 3;
                    out[di..di + 4].copy_from_slice(&[row[si], row[si + 1], row[si + 2], 255]);
                }
                8 => {
                    let idx = row[x] as usize * 4;
                    if idx + 3 < pal.len() {
                        out[di..di + 4].copy_from_slice(&[pal[idx], pal[idx + 1], pal[idx + 2], 255]);
                    }
                }
                _ => {}
            }
        }
    }
    if bpp == 32 && !any_alpha_nonzero {
        for p in out.chunks_exact_mut(4) {
            p[3] = 255;
        }
    }
    Some((w, h, out))
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: UINT, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_CREATE {
        return 0;
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWL_USERDATA) } as *mut AppState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let app = unsafe { &mut *ptr };

    match msg {
        WM_GETMINMAXINFO => {
            let mmi = unsafe { &mut *(lparam as *mut MINMAXINFO) };
            mmi.ptMinTrackSize.x = 920;
            mmi.ptMinTrackSize.y = 600;
            0
        }
        WM_SIZE => {
            app.client_w = (lparam & 0xffff) as i16 as i32;
            app.client_h = ((lparam >> 16) & 0xffff) as i16 as i32;
            app.compute_layout();
            app.invalidate();
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            if hdc != 0 {
                app.paint(hdc);
                unsafe { EndPaint(hwnd, &ps) };
            }
            0
        }
        WM_APP_WORKER => {
            app.handle_worker_events();
            0
        }
        0x0113 /* WM_TIMER */ => {
            if wparam == TIMER_TRACE_RELEASE {
                unsafe { KillTimer(hwnd, TIMER_TRACE_RELEASE) };
                if app.pending_final_trace {
                    app.pending_final_trace = false;
                    app.request_trace(true);
                }
            }
            0
        }
        WM_SETCURSOR => {
            if (lparam & 0xffff) as isize == HTCLIENT {
                let hover_hit = app
                    .hover_id
                    .and_then(|id| app.hits.iter().find(|h| h.id == id));
                let cursor_id = match hover_hit {
                    Some(h) if matches!(h.action, HitAction::CanvasPane(_)) => app.canvas_cursor,
                    Some(h) => h.cursor,
                    None => IDC_ARROW,
                };
                unsafe { SetCursor(LoadCursorW(0, cursor_id as *const u16)) };
                return 1;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_LBUTTONDOWN => {
            let x = (lparam & 0xffff) as i16 as i32;
            let y = ((lparam >> 16) & 0xffff) as i16 as i32;
            unsafe { SetCapture(hwnd) };

            if app.pdf_modal.is_some() {
                if let Some(hit) = app.hits.iter().rev().find(|h| h.enabled && h.rect.contains(x, y)) {
                    let act = hit.action.clone();
                    app.execute_action(act);
                }
                return 0;
            }

            if let Some(hit) = app.hits.iter().rev().find(|h| h.enabled && h.rect.contains(x, y)) {
                let action = hit.action.clone();
                let rect = hit.rect;
                match action {
                    HitAction::Splitter => {
                        app.splitter_drag = Some((x, app.panel_width));
                    }
                    HitAction::Slider(key, min, max) => {
                        app.active_slider = Some((key, min, max, rect));
                        let val = slider_value_from_x(rect, x, min, max);
                        app.set_slider_value(key, val);
                        if key != SliderKey::OverlayOpacity {
                            app.request_trace(!key.is_raster_only());
                        } else {
                            app.invalidate();
                        }
                    }
                    HitAction::CanvasPane(pane_idx) => {
                        if app.source.is_some() {
                            let ctrl = unsafe { GetKeyState(VK_CONTROL) } < 0;
                            let pt = app.screen_to_img(pane_idx, x, y);
                            if !ctrl {
                                if let Some((rid, kind, cur)) = app.hit_region_manip(pane_idx, x, y) {
                                    app.canvas_cursor = cur;
                                    let orig_full_regions: Vec<StampRegion> = if kind == HandleKind::Move {
                                        app.regions
                                            .iter()
                                            .filter(|r| app.selected_regions.contains(&r.id))
                                            .cloned()
                                            .collect()
                                    } else {
                                        Vec::new()
                                    };
                                    let orig_regions = if kind == HandleKind::Move {
                                        orig_full_regions
                                            .iter()
                                            .map(|r| (r.id, r.x, r.y, r.width, r.height, r.polygon.clone(), r.symmetry_axis, r.pivot))
                                            .collect()
                                    } else {
                                        app.regions
                                            .iter()
                                            .filter(|r| r.id == rid)
                                            .map(|r| (r.id, r.x, r.y, r.width, r.height, r.polygon.clone(), r.symmetry_axis, r.pivot))
                                            .collect()
                                    };
                                    app.region_manip = Some(RegionManipState {
                                        pane_idx,
                                        kind,
                                        region_id: rid,
                                        start_img: pt,
                                        orig_regions,
                                        orig_full_regions,
                                        changed: false,
                                    });
                                    app.invalidate();
                                    return 0;
                                }
                            }
                            if app.tool == Tool::SelectRegion {
                                match app.region_shape {
                                    RegionShape::Rect => {
                                        app.region_draw = Some(RegionDrawState::Rect { pane_idx, x0: x, y0: y, x1: x, y1: y });
                                    }
                                    RegionShape::Lasso => {
                                        app.region_draw = Some(RegionDrawState::Lasso { pane_idx, points: vec![pt] });
                                    }
                                    RegionShape::Polygon => {
                                        if ctrl && app.region_draw.is_none() {
                                            if let Some(hit_id) = app.regions.iter().rev().find(|r| r.contains_point(pt[0], pt[1])).map(|r| r.id) {
                                                app.toggle_select_region_id(hit_id, true);
                                            }
                                        } else {
                                            let mut close_pts: Option<Vec<[f64; 2]>> = None;
                                            match &mut app.region_draw {
                                                Some(RegionDrawState::Polygon { pane_idx: dp, points, .. }) if *dp == pane_idx => {
                                                    let first = points[0];
                                                    let dist_screen = (pt[0] - first[0]).hypot(pt[1] - first[1]) * app.view.zoom;
                                                    if points.len() >= 3 && dist_screen <= 10.0 {
                                                        close_pts = Some(std::mem::take(points));
                                                    } else if let Some(&last) = points.last() {
                                                        if (pt[0] - last[0]).hypot(pt[1] - last[1]) * app.view.zoom >= 3.0 {
                                                            points.push(pt);
                                                        }
                                                    }
                                                }
                                                _ => {
                                                    app.region_draw = Some(RegionDrawState::Polygon { pane_idx, points: vec![pt], hover: pt });
                                                }
                                            }
                                            if let Some(pts) = close_pts {
                                                app.region_draw = None;
                                                app.finish_polygon_region(RegionShape::Polygon, pts);
                                            }
                                        }
                                    }
                                }
                            } else {
                                app.pan_drag = Some((x, y, app.view.origin_x, app.view.origin_y));
                            }
                            app.invalidate();
                        }
                    }
                    other => app.execute_action(other),
                }
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            if let Some(RegionDrawState::Polygon { points, .. }) = app.region_draw.take() {
                if points.len() >= 3 {
                    app.finish_polygon_region(RegionShape::Polygon, points);
                }
                app.invalidate();
            }
            0
        }
        WM_MBUTTONDOWN | WM_RBUTTONDOWN => {
            let x = (lparam & 0xffff) as i16 as i32;
            let y = ((lparam >> 16) & 0xffff) as i16 as i32;
            if app.source.is_some() && app.pdf_modal.is_none() {
                unsafe { SetCapture(hwnd) };
                app.pan_drag = Some((x, y, app.view.origin_x, app.view.origin_y));
            }
            0
        }
        WM_MOUSEMOVE => {
            let x = (lparam & 0xffff) as i16 as i32;
            let y = ((lparam >> 16) & 0xffff) as i16 as i32;
            if !app.mouse_tracking {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe { TrackMouseEvent(&mut tme) };
                app.mouse_tracking = true;
            }

            if let Some((start_x, start_w)) = app.splitter_drag {
                app.panel_width = start_w + (start_x - x);
                app.compute_layout();
                app.invalidate();
                return 0;
            }
            if let Some((key, min, max, rect)) = app.active_slider {
                let val = slider_value_from_x(rect, x, min, max);
                if app.slider_value(key) != val {
                    app.set_slider_value(key, val);
                    if key == SliderKey::OverlayOpacity {
                        app.invalidate();
                    } else if key.is_raster_only() {
                        app.request_trace(false);
                    } else {
                        app.pending_final_trace = true;
                        unsafe { SetTimer(hwnd, TIMER_TRACE_RELEASE, 95, std::ptr::null()) };
                        app.invalidate();
                    }
                }
                return 0;
            }
            if let Some((sx, sy, ox, oy)) = app.pan_drag {
                app.view.origin_x = ox + (x - sx) as f64;
                app.view.origin_y = oy + (y - sy) as f64;
                app.invalidate();
                return 0;
            }
            if let Some(mut manip) = app.region_manip.take() {
                if let Some(src) = &app.source {
                    let pt = app.screen_to_img(manip.pane_idx, x, y);
                    let dx = (pt[0] - manip.start_img[0]).round() as isize;
                    let dy = (pt[1] - manip.start_img[1]).round() as isize;
                    let src_w = src.width;
                    let src_h = src.height;
                    match manip.kind {
                        HandleKind::Move => {
                            if dx != 0 || dy != 0 {
                                manip.changed = true;
                            }
                            for &(rid, ox, oy, ow, oh, ref orig_poly, orig_sym_ax, orig_pivot) in &manip.orig_regions {
                                if let Some(r) = app.regions.iter_mut().find(|r| r.id == rid) {
                                    let nx = (ox as isize + dx).clamp(0, src_w.saturating_sub(ow) as isize) as usize;
                                    let ny = (oy as isize + dy).clamp(0, src_h.saturating_sub(oh) as isize) as usize;
                                    let ddx = nx as f64 - ox as f64;
                                    let ddy = ny as f64 - oy as f64;
                                    r.x = nx;
                                    r.y = ny;
                                    if !orig_poly.is_empty() {
                                        r.polygon = orig_poly.iter().map(|&[px, py]| [px + ddx, py + ddy]).collect();
                                    }
                                    r.pivot = orig_pivot.map(|[px, py]| [px + ddx, py + ddy]);
                                    if let Some(ax) = orig_sym_ax {
                                        let horizontal = r.symmetry.is_some_and(|m| matches!(m, SymmetryMode::TopToBottom | SymmetryMode::BottomToTop));
                                        r.symmetry_axis = Some(ax + if horizontal { ddy } else { ddx });
                                    }
                                }
                            }
                        }
                        HandleKind::SymmetryAxis => {
                            if let Some(r) = app.regions.iter_mut().find(|r| r.id == manip.region_id) {
                                let horizontal = r.symmetry.is_some_and(|m| matches!(m, SymmetryMode::TopToBottom | SymmetryMode::BottomToTop));
                                let val = if horizontal {
                                    pt[1].clamp(r.y as f64 + 1.0, (r.y + r.height) as f64 - 1.0)
                                } else {
                                    pt[0].clamp(r.x as f64 + 1.0, (r.x + r.width) as f64 - 1.0)
                                };
                                if r.symmetry_axis != Some(val) {
                                    r.symmetry_axis = Some(val);
                                    manip.changed = true;
                                }
                            }
                        }
                        other => {
                            if let Some(&(rid, ox, oy, ow, oh, ref orig_poly, _, _)) = manip.orig_regions.first() {
                                if let Some(r) = app.regions.iter_mut().find(|r| r.id == rid) {
                                    let ox0 = ox as isize;
                                    let oy0 = oy as isize;
                                    let ox1 = (ox + ow) as isize;
                                    let oy1 = (oy + oh) as isize;
                                    let mut nx0 = ox0;
                                    let mut ny0 = oy0;
                                    let mut nx1 = ox1;
                                    let mut ny1 = oy1;
                                    match other {
                                        HandleKind::ResizeNW | HandleKind::ResizeW | HandleKind::ResizeSW => {
                                            nx0 = (ox0 + dx).clamp(0, ox1 - 6);
                                        }
                                        _ => {}
                                    }
                                    match other {
                                        HandleKind::ResizeNE | HandleKind::ResizeE | HandleKind::ResizeSE => {
                                            nx1 = (ox1 + dx).clamp(nx0 + 6, src_w as isize);
                                        }
                                        _ => {}
                                    }
                                    match other {
                                        HandleKind::ResizeNW | HandleKind::ResizeN | HandleKind::ResizeNE => {
                                            ny0 = (oy0 + dy).clamp(0, oy1 - 6);
                                        }
                                        _ => {}
                                    }
                                    match other {
                                        HandleKind::ResizeSW | HandleKind::ResizeS | HandleKind::ResizeSE => {
                                            ny1 = (oy1 + dy).clamp(ny0 + 6, src_h as isize);
                                        }
                                        _ => {}
                                    }
                                    let nx = nx0 as usize;
                                    let ny = ny0 as usize;
                                    let nw = (nx1 - nx0) as usize;
                                    let nh = (ny1 - ny0) as usize;
                                    if nx != r.x || ny != r.y || nw != r.width || nh != r.height {
                                        manip.changed = true;
                                        r.x = nx;
                                        r.y = ny;
                                        r.width = nw;
                                        r.height = nh;
                                        if !orig_poly.is_empty() && ow > 0 && oh > 0 {
                                            r.polygon = orig_poly
                                                .iter()
                                                .map(|&[px, py]| {
                                                    [
                                                        nx as f64 + ((px - ox as f64) / ow as f64) * nw as f64,
                                                        ny as f64 + ((py - oy as f64) / oh as f64) * nh as f64,
                                                    ]
                                                })
                                                .collect();
                                        }
                                        r.pivot = None;
                                        r.symmetry_axis = None;
                                    }
                                }
                            }
                        }
                    }
                }
                app.region_manip = Some(manip);
                app.invalidate();
                return 0;
            }
            match &mut app.region_draw {
                Some(RegionDrawState::Rect { x1, y1, .. }) => {
                    *x1 = x;
                    *y1 = y;
                    app.invalidate();
                    return 0;
                }
                Some(RegionDrawState::Lasso { pane_idx, points }) => {
                    let vp = app.pane_bounds[(*pane_idx).min(app.pane_count.saturating_sub(1))];
                    let pt = [
                        ((x - vp.x) as f64 - app.view.origin_x) / app.view.zoom,
                        ((y - vp.y) as f64 - app.view.origin_y) / app.view.zoom,
                    ];
                    if let Some(&last) = points.last() {
                        if (pt[0] - last[0]).hypot(pt[1] - last[1]) * app.view.zoom >= 3.0 {
                            points.push(pt);
                            app.invalidate();
                        }
                    }
                    return 0;
                }
                Some(RegionDrawState::Polygon { pane_idx, hover, .. }) => {
                    let vp = app.pane_bounds[(*pane_idx).min(app.pane_count.saturating_sub(1))];
                    *hover = [
                        ((x - vp.x) as f64 - app.view.origin_x) / app.view.zoom,
                        ((y - vp.y) as f64 - app.view.origin_y) / app.view.zoom,
                    ];
                    app.invalidate();
                    return 0;
                }
                None => {}
            }

            let next_hit = app
                .hits
                .iter()
                .rev()
                .find(|h| h.enabled && h.rect.contains(x, y));
            let next_hover = next_hit.map(|h| h.id);
            let next_canvas_cursor = match next_hit {
                Some(h) => match h.action {
                    HitAction::CanvasPane(pane_idx) => {
                        if let Some((_, _, cur)) = app.hit_region_manip(pane_idx, x, y) {
                            cur
                        } else if app.tool == Tool::SelectRegion {
                            IDC_CROSS
                        } else {
                            IDC_SIZEALL
                        }
                    }
                    _ => h.cursor,
                },
                None => IDC_ARROW,
            };
            if next_hover != app.hover_id || next_canvas_cursor != app.canvas_cursor {
                app.hover_id = next_hover;
                app.canvas_cursor = next_canvas_cursor;
                app.invalidate();
            }
            0
        }
        WM_MOUSELEAVE => {
            app.mouse_tracking = false;
            if app.hover_id.take().is_some() {
                app.invalidate();
            }
            0
        }
        WM_LBUTTONUP | WM_MBUTTONUP | WM_RBUTTONUP => {
            unsafe { ReleaseCapture() };
            if app.splitter_drag.take().is_some() {
                app.invalidate();
            }
            if let Some((key, ..)) = app.active_slider.take() {
                unsafe { KillTimer(hwnd, TIMER_TRACE_RELEASE) };
                app.pending_final_trace = false;
                if key != SliderKey::OverlayOpacity {
                    app.push_history();
                    app.request_trace(true);
                } else {
                    app.invalidate();
                }
            }
            app.pan_drag = None;
            if let Some(manip) = app.region_manip.take() {
                if manip.changed {
                    if manip.kind == HandleKind::Move {
                        for old_r in manip.orig_full_regions {
                            if app.region_has_edits(&old_r) {
                                let moved_id = old_r.id;
                                app.bake_region(old_r);
                                if let Some(moved_r) = app.regions.iter_mut().find(|r| r.id == moved_id) {
                                    moved_r.options = app.options;
                                    moved_r.alphamax = None;
                                    moved_r.opttolerance = None;
                                    moved_r.smooth_max_step = None;
                                    moved_r.subpixel_snap = None;
                                    moved_r.smoothness = None;
                                    moved_r.curve_complexity = None;
                                    moved_r.detect_corners = None;
                                    moved_r.straighten_hv = false;
                                    moved_r.rotation_deg = 0.0;
                                    moved_r.pivot = None;
                                    moved_r.symmetry = None;
                                    moved_r.symmetry_axis = None;
                                }
                            }
                        }
                    }
                    app.push_history();
                    app.request_trace(true);
                }
                app.invalidate();
            }
            if matches!(app.region_draw, Some(RegionDrawState::Rect { .. } | RegionDrawState::Lasso { .. })) {
                let draw_done = app.region_draw.take();
                let ctrl = unsafe { GetKeyState(VK_CONTROL) } < 0;
                match draw_done {
                    Some(RegionDrawState::Rect { pane_idx, x0, y0, x1, y1 }) => {
                        if (x1 - x0).abs() < 6 && (y1 - y0).abs() < 6 {
                            let pt = app.screen_to_img(pane_idx, x1, y1);
                            if let Some(hit_id) = app.regions.iter().rev().find(|r| r.contains_point(pt[0], pt[1])).map(|r| r.id) {
                                app.toggle_select_region_id(hit_id, ctrl);
                            } else if !ctrl {
                                app.selected_regions.clear();
                                app.isolate_region_preview = false;
                            }
                        } else if let Some(src) = &app.source {
                            let vp = app.pane_bounds[pane_idx.min(app.pane_count - 1)];
                            let ix0 = ((x0.min(x1) - vp.x) as f64 - app.view.origin_x) / app.view.zoom;
                            let iy0 = ((y0.min(y1) - vp.y) as f64 - app.view.origin_y) / app.view.zoom;
                            let ix1 = ((x0.max(x1) - vp.x) as f64 - app.view.origin_x) / app.view.zoom;
                            let iy1 = ((y0.max(y1) - vp.y) as f64 - app.view.origin_y) / app.view.zoom;
                            let rx = ix0.floor().clamp(0.0, src.width as f64) as usize;
                            let ry = iy0.floor().clamp(0.0, src.height as f64) as usize;
                            let rx2 = ix1.ceil().clamp(0.0, src.width as f64) as usize;
                            let ry2 = iy1.ceil().clamp(0.0, src.height as f64) as usize;
                            let rw = rx2.saturating_sub(rx);
                            let rh = ry2.saturating_sub(ry);
                            if rw >= 6 && rh >= 6 {
                                let id = app.next_region_id;
                                app.next_region_id += 1;
                                app.regions.push(StampRegion {
                                    id,
                                    name: format!("Область {id}"),
                                    x: rx,
                                    y: ry,
                                    width: rw,
                                    height: rh,
                                    options: app.options,
                                    ..StampRegion::default()
                                });
                                app.selected_regions = vec![id];
                                app.push_history();
                                app.request_trace(true);
                            }
                        }
                        app.invalidate();
                    }
                    Some(RegionDrawState::Lasso { points, .. }) => {
                        let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
                        for &[px, py] in &points {
                            min_x = min_x.min(px);
                            min_y = min_y.min(py);
                            max_x = max_x.max(px);
                            max_y = max_y.max(py);
                        }
                        if points.len() < 3 || ((max_x - min_x) * app.view.zoom < 6.0 && (max_y - min_y) * app.view.zoom < 6.0) {
                            if let Some(&pt) = points.first() {
                                if let Some(hit_id) = app.regions.iter().rev().find(|r| r.contains_point(pt[0], pt[1])).map(|r| r.id) {
                                    app.toggle_select_region_id(hit_id, ctrl);
                                } else if !ctrl {
                                    app.selected_regions.clear();
                                    app.isolate_region_preview = false;
                                }
                            }
                        } else {
                            app.finish_polygon_region(RegionShape::Lasso, points);
                        }
                        app.invalidate();
                    }
                    _ => {}
                }
            }
            0
        }
        WM_MOUSEWHEEL => {
            if app.source.is_none() || app.pdf_modal.is_some() {
                return 0;
            }
            let delta = ((wparam >> 16) as u16) as i16 as f64;
            let mut pt = POINT {
                x: (lparam & 0xffff) as i16 as i32,
                y: ((lparam >> 16) & 0xffff) as i16 as i32,
            };
            unsafe { ScreenToClient(hwnd, &mut pt) };
            for i in 0..app.pane_count {
                let vp = app.pane_bounds[i];
                if vp.contains(pt.x, pt.y) {
                    let notches = delta / 120.0;
                    let factor = 1.15f64.powf(notches);
                    app.view.zoom_at((pt.x - vp.x) as f64, (pt.y - vp.y) as f64, factor);
                    app.invalidate();
                    break;
                }
            }
            0
        }
        WM_DROPFILES => {
            let hdrop = wparam as HDROP;
            let count = unsafe { DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0) };
            if count > 0 {
                let len = unsafe { DragQueryFileW(hdrop, 0, std::ptr::null_mut(), 0) } as usize;
                let mut buf = vec![0u16; len + 1];
                unsafe { DragQueryFileW(hdrop, 0, buf.as_mut_ptr(), buf.len() as u32) };
                let path = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
                app.open_or_focus_file(path);
            }
            unsafe { DragFinish(hdrop) };
            0
        }
        WM_COPYDATA => {
            let cds = unsafe { &*(lparam as *const COPYDATASTRUCT) };
            if cds.dwData == STARTUP_FILE_COOKIE && !cds.lpData.is_null() && cds.cbData >= 2 {
                let u16_len = (cds.cbData as usize) / 2;
                let slice = unsafe { std::slice::from_raw_parts(cds.lpData as *const u16, u16_len) };
                let trimmed = slice.iter().position(|&c| c == 0).map_or(slice, |n| &slice[..n]);
                let path_str = String::from_utf16_lossy(trimmed);
                if !path_str.is_empty() {
                    app.open_or_focus_file(PathBuf::from(path_str));
                }
            }
            unsafe {
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                SetForegroundWindow(hwnd);
            }
            1
        }
        WM_KEYDOWN => {
            let vk = wparam as i32;
            let ctrl = unsafe { GetKeyState(VK_CONTROL) } < 0;
            let shift = unsafe { GetKeyState(VK_SHIFT) } < 0;
            if vk == VK_ESCAPE {
                if app.pdf_modal.take().is_some() || app.region_draw.take().is_some() || app.region_manip.take().is_some() {
                    app.invalidate();
                }
                return 0;
            }
            if vk == VK_RETURN {
                if let Some(RegionDrawState::Polygon { points, .. }) = app.region_draw.take() {
                    if points.len() >= 3 {
                        app.finish_polygon_region(RegionShape::Polygon, points);
                    }
                    app.invalidate();
                    return 0;
                }
            }
            if vk == VK_BACK {
                if let Some(RegionDrawState::Polygon { points, .. }) = &mut app.region_draw {
                    if points.len() > 1 {
                        points.pop();
                    } else {
                        app.region_draw = None;
                    }
                    app.invalidate();
                    return 0;
                }
            }
            if vk == VK_DELETE && app.pdf_modal.is_none() {
                app.delete_selected_regions();
                app.invalidate();
                return 0;
            }
            if ctrl {
                match vk {
                    0x4F /* O */ => app.execute_action(HitAction::Open),
                    0x56 /* V */ => app.execute_action(HitAction::Paste),
                    0x53 /* S */ => app.execute_action(HitAction::SaveSvg),
                    0x5A /* Z / Я */ => app.execute_action(if shift { HitAction::Redo } else { HitAction::Undo }),
                    0x59 /* Y */ => app.execute_action(HitAction::Redo),
                    _ => {}
                }
                return 0;
            }
            if vk == VK_SPACE && app.pdf_modal.is_none() {
                match app.compare_mode {
                    CompareMode::Toggle => {
                        app.toggle_show_original = !app.toggle_show_original;
                        app.invalidate();
                    }
                    CompareMode::Overlay => {
                        app.execute_action(HitAction::ToggleOverlayEnabled);
                    }
                    CompareMode::SideBySide => {}
                }
            }
            0
        }
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub fn run(initial_input: Option<PathBuf>) -> i32 {
    unsafe {
        SetProcessDPIAware();
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = wide("StampVectorWin2D");

        // Single-instance handoff: forward file path to already open window as a new tab.
        let existing = FindWindowW(class_name.as_ptr(), std::ptr::null());
        if existing != 0 {
            if let Some(ref path) = initial_input {
                let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
                let raw_s = abs.to_string_lossy();
                let clean_s = raw_s.strip_prefix(r"\\?\").unwrap_or(&raw_s);
                let path_w = wide(clean_s);
                let cds = COPYDATASTRUCT {
                    dwData: STARTUP_FILE_COOKIE,
                    cbData: (path_w.len() * 2) as DWORD,
                    lpData: path_w.as_ptr() as *const c_void,
                };
                SendMessageW(existing, WM_COPYDATA, 0, &cds as *const COPYDATASTRUCT as LPARAM);
            }
            if IsIconic(existing) != 0 {
                ShowWindow(existing, SW_RESTORE);
            }
            SetForegroundWindow(existing);
            return 0;
        }

        let title = wide(&format!("StampVector v{}", env!("CARGO_PKG_VERSION")));
        let icon = LoadIconW(hinstance, 1 as *const u16);

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon,
            hCursor: LoadCursorW(0, IDC_ARROW as *const u16),
            hbrBackground: 0,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: icon,
        };
        RegisterClassExW(&wc);

        let sw = GetSystemMetrics(SM_CXSCREEN).max(1024);
        let sh = GetSystemMetrics(SM_CYSCREEN).max(700);
        let ww = (sw - 64).min(1340);
        let wh = (sh - 72).min(860);
        let wx = ((sw - ww) / 2).max(0);
        let wy = ((sh - wh) / 2).max(0);

        let hwnd = CreateWindowExW(
            WS_EX_ACCEPTFILES,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            wx,
            wy,
            ww,
            wh,
            0,
            0,
            hinstance,
            std::ptr::null(),
        );
        if hwnd == 0 {
            return 1;
        }

        let dark: i32 = 1;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const c_void,
            std::mem::size_of::<i32>() as u32,
        );
        DragAcceptFiles(hwnd, 1);

        let mut state = Box::new(AppState::new(hwnd));
        let state_ptr = &mut *state as *mut AppState;
        SetWindowLongPtrW(hwnd, GWL_USERDATA, state_ptr as isize);

        ShowWindow(hwnd, SW_MAXIMIZE);
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc);
        state.client_w = rc.right - rc.left;
        state.client_h = rc.bottom - rc.top;
        state.compute_layout();

        if let Some(path) = initial_input {
            state.open_file(path);
        }

        InvalidateRect(hwnd, std::ptr::null(), 0);
        UpdateWindow(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        SetWindowLongPtrW(hwnd, GWL_USERDATA, 0);
        drop(state);
        0
    }
}

pub fn run_smoke(input: &Path, output: &Path) -> Result<(), String> {
    let bytes = std::fs::read(input).map_err(|e| format!("Не удалось открыть {}: {e}", input.display()))?;
    let decoded = openvector::image_input::decode_image(&bytes).map_err(|e| e.to_string())?;
    let options = StampTraceOptions {
        threshold: 115,
        minimum_component_pixels: 2,
        ..StampTraceOptions::default()
    };
    let (_, geometry) = openvector::stamp_trace::trace_stamp_with_regions(
        decoded.width,
        decoded.height,
        &decoded.bgra,
        options,
        StampVectorOptions::default(),
        &[],
        None,
    )?;
    let vec_in = VectorOutputInput::new(&geometry, decoded.width as i64, decoded.height as i64);
    let svg = export_stamp_svg(&vec_in).map_err(|e| e.to_string())?;
    std::fs::write(output, svg).map_err(|e| format!("Ошибка записи {}: {e}", output.display()))
}

fn simplify_polyline(points: &[[f64; 2]], eps: f64) -> Vec<[f64; 2]> {
    if points.len() <= 4 {
        return points.to_vec();
    }
    fn rdp(pts: &[[f64; 2]], eps: f64, out: &mut Vec<[f64; 2]>) {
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
            rdp(&pts[..=idx], eps, out);
            rdp(&pts[idx..], eps, out);
        } else {
            out.push(a);
        }
    }
    let mut out = Vec::with_capacity(points.len());
    rdp(points, eps, &mut out);
    if let Some(&last) = points.last() {
        if out.last().copied() != Some(last) {
            out.push(last);
        }
    }
    if out.len() >= 3 {
        out
    } else {
        points.to_vec()
    }
}
