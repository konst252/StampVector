use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};
use gpui::{prelude::*, Bounds, Context, Div, MouseButton, RenderImage, Stateful, Window, canvas, div, img, px, rgba, rgb};
use openvector::{
    pdf_input::PdfInfo,
    stamp_trace::{StampRegion, StampTraceOptions, StampVectorOptions},
};
use crate::{
    controls::{group, hint, icon_button, primary_button, row, segmented},
    jobs::{Bitmap, Command},
    theme,
    viewer::{
        geometry::{Point, Size, ViewerView},
        paint::Scene,
        zoom,
    },
};
use super::{Action, Dialog, OpenVectorApp};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StampCompareMode {
    SideBySide,
    Toggle,
    Overlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StampTool {
    Pan,
    SelectRegion,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct StampSliderDrag {
    pub key: &'static str,
    pub min: i32,
    pub max: i32,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct StampSnapshot {
    pub options: StampTraceOptions,
    pub vector_options: StampVectorOptions,
    pub regions: Vec<StampRegion>,
    pub selected_region: Option<u64>,
}

#[derive(Clone)]
pub(super) enum StampAction {
    CompareMode(StampCompareMode),
    ToggleCompareOriginal,
    ToggleOverlayEnabled,
    ToggleOverlayOnlyOriginal,
    ToggleOverlayOnlyVector,
    OverlayColor(u32),
    PathStrokeWidth(f32),
    Tool(StampTool),
    SelectRegion(Option<u64>),
    DeleteRegion(u64),
    ToggleIsolateRegion,
    ZoomToRegion(u64),
    ToggleOption(&'static str),
    StepOption(&'static str, i32, i32, i32),
    Undo,
    Redo,
    ResetSettings,
    RestoreOriginal,
    ExportSvg,
    ExportPdf,
    ExportPng,
    PdfPageDelta(i32),
    PdfDpi(u32),
    PdfConfirm,
}

#[derive(Clone)]
pub(super) struct PdfImportDialog {
    pub path: PathBuf,
    pub bytes: Arc<Vec<u8>>,
    pub info: PdfInfo,
    pub page_1based: usize,
    pub dpi: u32,
}

pub(super) struct StampWorkspaceState {
    pub active: bool,
    pub options: StampTraceOptions,
    pub vector_options: StampVectorOptions,
    pub regions: Vec<StampRegion>,
    pub next_region_id: u64,
    pub selected_region: Option<u64>,
    pub isolate_region_preview: bool,
    pub compare_mode: StampCompareMode,
    pub toggle_show_original: bool,
    pub overlay_enabled: bool,
    pub overlay_only_original: bool,
    pub overlay_only_vector: bool,
    pub overlay_color: u32,
    pub overlay_opacity: f32,
    pub overlay_cache: Option<(Arc<Vec<u8>>, u32, Arc<RenderImage>)>,
    pub path_stroke_width: f32,
    pub tool: StampTool,
    pub region_drag: Option<(Point, Point)>,
    pub panel_width: f32,
    pub splitter_drag: Option<(f32, f32)>,
    pub slider_bounds: HashMap<&'static str, Bounds<gpui::Pixels>>,
    pub active_slider: Option<StampSliderDrag>,
    pub pane_bounds: Bounds<gpui::Pixels>,
    pub history: Vec<StampSnapshot>,
    pub history_index: usize,
    pub recompute_ticket: u64,
    pub recompute_task: Option<(u64, gpui::Task<()>)>,
}

impl Default for StampWorkspaceState {
    fn default() -> Self {
        // Inkscape-aligned defaults: threshold 0.450 (115/255), speckles 2, alphamax 1.00, opttolerance 0.20.
        let options = StampTraceOptions {
            threshold: 115,
            minimum_component_pixels: 2,
            ..StampTraceOptions::default()
        };
        let vector_options = StampVectorOptions::default();
        let initial = StampSnapshot {
            options,
            vector_options,
            regions: Vec::new(),
            selected_region: None,
        };
        Self {
            active: false,
            options,
            vector_options,
            regions: Vec::new(),
            next_region_id: 1,
            selected_region: None,
            isolate_region_preview: false,
            compare_mode: StampCompareMode::SideBySide,
            toggle_show_original: false,
            overlay_enabled: true,
            overlay_only_original: false,
            overlay_only_vector: false,
            overlay_color: 0xef4444,
            overlay_opacity: 0.60,
            overlay_cache: None,
            path_stroke_width: 1.0,
            tool: StampTool::Pan,
            region_drag: None,
            panel_width: 262.0,
            splitter_drag: None,
            slider_bounds: HashMap::new(),
            active_slider: None,
            pane_bounds: Bounds::default(),
            history: vec![initial],
            history_index: 0,
            recompute_ticket: 0,
            recompute_task: None,
        }
    }
}

impl StampWorkspaceState {
    pub fn snapshot(&self) -> StampSnapshot {
        StampSnapshot {
            options: self.options,
            vector_options: self.vector_options,
            regions: self.regions.clone(),
            selected_region: self.selected_region,
        }
    }

    pub fn push_history(&mut self) {
        let snap = self.snapshot();
        if self.history.get(self.history_index) == Some(&snap) {
            return;
        }
        self.history.truncate(self.history_index + 1);
        self.history.push(snap);
        if self.history.len() > 50 {
            self.history.remove(0);
        }
        self.history_index = self.history.len() - 1;
    }

    pub fn can_undo(&self) -> bool {
        self.history_index > 0
    }

    pub fn can_redo(&self) -> bool {
        self.history_index + 1 < self.history.len()
    }

    pub fn undo(&mut self) -> bool {
        if !self.can_undo() {
            return false;
        }
        self.history_index -= 1;
        let snap = self.history[self.history_index].clone();
        self.apply_snapshot(snap);
        true
    }

    pub fn redo(&mut self) -> bool {
        if !self.can_redo() {
            return false;
        }
        self.history_index += 1;
        let snap = self.history[self.history_index].clone();
        self.apply_snapshot(snap);
        true
    }

    fn apply_snapshot(&mut self, snap: StampSnapshot) {
        self.options = snap.options;
        self.vector_options = snap.vector_options;
        self.regions = snap.regions;
        self.selected_region = snap.selected_region;
        if self.selected_region.is_none() {
            self.isolate_region_preview = false;
        }
    }

    pub fn active_options(&self) -> StampTraceOptions {
        if let Some(id) = self.selected_region {
            if let Some(region) = self.regions.iter().find(|r| r.id == id) {
                return region.options;
            }
        }
        self.options
    }

    pub fn active_options_mut(&mut self) -> &mut StampTraceOptions {
        if let Some(id) = self.selected_region {
            if let Some(pos) = self.regions.iter().position(|r| r.id == id) {
                return &mut self.regions[pos].options;
            }
        }
        &mut self.options
    }

    pub fn active_alphamax(&self) -> f64 {
        self.selected_region
            .and_then(|id| self.regions.iter().find(|r| r.id == id))
            .and_then(|r| r.alphamax)
            .unwrap_or(self.vector_options.alphamax)
    }

    pub fn active_opttolerance(&self) -> f64 {
        self.selected_region
            .and_then(|id| self.regions.iter().find(|r| r.id == id))
            .and_then(|r| r.opttolerance)
            .unwrap_or(self.vector_options.opttolerance)
    }

    pub fn active_smooth_max_step(&self) -> f64 {
        self.selected_region
            .and_then(|id| self.regions.iter().find(|r| r.id == id))
            .and_then(|r| r.smooth_max_step)
            .unwrap_or(self.vector_options.smooth_max_step)
    }

    pub fn active_subpixel_snap(&self) -> bool {
        self.selected_region
            .and_then(|id| self.regions.iter().find(|r| r.id == id))
            .and_then(|r| r.subpixel_snap)
            .unwrap_or(self.vector_options.subpixel_snap)
    }
}

const OVERLAY_COLORS: [(u32, &str); 8] = [
    (0xef4444, "Красный"),
    (0x3b6cf6, "Синий"),
    (0x16a34a, "Зелёный"),
    (0xf97316, "Оранжевый"),
    (0x67e8f9, "Светло-бирюзовый"),
    (0xd1d5db, "Светло-серый"),
    (0xfde047, "Светло-жёлтый"),
    (0x000000, "Чёрный"),
];

impl OpenVectorApp {
    pub(super) fn sync_stamp_scalars_from_state(&mut self) {
        self.stamp_threshold = self.stamp.options.threshold as i32;
        self.stamp_minimum_pixels = self.stamp.options.minimum_component_pixels as i32;
        self.stamp_invert = self.stamp.options.invert;
        self.stamp_thickness_pixels = self.stamp.options.thickness_pixels;
    }

    pub(super) fn sync_stamp_state_from_scalars(&mut self) {
        self.stamp.options.threshold = self.stamp_threshold.clamp(0, 255) as u8;
        self.stamp.options.minimum_component_pixels = self.stamp_minimum_pixels.max(0) as usize;
        self.stamp.options.invert = self.stamp_invert;
        self.stamp.options.thickness_pixels = self.stamp_thickness_pixels.clamp(-32, 32);
    }

    pub(super) fn schedule_stamp_recompute(&mut self, trace_vectors: bool, cx: &mut Context<Self>) {
        if !self.stamp_workspace || self.document.is_none() {
            return;
        }
        self.stamp.recompute_ticket = self.stamp.recompute_ticket.wrapping_add(1);
        let ticket = self.stamp.recompute_ticket;
        let delay = if trace_vectors { 110 } else { 45 };
        self.stamp.recompute_task = Some((
            ticket,
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(delay)).await;
                let _ = this.update(cx, |app, cx| {
                    if app.stamp.recompute_ticket == ticket && app.stamp_workspace && app.document.is_some() {
                        app.run_stamp_recompute_mode(trace_vectors, cx);
                    }
                });
            }),
        ));
    }

    pub(super) fn run_stamp_recompute(&mut self, cx: &mut Context<Self>) {
        self.run_stamp_recompute_mode(true, cx);
    }

    fn run_stamp_recompute_mode(&mut self, trace_vectors: bool, cx: &mut Context<Self>) {
        if self.document.is_none() {
            return;
        }
        if self.busy {
            if let Some(worker) = &self.worker {
                worker.cancel();
            }
            self.clear_pending();
        }
        self.enqueue(
            Command::ProcessStamp {
                options: self.stamp.options,
                vector_options: self.stamp.vector_options,
                regions: self.stamp.regions.clone(),
                trace_vectors,
            },
            None,
            cx,
        );
    }

    fn ensure_overlay_cache(&mut self) {
        let Some(doc) = &self.document else {
            if let Some((_, _, old)) = self.stamp.overlay_cache.take() {
                self.workflows.released_images.push(old);
            }
            return;
        };
        let Some(mask) = doc.vector_mask.as_ref() else {
            return;
        };
        let color = self.stamp.overlay_color;
        if let Some((cached_mask, cached_color, _)) = &self.stamp.overlay_cache {
            if Arc::ptr_eq(cached_mask, mask) && *cached_color == color {
                return;
            }
        }
        let r = ((color >> 16) & 0xff) as u8;
        let g = ((color >> 8) & 0xff) as u8;
        let b = (color & 0xff) as u8;
        let mut bgra = Vec::with_capacity(mask.len() * 4);
        for &a in mask.iter() {
            bgra.extend_from_slice(&[b, g, r, a]);
        }
        let img = Bitmap { width: doc.width, height: doc.height, bgra }.into_render_image();
        if let Some((_, _, old)) = self.stamp.overlay_cache.replace((mask.clone(), color, img)) {
            self.workflows.released_images.push(old);
        }
    }

    pub(super) fn stamp_action(&mut self, action: StampAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            StampAction::CompareMode(mode) => {
                self.stamp.compare_mode = mode;
                self.stamp.pane_bounds = Bounds::default();
            }
            StampAction::ToggleCompareOriginal => {
                self.stamp.toggle_show_original = !self.stamp.toggle_show_original;
            }
            StampAction::ToggleOverlayEnabled => {
                self.stamp.overlay_enabled = !self.stamp.overlay_enabled;
                self.stamp.overlay_only_original = false;
                self.stamp.overlay_only_vector = false;
            }
            StampAction::ToggleOverlayOnlyOriginal => {
                self.stamp.overlay_only_original = !self.stamp.overlay_only_original;
                if self.stamp.overlay_only_original {
                    self.stamp.overlay_only_vector = false;
                }
            }
            StampAction::ToggleOverlayOnlyVector => {
                self.stamp.overlay_only_vector = !self.stamp.overlay_only_vector;
                if self.stamp.overlay_only_vector {
                    self.stamp.overlay_only_original = false;
                    self.stamp.overlay_enabled = true;
                }
            }
            StampAction::OverlayColor(color) => {
                self.stamp.overlay_color = color;
            }
            StampAction::PathStrokeWidth(width) => {
                self.stamp.path_stroke_width = if width <= 1.5 { 1.0 } else { 2.0 };
            }
            StampAction::Tool(tool) => {
                self.stamp.tool = tool;
                self.stamp.region_drag = None;
                self.dragging = None;
            }
            StampAction::SelectRegion(id) => {
                self.stamp.selected_region = id;
                if id.is_none() {
                    self.stamp.isolate_region_preview = false;
                }
            }
            StampAction::DeleteRegion(id) => {
                self.stamp.regions.retain(|r| r.id != id);
                if self.stamp.selected_region == Some(id) {
                    self.stamp.selected_region = None;
                    self.stamp.isolate_region_preview = false;
                }
                self.stamp.push_history();
                self.run_stamp_recompute(cx);
            }
            StampAction::ToggleIsolateRegion => {
                self.stamp.isolate_region_preview = !self.stamp.isolate_region_preview;
            }
            StampAction::ZoomToRegion(id) => {
                if let Some(region) = self.stamp.regions.iter().find(|r| r.id == id).cloned() {
                    let area = self.view.area;
                    if area.width > 0.0 && area.height > 0.0 && region.width > 0 && region.height > 0 {
                        let scale = ((area.width * 0.75) / region.width as f64)
                            .min((area.height * 0.75) / region.height as f64)
                            .clamp(zoom::MINIMUM_SCALE, zoom::MAXIMUM_SCALE);
                        if let Some(mut view) = zoom::direct_scale(&self.view, scale) {
                            let cx_img = region.x as f64 + region.width as f64 / 2.0;
                            let cy_img = region.y as f64 + region.height as f64 / 2.0;
                            view = view.wheel_centered(Point::new(cx_img, cy_img));
                            self.view = view;
                        }
                    }
                }
            }
            StampAction::ToggleOption(key) => {
                if key == "subpixel_snap" {
                    let cur = self.stamp.active_subpixel_snap();
                    if let Some(id) = self.stamp.selected_region {
                        if let Some(r) = self.stamp.regions.iter_mut().find(|r| r.id == id) {
                            r.subpixel_snap = Some(!cur);
                        }
                    } else {
                        self.stamp.vector_options.subpixel_snap = !cur;
                    }
                } else {
                    let opts = self.stamp.active_options_mut();
                    if key == "invert" {
                        opts.invert = !opts.invert;
                    }
                }
                self.stamp.push_history();
                self.sync_stamp_scalars_from_state();
                self.run_stamp_recompute(cx);
            }
            StampAction::StepOption(key, delta, min, max) => {
                let current = self.read_stamp_slider_value(key);
                self.write_stamp_slider_value(key, (current + delta).clamp(min, max));
                self.stamp.push_history();
                self.sync_stamp_scalars_from_state();
                if key != "overlay_opacity" {
                    self.schedule_stamp_recompute(true, cx);
                }
            }
            StampAction::Undo => {
                if self.stamp.undo() {
                    self.sync_stamp_scalars_from_state();
                    self.run_stamp_recompute(cx);
                }
            }
            StampAction::Redo => {
                if self.stamp.redo() {
                    self.sync_stamp_scalars_from_state();
                    self.run_stamp_recompute(cx);
                }
            }
            StampAction::ResetSettings => {
                let def = StampWorkspaceState::default();
                self.stamp.options = def.options;
                self.stamp.vector_options = def.vector_options;
                self.stamp.regions.clear();
                self.stamp.selected_region = None;
                self.stamp.isolate_region_preview = false;
                self.stamp.push_history();
                self.sync_stamp_scalars_from_state();
                self.run_stamp_recompute(cx);
            }
            StampAction::RestoreOriginal => {
                let def = StampWorkspaceState::default();
                self.stamp.options = def.options;
                self.stamp.vector_options = def.vector_options;
                self.stamp.regions.clear();
                self.stamp.selected_region = None;
                self.stamp.isolate_region_preview = false;
                self.stamp.compare_mode = StampCompareMode::Toggle;
                self.stamp.toggle_show_original = true;
                self.stamp.push_history();
                self.sync_stamp_scalars_from_state();
                if self.document.is_some() {
                    self.run_stamp_recompute(cx);
                }
            }
            StampAction::ExportSvg => {
                self.choose_stamp_export("svg", window, cx);
            }
            StampAction::ExportPdf => {
                self.choose_stamp_export("pdf", window, cx);
            }
            StampAction::ExportPng => {
                self.choose_stamp_export("png", window, cx);
            }
            StampAction::PdfPageDelta(delta) => {
                if let Some(Dialog::PdfImport(pdf)) = &mut self.dialog {
                    let max_page = pdf.info.page_count.max(1);
                    let next = (pdf.page_1based as i32 + delta).clamp(1, max_page as i32) as usize;
                    pdf.page_1based = next;
                }
            }
            StampAction::PdfDpi(dpi) => {
                if let Some(Dialog::PdfImport(pdf)) = &mut self.dialog {
                    pdf.dpi = dpi;
                }
            }
            StampAction::PdfConfirm => {
                if let Some(Dialog::PdfImport(pdf)) = self.dialog.clone() {
                    self.close_dialog(window, cx);
                    let mut settings = self.task_input();
                    settings["stampMode"] = serde_json::json!(true);
                    self.enqueue(
                        Command::OpenPdfPage {
                            path: pdf.path,
                            bytes: pdf.bytes,
                            page_index: pdf.page_1based.saturating_sub(1),
                            dpi: pdf.dpi,
                            settings,
                        },
                        None,
                        cx,
                    );
                }
            }
        }
        cx.notify();
    }

    pub(super) fn read_stamp_slider_value(&self, key: &'static str) -> i32 {
        let opts = self.stamp.active_options();
        match key {
            "threshold" => opts.threshold as i32,
            "min_pixels" => opts.minimum_component_pixels as i32,
            "thickness" => opts.thickness_pixels,
            "alphamax" => (self.stamp.active_alphamax() * 100.0).round() as i32,
            "smooth_max_step" => self.stamp.active_smooth_max_step().round() as i32,
            "opttolerance" => (self.stamp.active_opttolerance() * 100.0).round() as i32,
            "uniform_stroke" => match opts.uniform_stroke_width {
                ..=-1 => 1,
                0 => 0,
                n => n.clamp(2, 24),
            },
            "overlay_opacity" => (self.stamp.overlay_opacity * 100.0).round() as i32,
            _ => 0,
        }
    }

    pub(super) fn write_stamp_slider_value(&mut self, key: &'static str, value: i32) {
        match key {
            "overlay_opacity" => {
                self.stamp.overlay_opacity = (value.clamp(0, 100) as f32) / 100.0;
                return;
            }
            "alphamax" => {
                let v = (value.clamp(0, 134) as f64) / 100.0;
                if let Some(id) = self.stamp.selected_region {
                    if let Some(r) = self.stamp.regions.iter_mut().find(|r| r.id == id) {
                        r.alphamax = Some(v);
                        return;
                    }
                }
                self.stamp.vector_options.alphamax = v;
                return;
            }
            "smooth_max_step" => {
                let v = value.clamp(0, 16) as f64;
                if let Some(id) = self.stamp.selected_region {
                    if let Some(r) = self.stamp.regions.iter_mut().find(|r| r.id == id) {
                        r.smooth_max_step = Some(v);
                        return;
                    }
                }
                self.stamp.vector_options.smooth_max_step = v;
                return;
            }
            "opttolerance" => {
                let v = (value.clamp(0, 100) as f64) / 100.0;
                if let Some(id) = self.stamp.selected_region {
                    if let Some(r) = self.stamp.regions.iter_mut().find(|r| r.id == id) {
                        r.opttolerance = Some(v);
                        return;
                    }
                }
                self.stamp.vector_options.opttolerance = v;
                return;
            }
            _ => {}
        }
        let opts = self.stamp.active_options_mut();
        match key {
            "threshold" => opts.threshold = value.clamp(0, 255) as u8,
            "min_pixels" => opts.minimum_component_pixels = value.clamp(0, 500) as usize,
            "thickness" => opts.thickness_pixels = value.clamp(-16, 16),
            "uniform_stroke" => opts.uniform_stroke_width = match value.clamp(0, 24) {
                0 => 0,
                1 => -1,
                n => n,
            },
            _ => {}
        }
    }

    fn choose_stamp_export(&mut self, ext: &'static str, window: &Window, cx: &mut Context<Self>) {
        if self.busy || self.document.is_none() {
            return;
        }
        let source = &self.document.as_ref().expect("loaded document").filename;
        #[cfg(not(target_os = "wasi"))]
        let parent = source.parent().unwrap_or(std::path::Path::new("."));
        let suggested = format!(
            "{}_stamp.{ext}",
            source.file_stem().unwrap_or_default().to_string_lossy()
        );
        #[cfg(target_os = "wasi")]
        let prompt = crate::browser::save_path(&suggested);
        #[cfg(not(target_os = "wasi"))]
        let prompt = cx.prompt_for_new_path(parent, Some(&suggested));
        cx.spawn_in(window, async move |this, cx| {
            let result = prompt.await;
            let _ = this.update_in(cx, |app, _window, cx| match result {
                Ok(Ok(Some(path))) => {
                    if ext == "png" {
                        app.enqueue(Command::ExportStampPng { path, scale: 1.0 }, None, cx);
                    } else {
                        app.stamp_mode = true;
                        let mut opts = app.export_options();
                        opts["layout"] = serde_json::json!("cutouts");
                        app.enqueue(Command::Export { path, options: opts }, None, cx);
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => app.fail(error.to_string(), cx),
                Err(error) => app.fail(error.to_string(), cx),
            });
        })
        .detach();
    }

    pub(super) fn stamp_slider_move(&mut self, event: &gpui::MouseMoveEvent, cx: &mut Context<Self>) -> bool {
        if let Some((start_x, start_width)) = self.stamp.splitter_drag {
            if event.pressed_button != Some(MouseButton::Left) {
                self.stamp.splitter_drag = None;
                return true;
            }
            let delta = start_x - f32::from(event.position.x);
            self.stamp.panel_width = (start_width + delta).clamp(220.0, 420.0);
            cx.notify();
            return true;
        }
        let Some(drag) = self.stamp.active_slider else {
            return false;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.stamp.active_slider = None;
            self.stamp.push_history();
            self.sync_stamp_scalars_from_state();
            if drag.key != "overlay_opacity" {
                self.run_stamp_recompute(cx);
            }
            cx.notify();
            return true;
        }
        self.update_slider_from_x(drag, event.position.x, cx);
        true
    }

    pub(super) fn stamp_slider_release(&mut self, cx: &mut Context<Self>) -> bool {
        let mut handled = false;
        if self.stamp.splitter_drag.take().is_some() {
            handled = true;
        }
        if let Some(drag) = self.stamp.active_slider.take() {
            self.stamp.push_history();
            self.sync_stamp_scalars_from_state();
            if drag.key != "overlay_opacity" {
                // Full fast Potrace vectorization right on slider release.
                self.run_stamp_recompute(cx);
            }
            handled = true;
        }
        if handled {
            cx.notify();
        }
        handled
    }

    fn update_slider_from_x(&mut self, drag: StampSliderDrag, x: gpui::Pixels, cx: &mut Context<Self>) {
        let Some(bounds) = self.stamp.slider_bounds.get(drag.key).copied() else {
            return;
        };
        let width = f32::from(bounds.size.width).max(1.0);
        let ratio = ((f32::from(x - bounds.origin.x)) / width).clamp(0.0, 1.0);
        let value = (drag.min as f32 + ratio * (drag.max - drag.min) as f32).round() as i32;
        if self.read_stamp_slider_value(drag.key) != value {
            self.write_stamp_slider_value(drag.key, value);
            self.sync_stamp_scalars_from_state();
            if drag.key != "overlay_opacity" {
                // While dragging, update lightweight binary preview only (~5-15ms) so old PCs never stutter.
                let is_raster_param = matches!(drag.key, "threshold" | "min_pixels" | "thickness" | "uniform_stroke");
                self.schedule_stamp_recompute(!is_raster_param, cx);
            }
            cx.notify();
        }
    }

    fn format_slider_value(&self, key: &'static str, value: i32) -> String {
        match key {
            "threshold" => format!("{:.3}", value as f64 / 255.0).replace('.', ","),
            "alphamax" => format!("{:.2}", value as f64 / 100.0).replace('.', ","),
            "smooth_max_step" => if value <= 0 { "Все".into() } else { format!("≤{value} пикс") },
            "opttolerance" => format!("{:.3}", value as f64 / 100.0).replace('.', ","),
            "uniform_stroke" => match value {
                0 => "Выкл".into(),
                1 => "Авто".into(),
                n => format!("{n} пикс"),
            },
            "overlay_opacity" => format!("{value}%"),
            _ => value.to_string(),
        }
    }

    fn stamp_slider(
        &self,
        key: &'static str,
        label: &'static str,
        min: i32,
        max: i32,
        step: i32,
        cx: &Context<Self>,
    ) -> Div {
        let value = self.read_stamp_slider_value(key).clamp(min, max);
        let frac = if max > min {
            (value - min) as f32 / (max - min) as f32
        } else {
            0.0
        };
        let entity = cx.entity().downgrade();
        let enabled = !self.busy || key == "overlay_opacity";
        div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(div().text_size(px(12.0)).child(label))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.0))
                            .child(
                                self.stamp_btn(
                                    format!("s-dec-{key}"),
                                    "−",
                                    enabled,
                                    false,
                                    StampAction::StepOption(key, -step, min, max),
                                    cx,
                                )
                                .w(px(20.0))
                                .h(px(20.0))
                                .min_h(px(20.0))
                                .px(px(0.0)),
                            )
                            .child(
                                div()
                                    .min_w(px(46.0))
                                    .text_center()
                                    .font_family("Geist Mono")
                                    .text_size(px(11.0))
                                    .child(self.format_slider_value(key, value)),
                            )
                            .child(
                                self.stamp_btn(
                                    format!("s-inc-{key}"),
                                    "+",
                                    enabled,
                                    false,
                                    StampAction::StepOption(key, step, min, max),
                                    cx,
                                )
                                .w(px(20.0))
                                .h(px(20.0))
                                .min_h(px(20.0))
                                .px(px(0.0)),
                            ),
                    ),
            )
            .child(
                div()
                    .id(format!("s-track-{key}"))
                    .relative()
                    .h(px(16.0))
                    .w_full()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .child(
                        div()
                            .w_full()
                            .h(px(4.0))
                            .rounded_full()
                            .bg(rgb(theme::BORDER))
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative(frac))
                                    .rounded_full()
                                    .bg(rgb(theme::ACCENT)),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(gpui::relative(frac))
                            .ml(px(-5.0))
                            .size(px(10.0))
                            .rounded_full()
                            .bg(rgb(0xffffff))
                            .border_2()
                            .border_color(rgb(theme::ACCENT)),
                    )
                    .child(
                        canvas(
                            move |bounds, _, cx| {
                                let _ = entity.update(cx, |app, _| {
                                    app.stamp.slider_bounds.insert(key, bounds);
                                });
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |app, event: &gpui::MouseDownEvent, _, cx| {
                            if app.dialog.is_some() {
                                return;
                            }
                            let drag = StampSliderDrag { key, min, max };
                            app.stamp.active_slider = Some(drag);
                            app.update_slider_from_x(drag, event.position.x, cx);
                            cx.stop_propagation();
                        }),
                    ),
            )
    }

    fn stamp_btn(
        &self,
        id: impl Into<gpui::ElementId>,
        label: impl Into<gpui::SharedString>,
        enabled: bool,
        selected: bool,
        action: StampAction,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let dialog_action = matches!(
            action,
            StampAction::PdfPageDelta(_) | StampAction::PdfDpi(_) | StampAction::PdfConfirm
        );
        let enabled = enabled && (self.dialog.is_none() || dialog_action);
        icon_button(id, label, enabled, selected, None).when(enabled, |d| {
            d.on_click(cx.listener(move |app, _, window, cx| {
                app.stamp_action(action.clone(), window, cx);
            }))
        })
    }

    fn stamp_check(
        &self,
        id: impl Into<gpui::ElementId>,
        label: impl Into<gpui::SharedString>,
        value: bool,
        action: StampAction,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        self.stamp_btn(id, "", true, false, action, cx)
            .justify_start()
            .gap_2()
            .child(
                div()
                    .size(px(14.0))
                    .flex_none()
                    .rounded(px(3.0))
                    .border_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_color(rgb(if value { theme::ACCENT } else { theme::MUTED }))
                    .bg(rgb(if value { theme::ACCENT } else { theme::CONTROL }))
                    .text_size(px(10.0))
                    .text_color(rgb(0xffffff))
                    .when(value, |d| d.child("✓")),
            )
            .child(label.into())
    }

    /// 3-column StampVector studio layout: compact left controls, huge center
    /// comparison panes, and compact right Inkscape-style settings panel.
    pub(super) fn stamp_workspace_view(&mut self, cx: &Context<Self>) -> Div {
        self.ensure_overlay_cache();
        div()
            .flex()
            .size_full()
            .min_h_0()
            .child(self.stamp_left_panel(cx))
            .child(self.stamp_center_comparison(cx))
            .child(self.stamp_splitter(cx))
            .child(self.stamp_workspace_panel(cx))
    }

    fn stamp_splitter(&self, cx: &Context<Self>) -> Stateful<Div> {
        let global_move = cx.entity().downgrade();
        let global_release = global_move.clone();
        div()
            .id("stamp-panel-splitter")
            .relative()
            .w(px(5.0))
            .h_full()
            .flex_none()
            .bg(rgb(theme::BORDER))
            .cursor(gpui::CursorStyle::ResizeColumn)
            .hover(|s| s.bg(rgb(theme::ACCENT)))
            .child(
                canvas(
                    |_, _, _| {},
                    move |_, _, window, _| {
                        window.on_mouse_event(move |event: &gpui::MouseMoveEvent, phase, _, cx| {
                            if phase == gpui::DispatchPhase::Capture {
                                let _ = global_move.update(cx, |app, cx| {
                                    if app.stamp_slider_move(event, cx) {
                                        cx.stop_propagation();
                                    }
                                });
                            }
                        });
                        window.on_mouse_event(move |event: &gpui::MouseUpEvent, phase, _, cx| {
                            if phase == gpui::DispatchPhase::Capture && event.button == MouseButton::Left {
                                let _ = global_release.update(cx, |app, cx| {
                                    if app.stamp_slider_release(cx) {
                                        cx.stop_propagation();
                                    }
                                });
                            }
                        });
                    },
                )
                .absolute()
                .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|app, event: &gpui::MouseDownEvent, _, cx| {
                    app.stamp.splitter_drag = Some((f32::from(event.position.x), app.stamp.panel_width));
                    cx.stop_propagation();
                }),
            )
    }

    fn stamp_left_panel(&self, cx: &Context<Self>) -> Stateful<Div> {
        let has_doc = self.document.is_some();
        let mode = self.stamp.compare_mode;
        let has_vectors = self.document.as_ref().is_some_and(|d| d.display_vectors.is_some());
        let selected_region = self
            .stamp
            .selected_region
            .and_then(|id| self.stamp.regions.iter().find(|r| r.id == id));

        div()
            .id("stamp-left-panel")
            .w(px(214.0))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(theme::SURFACE))
            .child(group(
                "Сравнение",
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(self.stamp_btn(
                        "cmp-side",
                        "2 окна",
                        has_doc,
                        mode == StampCompareMode::SideBySide,
                        StampAction::CompareMode(StampCompareMode::SideBySide),
                        cx,
                    ))
                    .child(self.stamp_btn(
                        "cmp-toggle",
                        "1 окно",
                        has_doc,
                        mode == StampCompareMode::Toggle,
                        StampAction::CompareMode(StampCompareMode::Toggle),
                        cx,
                    ))
                    .child(self.stamp_btn(
                        "cmp-overlay",
                        "Наложение",
                        has_doc,
                        mode == StampCompareMode::Overlay,
                        StampAction::CompareMode(StampCompareMode::Overlay),
                        cx,
                    ))
                    .when(has_doc && mode == StampCompareMode::Toggle, |d| {
                        d.child(self.stamp_btn(
                            "cmp-flip",
                            if self.stamp.toggle_show_original { "Показан: Оригинал" } else { "Показан: Результат" },
                            true,
                            self.stamp.toggle_show_original,
                            StampAction::ToggleCompareOriginal,
                            cx,
                        ))
                    })
                    .when(has_doc && mode == StampCompareMode::Overlay, |d| {
                        d.child(self.stamp_btn(
                            "ov-toggle",
                            if self.stamp.overlay_enabled { "Наложение: вкл" } else { "Наложение: выкл" },
                            has_vectors,
                            self.stamp.overlay_enabled,
                            StampAction::ToggleOverlayEnabled,
                            cx,
                        ))
                        .child(segmented([
                            self.stamp_btn(
                                "ov-only-orig",
                                "Ориг.",
                                true,
                                self.stamp.overlay_only_original,
                                StampAction::ToggleOverlayOnlyOriginal,
                                cx,
                            ),
                            self.stamp_btn(
                                "ov-only-vec",
                                "Вектор",
                                has_vectors,
                                self.stamp.overlay_only_vector,
                                StampAction::ToggleOverlayOnlyVector,
                                cx,
                            ),
                        ]))
                        .child(div().flex().flex_wrap().items_center().gap_2().py_1().children(
                            OVERLAY_COLORS.into_iter().map(|(hex, name)| {
                                let selected = self.stamp.overlay_color == hex;
                                hint(
                                    div()
                                        .id(format!("ov-color-{hex:06x}"))
                                        .size(px(20.0))
                                        .rounded(px(4.0))
                                        .bg(rgb(hex))
                                        .border_2()
                                        .border_color(rgb(if selected { theme::TEXT } else { theme::BORDER }))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |app, _, window, cx| {
                                            app.stamp_action(StampAction::OverlayColor(hex), window, cx);
                                        })),
                                    name,
                                )
                            }),
                        ))
                        .child(self.stamp_slider("overlay_opacity", "Прозрачность", 0, 100, 5, cx))
                    }),
            ))
            .child(group(
                "Инструмент и масштаб",
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(segmented([
                        self.stamp_btn(
                            "tool-pan",
                            "Рука",
                            has_doc,
                            self.stamp.tool == StampTool::Pan,
                            StampAction::Tool(StampTool::Pan),
                            cx,
                        ),
                        self.stamp_btn(
                            "tool-region",
                            "Область",
                            has_doc,
                            self.stamp.tool == StampTool::SelectRegion,
                            StampAction::Tool(StampTool::SelectRegion),
                            cx,
                        ),
                    ]))
                    .child(segmented([
                        self.control("s-fit", "Вписать", has_doc, false, Action::Fit, cx),
                        self.control("s-one", "1:1", has_doc, false, Action::One, cx),
                    ]))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(self.control("s-zoom-out", "−", has_doc, false, Action::Zoom(-10), cx).w(px(32.0)))
                            .child(
                                div()
                                    .flex_1()
                                    .text_center()
                                    .font_family("Geist Mono")
                                    .text_size(px(12.0))
                                    .text_color(rgb(theme::MUTED))
                                    .child(if has_doc { format!("{:.0}%", self.view.zoom * 100.0) } else { "—".into() }),
                            )
                            .child(self.control("s-zoom-in", "+", has_doc, false, Action::Zoom(10), cx).w(px(32.0))),
                    )
                    .child(self.control("s-paths", "Показать контуры", has_vectors, self.show_paths, Action::Paths, cx))
                    .child(segmented([
                        self.stamp_btn(
                            "s-path-1px",
                            "1 пикс.",
                            has_vectors,
                            self.stamp.path_stroke_width <= 1.5,
                            StampAction::PathStrokeWidth(1.0),
                            cx,
                        ),
                        self.stamp_btn(
                            "s-path-2px",
                            "2 пикс.",
                            has_vectors,
                            self.stamp.path_stroke_width > 1.5,
                            StampAction::PathStrokeWidth(2.0),
                            cx,
                        ),
                    ])),
            ))
            .when(has_doc, |d| {
                d.child(group(
                    "Области (текст / лого)",
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(self.stamp_btn(
                            "region-base",
                            "Весь макет",
                            true,
                            self.stamp.selected_region.is_none(),
                            StampAction::SelectRegion(None),
                            cx,
                        ))
                        .children(self.stamp.regions.iter().map(|r| {
                            let id = r.id;
                            self.stamp_btn(
                                format!("region-tab-{id}"),
                                r.name.clone(),
                                true,
                                self.stamp.selected_region == Some(id),
                                StampAction::SelectRegion(Some(id)),
                                cx,
                            )
                        }))
                        .when_some(selected_region, |body, region| {
                            let id = region.id;
                            body.child(div().text_size(px(11.0)).text_color(rgb(theme::MUTED)).child(format!(
                                "{}×{} пикс.",
                                region.width, region.height
                            )))
                            .child(self.stamp_check(
                                "region-isolate",
                                "Подсветить область",
                                self.stamp.isolate_region_preview,
                                StampAction::ToggleIsolateRegion,
                                cx,
                            ))
                            .child(segmented([
                                self.stamp_btn("region-zoom", "Ближе", true, false, StampAction::ZoomToRegion(id), cx),
                                self.stamp_btn("region-del", "Удалить", true, false, StampAction::DeleteRegion(id), cx),
                            ]))
                        }),
                ))
            })
    }

    pub(super) fn stamp_workspace_panel(&self, cx: &Context<Self>) -> Stateful<Div> {
        let has_doc = self.document.is_some();
        let has_vectors = self.document.as_ref().is_some_and(|d| d.vectors.is_some());
        let active_opts = self.stamp.active_options();
        let selected_region = self
            .stamp
            .selected_region
            .and_then(|id| self.stamp.regions.iter().find(|r| r.id == id));

        div()
            .id("stamp-workspace-panel")
            .w(px(self.stamp.panel_width))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .overflow_y_scroll()
            .bg(rgb(theme::SURFACE))
            .when(!has_doc, |body| {
                body.child(div().text_size(px(15.0)).child("Настройки трассировки"))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(theme::MUTED))
                            .child("Откройте изображение (PNG, JPG, BMP, TIFF) или PDF — появятся настройки порога, инверсии, пятен и сглаживания углов."),
                    )
            })
            .when(has_doc, |body| {
                let doc = self.document.as_ref().unwrap();
                body.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(14.0)).child(if let Some(r) = selected_region {
                            r.name.clone()
                        } else {
                            "Параметры макета".into()
                        }))
                        .child(div().text_size(px(11.0)).text_color(rgb(theme::MUTED)).child(format!("{}×{}", doc.width, doc.height))),
                )
                .child(group(
                    "Трассировка (как в Inkscape)",
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(self.stamp_slider("threshold", "Порог яркости", 0, 255, 3, cx))
                        .child(self.stamp_check(
                            "stamp-invert",
                            "Обратить изображение",
                            active_opts.invert,
                            StampAction::ToggleOption("invert"),
                            cx,
                        ))
                        .child(self.stamp_check(
                            "stamp-subpixel",
                            "Точная граница (субпикс.)",
                            self.stamp.active_subpixel_snap(),
                            StampAction::ToggleOption("subpixel_snap"),
                            cx,
                        ))
                        .child(self.stamp_slider("min_pixels", "Пятна (мин. пикс.)", 0, 100, 1, cx))
                        .child(self.stamp_slider("alphamax", "Сглаживание углов", 0, 134, 5, cx))
                        .child(self.stamp_slider("smooth_max_step", "Шаг сглаживания (зубцы)", 0, 16, 1, cx))
                        .child(self.stamp_slider("opttolerance", "Оптимизация", 0, 100, 5, cx))
                        .child(self.stamp_slider("thickness", "Толщина линий (пикс.)", -16, 16, 1, cx)),
                ))
                .child(group(
                    "Правки",
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(segmented([
                            self.stamp_btn("stamp-undo", "↩ Отменить", self.stamp.can_undo(), false, StampAction::Undo, cx),
                            self.stamp_btn("stamp-redo", "↪ Повторить", self.stamp.can_redo(), false, StampAction::Redo, cx),
                        ]))
                        .child(segmented([
                            self.stamp_btn("stamp-reset", "Сбросить", true, false, StampAction::ResetSettings, cx),
                            self.stamp_btn("stamp-restore", "К оригиналу", true, false, StampAction::RestoreOriginal, cx),
                        ])),
                ))
                .child(group(
                    "Готовый макет",
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            primary_button("stamp-export-svg", "Сохранить SVG", !self.busy && has_vectors)
                                .when(!self.busy && has_vectors && self.dialog.is_none(), |d| {
                                    d.on_click(cx.listener(|app, _, window, cx| {
                                        app.stamp_action(StampAction::ExportSvg, window, cx);
                                    }))
                                }),
                        )
                        .child(self.stamp_btn(
                            "stamp-export-pdf",
                            "Сохранить PDF",
                            !self.busy && has_vectors,
                            false,
                            StampAction::ExportPdf,
                            cx,
                        ))
                        .child(self.stamp_btn(
                            "stamp-export-png",
                            "Сохранить PNG (прозр.)",
                            !self.busy,
                            false,
                            StampAction::ExportPng,
                            cx,
                        )),
                ))
            })
    }

    fn stamp_center_comparison(&self, cx: &Context<Self>) -> Div {
        let has_doc = self.document.is_some();
        let mode = self.stamp.compare_mode;
        let original = self.document.as_ref().and_then(|d| d.original_source.clone());
        let result_img = self
            .document
            .as_ref()
            .and_then(|d| d.vector_preview.clone())
            .or_else(|| self.source_image.clone());
        let scene = self.document.as_ref().and_then(|d| d.display_vectors.clone());
        let overlay_img = self.stamp.overlay_cache.as_ref().map(|(_, _, img)| img.clone());

        if !has_doc {
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .bg(rgb(theme::VIEWPORT))
                .flex()
                .items_center()
                .justify_center()
                .flex_col()
                .gap_3()
                .text_color(rgb(theme::MUTED))
                .child(gpui::svg().path("logo").size(px(56.0)).text_color(rgb(theme::ACCENT)))
                .child(div().text_size(px(16.0)).text_color(rgb(theme::TEXT)).child("StampVector — подготовка печатей, штампов и логотипов"))
                .child("Откройте изображение (PNG, JPG, BMP, TIFF) или PDF для быстрой векторизации")
                .child(self.control("stamp-empty-open", "Открыть файл или PDF", !self.busy, false, Action::Open, cx))
                .child(div().text_size(px(12.0)).child("Перетащите файл в окно или вставьте из буфера обмена (Ctrl+V)"));
        }

        if mode == StampCompareMode::SideBySide {
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .child(self.stamp_image_pane(
                    "stamp-pane-left",
                    Some("Оригинал"),
                    original,
                    None,
                    None,
                    false,
                    true,
                    cx,
                ))
                .child(div().w(px(2.0)).h_full().bg(rgb(theme::BORDER)))
                .child(self.stamp_image_pane(
                    "stamp-pane-right",
                    Some("Результат (вектор)"),
                    result_img,
                    None,
                    scene,
                    false,
                    false,
                    cx,
                ))
        } else if mode == StampCompareMode::Toggle {
            let show_orig = self.stamp.toggle_show_original || self.input.snapshot().held_bitmap;
            let label = if show_orig { "Оригинал" } else { "Результат (вектор)" };
            let img_opt = if show_orig { original } else { result_img };
            let vec_opt = if show_orig { None } else { scene };
            div().flex_1().min_w_0().h_full().flex().child(
                self.stamp_image_pane("stamp-pane-toggle", Some(label), img_opt, None, vec_opt, false, true, cx),
            )
        } else {
            let show_orig = !self.stamp.overlay_only_vector;
            let show_vec = self.stamp.overlay_enabled && !self.stamp.overlay_only_original;
            let img_opt = if show_orig { original } else { None };
            let ov_opt = if show_vec { overlay_img } else { None };
            let vec_opt = if show_vec { scene } else { None };
            div().flex_1().min_w_0().h_full().flex().child(
                self.stamp_image_pane("stamp-pane-overlay", Some("Наложение"), img_opt, ov_opt, vec_opt, true, true, cx),
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stamp_image_pane(
        &self,
        id: &'static str,
        title: Option<&'static str>,
        raster: Option<Arc<RenderImage>>,
        overlay_raster: Option<Arc<RenderImage>>,
        vectors: Option<Arc<Scene>>,
        overlay_mode: bool,
        primary_pane: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let view = self.view.clone();
        let paint_view = view.clone();
        let paths = self.show_paths;
        let path_stroke_width = self.stamp.path_stroke_width;
        let overlay_color = self.stamp.overlay_color;
        let overlay_opacity = self.stamp.overlay_opacity;
        let has_overlay_raster = overlay_raster.is_some();
        // Draw vector paths on CPU ONLY when user explicitly turns on "Показать контуры",
        // or when raster overlay texture is absent; otherwise use fast 60fps GPU image quads.
        let paint_paths_needed = vectors.is_some() && (paths || (overlay_mode && !has_overlay_raster));
        let measure = cx.entity().downgrade();

        let paint = canvas(
            move |bounds, _, cx| {
                if primary_pane {
                    let _ = measure.update(cx, |app, cx| {
                        if app.stamp.pane_bounds != bounds {
                            app.stamp.pane_bounds = bounds;
                            app.viewport = bounds;
                            let area = Size::new(
                                f32::from(bounds.size.width) as f64,
                                f32::from(bounds.size.height) as f64,
                            );
                            let first = app.view.area.width == 0.0;
                            app.view = app.view.resized(area);
                            if first {
                                app.fit();
                            }
                            cx.notify();
                        }
                    });
                }
            },
            move |bounds, _, window, _| {
                if paint_paths_needed {
                    if let Some(scene) = vectors {
                        if overlay_mode && !has_overlay_raster {
                            scene.paint_overlay(bounds, &paint_view, overlay_color, overlay_opacity, paths, path_stroke_width, window);
                        } else if paths {
                            scene.paint_with_width(bounds, &paint_view, true, false, path_stroke_width, window);
                        }
                    }
                }
            },
        )
        .absolute()
        .size_full();

        let region_boxes = self.stamp_region_overlays(&view);
        let paper_w = (view.image.width * view.zoom) as f32;
        let paper_h = (view.image.height * view.zoom) as f32;
        let paper_x = view.origin.x as f32;
        let paper_y = view.origin.y as f32;

        div()
            .id(id)
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .bg(rgb(theme::VIEWPORT))
            .cursor(if self.stamp.tool == StampTool::SelectRegion {
                gpui::CursorStyle::Crosshair
            } else {
                gpui::CursorStyle::OpenHand
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|app, event: &gpui::MouseDownEvent, window, cx| {
                    app.focus.focus(window, cx);
                    app.stamp_pane_pointer("press", event.position, 1, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|app, event: &gpui::MouseDownEvent, _, cx| {
                    app.stamp_pane_pointer("press", event.position, 2, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|app, event: &gpui::MouseDownEvent, _, cx| {
                    app.stamp_pane_pointer("press", event.position, 4, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|app, event: &gpui::MouseUpEvent, _, cx| {
                    app.stamp_pane_pointer("release", event.position, 1, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|app, event: &gpui::MouseUpEvent, _, cx| {
                    if app.pointer_buttons & 1 != 0 {
                        app.stamp_pane_pointer("release", event.position, 1, cx);
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|app, event: &gpui::MouseUpEvent, _, cx| {
                    app.stamp_pane_pointer("release", event.position, 2, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|app, event: &gpui::MouseUpEvent, _, cx| {
                    app.stamp_pane_pointer("release", event.position, 4, cx);
                }),
            )
            .on_mouse_move(cx.listener(|app, event: &gpui::MouseMoveEvent, _, cx| {
                app.stamp_pane_move(event, cx);
            }))
            .on_scroll(cx.listener(|app, event: &gpui::ScrollEvent, _, cx| {
                if app.document.is_none() {
                    return;
                }
                let angle = zoom::wheel_angle(&event.delta);
                let origin_x = if app.stamp.compare_mode == StampCompareMode::SideBySide
                    && f32::from(event.position.x) > f32::from(app.stamp.pane_bounds.origin.x + app.stamp.pane_bounds.size.width)
                {
                    app.stamp.pane_bounds.origin.x + app.stamp.pane_bounds.size.width + px(2.0)
                } else {
                    app.stamp.pane_bounds.origin.x
                };
                let anchor = Point::new(
                    f32::from(event.position.x - origin_x) as f64 - app.view.area.width / 2.0,
                    f32::from(event.position.y - app.stamp.pane_bounds.origin.y) as f64 - app.view.area.height / 2.0,
                );
                app.view = zoom::wheel(&app.view, angle, anchor);
                cx.notify();
            }))
            // White paper backing behind the stamp/logo so black impressions & transparency read clearly.
            .when(paper_w > 0.0 && paper_h > 0.0, |d| {
                d.child(
                    div()
                        .absolute()
                        .left(px(paper_x))
                        .top(px(paper_y))
                        .w(px(paper_w))
                        .h(px(paper_h))
                        .bg(rgb(theme::PAPER))
                        .border_1()
                        .border_color(rgb(theme::PAPER_BORDER)),
                )
            })
            .children(raster.map(|image| {
                img(image)
                    .absolute()
                    .left(px(paper_x))
                    .top(px(paper_y))
                    .w(px(paper_w))
                    .h(px(paper_h))
            }))
            .children(overlay_raster.map(|image| {
                img(image)
                    .absolute()
                    .left(px(paper_x))
                    .top(px(paper_y))
                    .w(px(paper_w))
                    .h(px(paper_h))
                    .opacity(overlay_opacity)
            }))
            .child(paint)
            .children(region_boxes)
            .when_some(title, |d, label| {
                d.child(
                    div()
                        .absolute()
                        .top(px(8.0))
                        .left(px(8.0))
                        .px_2()
                        .py(px(3.0))
                        .rounded(px(4.0))
                        .bg(rgba(0x14161bdd))
                        .border_1()
                        .border_color(rgb(theme::BORDER))
                        .text_size(px(11.0))
                        .text_color(rgb(theme::TEXT))
                        .child(label),
                )
            })
    }

    fn stamp_region_overlays(&self, view: &ViewerView) -> Vec<Div> {
        let mut out = Vec::new();
        if self.stamp.isolate_region_preview {
            if let Some(region) = self
                .stamp
                .selected_region
                .and_then(|id| self.stamp.regions.iter().find(|r| r.id == id))
            {
                let rx0 = (view.origin.x + region.x as f64 * view.zoom) as f32;
                let ry0 = (view.origin.y + region.y as f64 * view.zoom) as f32;
                let rw = (region.width as f64 * view.zoom) as f32;
                let rh = (region.height as f64 * view.zoom) as f32;
                let shade = 0x00000066u32;
                out.push(div().absolute().left_0().right_0().top_0().h(px(ry0.max(0.0))).bg(rgba(shade)));
                out.push(div().absolute().left_0().right_0().top(px(ry0 + rh)).bottom_0().bg(rgba(shade)));
                out.push(div().absolute().left_0().top(px(ry0)).w(px(rx0.max(0.0))).h(px(rh.max(0.0))).bg(rgba(shade)));
                out.push(div().absolute().left(px(rx0 + rw)).right_0().top(px(ry0)).h(px(rh.max(0.0))).bg(rgba(shade)));
            }
        }
        for region in &self.stamp.regions {
            let selected = self.stamp.selected_region == Some(region.id);
            let x = (view.origin.x + region.x as f64 * view.zoom) as f32;
            let y = (view.origin.y + region.y as f64 * view.zoom) as f32;
            let w = (region.width as f64 * view.zoom) as f32;
            let h = (region.height as f64 * view.zoom) as f32;
            out.push(
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(w.max(2.0)))
                    .h(px(h.max(2.0)))
                    .border_2()
                    .border_color(rgb(if selected { theme::ACCENT } else { 0x64748b }))
                    .child(
                        div()
                            .absolute()
                            .top(px(-18.0))
                            .left_0()
                            .px_1()
                            .rounded(px(3.0))
                            .bg(rgb(if selected { theme::ACCENT } else { 0x475569 }))
                            .text_size(px(10.0))
                            .text_color(rgb(0xffffff))
                            .child(region.name.clone()),
                    ),
            );
        }
        if let Some((a, b)) = self.stamp.region_drag {
            let x0 = a.x.min(b.x);
            let y0 = a.y.min(b.y);
            let x1 = a.x.max(b.x);
            let y1 = a.y.max(b.y);
            out.push(
                div()
                    .absolute()
                    .left(px((view.origin.x + x0 * view.zoom) as f32))
                    .top(px((view.origin.y + y0 * view.zoom) as f32))
                    .w(px(((x1 - x0) * view.zoom).max(2.0) as f32))
                    .h(px(((y1 - y0) * view.zoom).max(2.0) as f32))
                    .border_2()
                    .border_color(rgb(0xef4444))
                    .bg(rgba(0xef444422)),
            );
        }
        out
    }

    fn pane_local_point(&self, position: gpui::Point<gpui::Pixels>) -> Point {
        let mut origin_x = self.stamp.pane_bounds.origin.x;
        if self.stamp.compare_mode == StampCompareMode::SideBySide {
            let right_start = origin_x + self.stamp.pane_bounds.size.width + px(2.0);
            if f32::from(position.x) >= f32::from(right_start) {
                origin_x = right_start;
            }
        }
        Point::new(
            f32::from(position.x - origin_x) as f64,
            f32::from(position.y - self.stamp.pane_bounds.origin.y) as f64,
        )
    }

    fn stamp_pane_move(&mut self, event: &gpui::MouseMoveEvent, cx: &mut Context<Self>) {
        match event.pressed_button {
            Some(MouseButton::Left) => self.pointer_buttons |= 1,
            Some(MouseButton::Right) => self.pointer_buttons |= 2,
            Some(MouseButton::Middle) => self.pointer_buttons |= 4,
            None => {
                self.pointer_buttons = 0;
                self.dragging = None;
                self.stamp.region_drag = None;
            }
            _ => {}
        }
        if self.pointer_buttons != 0 {
            self.stamp_pane_pointer("move", event.position, 0, cx);
        }
    }

    fn stamp_pane_pointer(
        &mut self,
        phase: &'static str,
        position: gpui::Point<gpui::Pixels>,
        button: u32,
        cx: &mut Context<Self>,
    ) {
        if self.document.is_none() || self.dialog.is_some() {
            return;
        }
        let local = self.pane_local_point(position);
        if phase == "press" {
            self.pointer_buttons |= button;
        } else if phase == "release" {
            self.pointer_buttons &= !button;
        }

        let panning = self.stamp.tool == StampTool::Pan || (self.pointer_buttons & 6) != 0;
        if panning {
            if phase == "press" {
                self.dragging = Some(local);
            } else if phase == "release" {
                self.dragging = None;
            } else if let Some(prev) = self.dragging {
                self.view = self.view.pan(Point::new(local.x - prev.x, local.y - prev.y));
                self.dragging = Some(local);
            }
            cx.notify();
            return;
        }

        let doc_w = self.document.as_ref().map_or(0, |d| d.width) as f64;
        let doc_h = self.document.as_ref().map_or(0, |d| d.height) as f64;
        let img_pt = self.view.image_point(local);
        let clamped = Point::new(img_pt.x.clamp(0.0, doc_w), img_pt.y.clamp(0.0, doc_h));

        if phase == "press" && button == 1 {
            self.stamp.region_drag = Some((clamped, clamped));
        } else if phase == "move" {
            if let Some((start, _)) = self.stamp.region_drag {
                self.stamp.region_drag = Some((start, clamped));
            }
        } else if phase == "release" {
            if let Some((start, _)) = self.stamp.region_drag.take() {
                let x0 = start.x.min(clamped.x).floor() as usize;
                let y0 = start.y.min(clamped.y).floor() as usize;
                let x1 = start.x.max(clamped.x).ceil() as usize;
                let y1 = start.y.max(clamped.y).ceil() as usize;
                let w = x1.saturating_sub(x0);
                let h = y1.saturating_sub(y0);
                if w >= 4 && h >= 4 {
                    let id = self.stamp.next_region_id;
                    self.stamp.next_region_id += 1;
                    let region = StampRegion {
                        id,
                        name: format!("Область {id}"),
                        x: x0,
                        y: y0,
                        width: w,
                        height: h,
                        options: self.stamp.options,
                        alphamax: None,
                        opttolerance: None,
                        smooth_max_step: None,
                        subpixel_snap: None,
                        smoothness: None,
                        curve_complexity: None,
                        detect_corners: None,
                        ..StampRegion::default()
                    };
                    self.stamp.regions.push(region);
                    self.stamp.selected_region = Some(id);
                    self.stamp.push_history();
                    self.run_stamp_recompute(cx);
                } else {
                    let px_x = clamped.x as usize;
                    let px_y = clamped.y as usize;
                    let hit = self
                        .stamp
                        .regions
                        .iter()
                        .rev()
                        .find(|r| px_x >= r.x && px_x < r.x + r.width && px_y >= r.y && px_y < r.y + r.height)
                        .map(|r| r.id);
                    self.stamp.selected_region = hit;
                }
            }
        }
        cx.notify();
    }

    pub(super) fn pdf_import_modal(&self, pdf: &PdfImportDialog, cx: &Context<Self>) -> Div {
        let total = pdf.info.page_count;
        let page_size = pdf
            .info
            .page_sizes_pt
            .get(pdf.page_1based.saturating_sub(1))
            .copied()
            .unwrap_or((595.0, 842.0));
        let (px_w, px_h) = openvector::pdf_input::pdf_render_dimensions(page_size.0, page_size.1, pdf.dpi);

        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x00000099))
            .occlude()
            .child(
                div()
                    .id("pdf-import-dialog")
                    .role(gpui::Role::Dialog)
                    .aria_label("Импорт PDF")
                    .track_focus(&self.dialog_focus)
                    .tab_index(0)
                    .tab_stop(false)
                    .occlude()
                    .w(px(440.0))
                    .p_4()
                    .rounded(px(theme::DIALOG_RADIUS))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .bg(rgb(theme::RAISED))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(div().text_size(px(18.0)).child("Импорт страницы PDF"))
                    .child(div().text_size(px(12.0)).text_color(rgb(theme::MUTED)).child(
                        pdf.path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                    ))
                    .child(row(
                        "Страница PDF",
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(self.stamp_btn(
                                "pdf-prev",
                                "−",
                                pdf.page_1based > 1,
                                false,
                                StampAction::PdfPageDelta(-1),
                                cx,
                            ))
                            .child(
                                div()
                                    .min_w(px(72.0))
                                    .text_center()
                                    .font_family("Geist Mono")
                                    .child(format!("{} / {}", pdf.page_1based, total)),
                            )
                            .child(self.stamp_btn(
                                "pdf-next",
                                "+",
                                pdf.page_1based < total,
                                false,
                                StampAction::PdfPageDelta(1),
                                cx,
                            )),
                    ))
                    .child(group(
                        "Разрешение растеризации",
                        segmented([
                            self.stamp_btn("pdf-150", "150 DPI", true, pdf.dpi == 150, StampAction::PdfDpi(150), cx),
                            self.stamp_btn("pdf-300", "300 DPI", true, pdf.dpi == 300, StampAction::PdfDpi(300), cx),
                            self.stamp_btn("pdf-600", "600 DPI", true, pdf.dpi == 600, StampAction::PdfDpi(600), cx),
                            self.stamp_btn("pdf-1200", "1200 DPI", true, pdf.dpi == 1200, StampAction::PdfDpi(1200), cx),
                        ]),
                    ))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(theme::MUTED))
                            .child(format!(
                                "Итоговый растр: {px_w} × {px_h} пикс. Любой PDF (пиксельный или векторный с незамкнутыми кривыми) объединяется в единый замкнутый контур SVG; для тонкого вектора выберите 600–1200 DPI."
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(self.control("pdf-cancel", "Отмена", true, false, Action::Dismiss, cx))
                            .child(
                                primary_button("pdf-confirm", "Открыть страницу", true).on_click(cx.listener(
                                    |app, _, window, cx| {
                                        app.stamp_action(StampAction::PdfConfirm, window, cx);
                                    },
                                )),
                            ),
                    ),
            )
    }
}
