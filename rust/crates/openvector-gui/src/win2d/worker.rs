use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::Instant,
};
use openvector::{
    contour_fitting::FittedGeometry,
    image_input::decode_image,
    pdf_input::{inspect_pdf, is_pdf, rasterize_pdf_page, resolve_pdf_page_size_pt, PdfInfo},
    pdf_vector::import_pdf_vector_page,
    pixel_input::{physical_size_pt_from_pixels, resolve_image_physical_size_pt, DEFAULT_RASTER_DPI},
    stamp_trace::{
        luminance_composited_on_white, prepare_mask_from_luma_with_regions,
        render_stamp_vector_bgra, trace_luma_with_regions, StampRegion, StampTraceOptions,
        StampVectorOptions,
    },
};
use super::ffi::{PostMessageW, HWND, WM_APP};

pub const WM_APP_WORKER: u32 = WM_APP + 1;

const MAX_DRAG_PROXY_DIM: usize = 1280;
const MAX_DISPLAY_DIM: usize = 2048;

#[derive(Clone)]
pub struct LoadedImage {
    pub path: PathBuf,
    pub display_name: String,
    pub width: usize,
    pub height: usize,
    /// Physical output dimensions in PDF points (`1 pt = 1/72 in`).
    pub page_size_pt: (f64, f64),
    pub display_w: usize,
    pub display_h: usize,
    pub display_bgra: Arc<Vec<u8>>,
    pub full_luma: Arc<Vec<u8>>,
    pub proxy_w: usize,
    pub proxy_h: usize,
    pub proxy_luma: Arc<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct ReleaseInfo {
    pub tag: String,
    pub html_url: String,
    pub setup_url: Option<String>,
    pub setup_name: Option<String>,
}

pub enum WorkerCommand {
    LoadFile {
        path: PathBuf,
        options: StampTraceOptions,
        vector_options: StampVectorOptions,
    },
    LoadPdfPage {
        path: PathBuf,
        bytes: Arc<Vec<u8>>,
        page_1based: usize,
        dpi: u32,
        options: StampTraceOptions,
        vector_options: StampVectorOptions,
    },
    LoadPdfVectorPage {
        path: PathBuf,
        bytes: Arc<Vec<u8>>,
        page_1based: usize,
    },
    RenderPdfPreview {
        req_id: u64,
        bytes: Arc<Vec<u8>>,
        page_1based: usize,
    },
    SetSource {
        image: LoadedImage,
    },
    LoadEncodedBytes {
        title: String,
        bytes: Vec<u8>,
        options: StampTraceOptions,
        vector_options: StampVectorOptions,
    },
    LoadRawBgra {
        title: String,
        width: usize,
        height: usize,
        bgra: Vec<u8>,
        options: StampTraceOptions,
        vector_options: StampVectorOptions,
    },
    Trace {
        gen_id: u64,
        options: StampTraceOptions,
        vector_options: StampVectorOptions,
        regions: Vec<StampRegion>,
        trace_vectors: bool,
    },
    CheckUpdates,
    DownloadUpdateInstaller {
        url: String,
        file_name: String,
    },
    Shutdown,
}

pub enum WorkerEvent {
    PdfInspected {
        path: PathBuf,
        bytes: Arc<Vec<u8>>,
        info: PdfInfo,
    },
    PdfPreviewReady {
        req_id: u64,
        page_1based: usize,
        width: usize,
        height: usize,
        bgra: Arc<Vec<u8>>,
    },
    PdfVectorLoaded {
        image: LoadedImage,
        geometry: Arc<FittedGeometry>,
        result_w: usize,
        result_h: usize,
        result_bgra: Arc<Vec<u8>>,
        mask: Arc<Vec<u8>>,
        elapsed_ms: u64,
        contours: usize,
        stitched_joins: usize,
    },
    Loaded {
        image: LoadedImage,
    },
    Traced {
        gen_id: u64,
        result_w: usize,
        result_h: usize,
        result_bgra: Arc<Vec<u8>>,
        mask: Arc<Vec<u8>>,
        geometry: Option<Arc<FittedGeometry>>,
        elapsed_ms: u64,
        contours: usize,
    },
    UpdateChecked(Result<Option<ReleaseInfo>, String>),
    UpdateInstallerReady(Result<PathBuf, String>),
    Error(String),
}

struct QueueState {
    commands: VecDeque<WorkerCommand>,
    events: VecDeque<WorkerEvent>,
}

pub struct StampWorker {
    hwnd: HWND,
    latest_trace_gen: Arc<AtomicU64>,
    shared: Arc<(Mutex<QueueState>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
}

impl StampWorker {
    pub fn start(hwnd: HWND) -> Self {
        let latest_trace_gen = Arc::new(AtomicU64::new(0));
        let shared = Arc::new((
            Mutex::new(QueueState {
                commands: VecDeque::new(),
                events: VecDeque::new(),
            }),
            Condvar::new(),
        ));
        let gen_ref = latest_trace_gen.clone();
        let shared_ref = shared.clone();
        let handle = thread::spawn(move || worker_loop(hwnd, gen_ref, shared_ref));
        Self {
            hwnd,
            latest_trace_gen,
            shared,
            handle: Some(handle),
        }
    }

    pub fn submit_load(&self, cmd: WorkerCommand) {
        let (lock, cv) = &*self.shared;
        let mut guard = lock.lock().unwrap();
        guard.commands.retain(|c| !matches!(c, WorkerCommand::Trace { .. }));
        guard.commands.push_back(cmd);
        cv.notify_one();
    }

    pub fn submit_trace(
        &self,
        options: StampTraceOptions,
        vector_options: StampVectorOptions,
        regions: Vec<StampRegion>,
        trace_vectors: bool,
    ) -> u64 {
        let gen_id = self.latest_trace_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let (lock, cv) = &*self.shared;
        let mut guard = lock.lock().unwrap();
        guard.commands.retain(|c| !matches!(c, WorkerCommand::Trace { .. }));
        guard.commands.push_back(WorkerCommand::Trace {
            gen_id,
            options,
            vector_options,
            regions,
            trace_vectors,
        });
        cv.notify_one();
        gen_id
    }

    pub fn drain_events(&self) -> Vec<WorkerEvent> {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().unwrap();
        guard.events.drain(..).collect()
    }
}

impl Drop for StampWorker {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            let mut guard = lock.lock().unwrap();
            guard.commands.clear();
            guard.commands.push_back(WorkerCommand::Shutdown);
            cv.notify_one();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn push_event(hwnd: HWND, shared: &(Mutex<QueueState>, Condvar), event: WorkerEvent) {
    let (lock, _) = shared;
    {
        let mut guard = lock.lock().unwrap();
        guard.events.push_back(event);
    }
    unsafe {
        PostMessageW(hwnd, WM_APP_WORKER, 0, 0);
    }
}

fn flatten_on_white(bgra: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bgra.len());
    for p in bgra.chunks_exact(4) {
        let a = p[3] as u32;
        if a == 255 {
            out.extend_from_slice(&[p[0], p[1], p[2], 255]);
        } else if a == 0 {
            out.extend_from_slice(&[255, 255, 255, 255]);
        } else {
            let inv = 255 - a;
            let b = ((p[0] as u32 * a + 255 * inv + 127) / 255) as u8;
            let g = ((p[1] as u32 * a + 255 * inv + 127) / 255) as u8;
            let r = ((p[2] as u32 * a + 255 * inv + 127) / 255) as u8;
            out.extend_from_slice(&[b, g, r, 255]);
        }
    }
    out
}

fn downsample_bgra(src: &[u8], sw: usize, sh: usize, max_dim: usize) -> (usize, usize, Vec<u8>) {
    let long = sw.max(sh);
    if long <= max_dim {
        return (sw, sh, src.to_vec());
    }
    let scale = max_dim as f64 / long as f64;
    let dw = ((sw as f64 * scale).round() as usize).max(1);
    let dh = ((sh as f64 * scale).round() as usize).max(1);
    let mut out = vec![255u8; dw * dh * 4];
    for y in 0..dh {
        let sy0 = y * sh / dh;
        let sy1 = ((y + 1) * sh / dh).max(sy0 + 1).min(sh);
        for x in 0..dw {
            let sx0 = x * sw / dw;
            let sx1 = ((x + 1) * sw / dw).max(sx0 + 1).min(sw);
            let mut sb = 0u32;
            let mut sg = 0u32;
            let mut sr = 0u32;
            let mut cnt = 0u32;
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let i = (sy * sw + sx) * 4;
                    sb += src[i] as u32;
                    sg += src[i + 1] as u32;
                    sr += src[i + 2] as u32;
                    cnt += 1;
                }
            }
            let di = (y * dw + x) * 4;
            out[di] = (sb / cnt) as u8;
            out[di + 1] = (sg / cnt) as u8;
            out[di + 2] = (sr / cnt) as u8;
            out[di + 3] = 255;
        }
    }
    (dw, dh, out)
}

fn downsample_luma(src: &[u8], sw: usize, sh: usize, max_dim: usize) -> (usize, usize, Vec<u8>) {
    let long = sw.max(sh);
    if long <= max_dim {
        return (sw, sh, src.to_vec());
    }
    let scale = max_dim as f64 / long as f64;
    let dw = ((sw as f64 * scale).round() as usize).max(1);
    let dh = ((sh as f64 * scale).round() as usize).max(1);
    let mut out = vec![255u8; dw * dh];
    for y in 0..dh {
        let sy0 = y * sh / dh;
        let sy1 = ((y + 1) * sh / dh).max(sy0 + 1).min(sh);
        for x in 0..dw {
            let sx0 = x * sw / dw;
            let sx1 = ((x + 1) * sw / dw).max(sx0 + 1).min(sw);
            let mut sum = 0u32;
            let mut cnt = 0u32;
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    sum += src[sy * sw + sx] as u32;
                    cnt += 1;
                }
            }
            out[y * dw + x] = (sum / cnt) as u8;
        }
    }
    (dw, dh, out)
}

fn build_loaded_image(
    path: PathBuf,
    display_name: String,
    width: usize,
    height: usize,
    page_size_pt: (f64, f64),
    raw_bgra: &[u8],
) -> LoadedImage {
    let white_bgra = flatten_on_white(raw_bgra);
    let full_luma = Arc::new(luminance_composited_on_white(raw_bgra));
    let (display_w, display_h, display_vec) = downsample_bgra(&white_bgra, width, height, MAX_DISPLAY_DIM);
    let (proxy_w, proxy_h, proxy_luma) = if width.max(height) <= MAX_DRAG_PROXY_DIM {
        (width, height, full_luma.clone())
    } else {
        let (pw, ph, pl) = downsample_luma(&full_luma, width, height, MAX_DRAG_PROXY_DIM);
        (pw, ph, Arc::new(pl))
    };
    LoadedImage {
        path,
        display_name,
        width,
        height,
        page_size_pt,
        display_w,
        display_h,
        display_bgra: Arc::new(display_vec),
        full_luma,
        proxy_w,
        proxy_h,
        proxy_luma,
    }
}

fn scale_regions_for_proxy(regions: &[StampRegion], full_w: usize, full_h: usize, proxy_w: usize, proxy_h: usize) -> Vec<StampRegion> {
    if full_w == proxy_w && full_h == proxy_h {
        return regions.to_vec();
    }
    let sx = proxy_w as f64 / full_w.max(1) as f64;
    let sy = proxy_h as f64 / full_h.max(1) as f64;
    regions
        .iter()
        .map(|r| {
            let mut scaled = r.clone();
            scaled.x = ((r.x as f64 * sx).floor() as usize).min(proxy_w.saturating_sub(1));
            scaled.y = ((r.y as f64 * sy).floor() as usize).min(proxy_h.saturating_sub(1));
            scaled.width = ((r.width as f64 * sx).ceil() as usize).max(1);
            scaled.height = ((r.height as f64 * sy).ceil() as usize).max(1);
            if !r.polygon.is_empty() {
                scaled.polygon = r.polygon.iter().map(|&[px, py]| [px * sx, py * sy]).collect();
            }
            if let Some([px, py]) = r.pivot {
                scaled.pivot = Some([px * sx, py * sy]);
            }
            if r.options.thickness_pixels != 0 {
                let thk = (r.options.thickness_pixels as f64 * sx).round() as i32;
                scaled.options.thickness_pixels = thk.clamp(-32, 32);
            }
            if r.options.uniform_stroke_width > 0 {
                let usw = (r.options.uniform_stroke_width as f64 * sx).round() as i32;
                scaled.options.uniform_stroke_width = usw.clamp(1, 32);
            }
            scaled
        })
        .collect()
}

fn run_trace(
    source: &LoadedImage,
    gen_id: u64,
    latest_gen: &AtomicU64,
    options: StampTraceOptions,
    vector_options: StampVectorOptions,
    regions: &[StampRegion],
    trace_vectors: bool,
) -> Result<Option<WorkerEvent>, String> {
    let t0 = Instant::now();
    if !trace_vectors {
        let mut proxy_opts = options;
        let sx = source.proxy_w as f64 / source.width.max(1) as f64;
        if options.thickness_pixels != 0 && source.proxy_w != source.width {
            let t = (options.thickness_pixels as f64 * sx).round() as i32;
            proxy_opts.thickness_pixels = if t == 0 { options.thickness_pixels.signum() } else { t.clamp(-32, 32) };
        }
        if options.uniform_stroke_width > 0 && source.proxy_w != source.width {
            let u = (options.uniform_stroke_width as f64 * sx).round() as i32;
            proxy_opts.uniform_stroke_width = u.clamp(1, 32);
        }
        let proxy_regions = scale_regions_for_proxy(regions, source.width, source.height, source.proxy_w, source.proxy_h);
        let black = prepare_mask_from_luma_with_regions(
            source.proxy_w,
            source.proxy_h,
            &source.proxy_luma,
            proxy_opts,
            &proxy_regions,
        )?;
        if latest_gen.load(Ordering::Acquire) != gen_id {
            return Ok(None);
        }
        let n = source.proxy_w * source.proxy_h;
        let mut result_bgra = Vec::with_capacity(n * 4);
        let mut mask = Vec::with_capacity(n);
        for &is_ink in &black {
            if is_ink {
                result_bgra.extend_from_slice(&[0, 0, 0, 255]);
                mask.push(255);
            } else {
                result_bgra.extend_from_slice(&[255, 255, 255, 255]);
                mask.push(0);
            }
        }
        return Ok(Some(WorkerEvent::Traced {
            gen_id,
            result_w: source.proxy_w,
            result_h: source.proxy_h,
            result_bgra: Arc::new(result_bgra),
            mask: Arc::new(mask),
            geometry: None,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            contours: 0,
        }));
    }

    let (_, geometry) = trace_luma_with_regions(
        source.width,
        source.height,
        &source.full_luma,
        options,
        vector_options,
        regions,
    )?;
    if latest_gen.load(Ordering::Acquire) != gen_id {
        return Ok(None);
    }

    let long = source.width.max(source.height);
    let preview_scale = if long > MAX_DISPLAY_DIM {
        MAX_DISPLAY_DIM as f64 / long as f64
    } else {
        1.0
    };
    let (pw, ph, trans_bgra) =
        render_stamp_vector_bgra(source.width, source.height, &geometry, preview_scale, true)?;
    if latest_gen.load(Ordering::Acquire) != gen_id {
        return Ok(None);
    }

    let mut opaque_bgra = Vec::with_capacity(pw * ph * 4);
    let mut mask = Vec::with_capacity(pw * ph);
    for p in trans_bgra.chunks_exact(4) {
        let a = p[3];
        mask.push(a);
        let v = 255 - a;
        opaque_bgra.extend_from_slice(&[v, v, v, 255]);
    }
    let contours = geometry
        .regions
        .iter()
        .filter(|r| r.bgra[0] < 128 && r.bgra[1] < 128 && r.bgra[2] < 128)
        .count();
    Ok(Some(WorkerEvent::Traced {
        gen_id,
        result_w: pw,
        result_h: ph,
        result_bgra: Arc::new(opaque_bgra),
        mask: Arc::new(mask),
        geometry: Some(Arc::new(geometry)),
        elapsed_ms: t0.elapsed().as_millis() as u64,
        contours,
    }))
}

/// Blend a monochrome ink coverage mask `(0..=255)` onto white paper with `[r, g, b]`.
pub fn tint_mask_on_white(mask: &[u8], rgb: [u8; 3]) -> Vec<u8> {
    let mut bgra = Vec::with_capacity(mask.len() * 4);
    for &a in mask {
        let cov = a as u32;
        let inv = 255 - cov;
        let b = ((255 * inv + rgb[2] as u32 * cov + 127) / 255) as u8;
        let g = ((255 * inv + rgb[1] as u32 * cov + 127) / 255) as u8;
        let r = ((255 * inv + rgb[0] as u32 * cov + 127) / 255) as u8;
        bgra.extend_from_slice(&[b, g, r, 255]);
    }
    bgra
}

fn worker_loop(hwnd: HWND, latest_gen: Arc<AtomicU64>, shared: Arc<(Mutex<QueueState>, Condvar)>) {
    let mut source: Option<LoadedImage> = None;
    loop {
        let cmd = {
            let (lock, cv) = &*shared;
            let mut guard = lock.lock().unwrap();
            while guard.commands.is_empty() {
                guard = cv.wait(guard).unwrap();
            }
            guard.commands.pop_front().unwrap()
        };

        match cmd {
            WorkerCommand::Shutdown => break,
            WorkerCommand::LoadFile { path, options, vector_options } => {
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        if is_pdf(&bytes) {
                            match inspect_pdf(&bytes) {
                                Ok(info) => push_event(
                                    hwnd,
                                    &shared,
                                    WorkerEvent::PdfInspected { path, bytes: Arc::new(bytes), info },
                                ),
                                Err(err) => push_event(hwnd, &shared, WorkerEvent::Error(err)),
                            }
                        } else {
                            let name = path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| "image".into());
                            handle_decoded_bytes(
                                hwnd,
                                &shared,
                                &latest_gen,
                                &mut source,
                                path,
                                name,
                                &bytes,
                                options,
                                vector_options,
                            );
                        }
                    }
                    Err(err) => push_event(
                        hwnd,
                        &shared,
                        WorkerEvent::Error(format!("Не удалось открыть файл: {err}")),
                    ),
                }
            }
            WorkerCommand::LoadPdfPage {
                path,
                bytes,
                page_1based,
                dpi,
                options,
                vector_options,
            } => match rasterize_pdf_page(&bytes, page_1based.saturating_sub(1), dpi) {
                Ok(decoded) => {
                    let base = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "document.pdf".into());
                    let title = format!("{base} (стр. {page_1based})");
                    let page_size_pt = resolve_pdf_page_size_pt(
                        &bytes,
                        page_1based.saturating_sub(1),
                        (decoded.width, decoded.height),
                        dpi,
                    );
                    let loaded = build_loaded_image(path, title, decoded.width, decoded.height, page_size_pt, &decoded.bgra);
                    emit_loaded_and_trace(
                        hwnd,
                        &shared,
                        &latest_gen,
                        &mut source,
                        loaded,
                        options,
                        vector_options,
                    );
                }
                Err(err) => push_event(hwnd, &shared, WorkerEvent::Error(err)),
            },
            WorkerCommand::LoadPdfVectorPage { path, bytes, page_1based } => {
                let t0 = Instant::now();
                match import_pdf_vector_page(&bytes, page_1based.saturating_sub(1)) {
                    Ok(imported) => {
                        let base = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "document.pdf".into());
                        let title = format!("{base} (стр. {page_1based})");
                        let loaded = build_loaded_image(
                            path,
                            title,
                            imported.width,
                            imported.height,
                            (imported.page_width_pt, imported.page_height_pt),
                            &imported.binary.bgra,
                        );
                        source = Some(loaded.clone());
                        let long = imported.width.max(imported.height);
                        let preview_scale = if long > MAX_DISPLAY_DIM {
                            MAX_DISPLAY_DIM as f64 / long as f64
                        } else {
                            1.0
                        };
                        match render_stamp_vector_bgra(
                            imported.width,
                            imported.height,
                            &imported.geometry,
                            preview_scale,
                            true,
                        ) {
                            Ok((pw, ph, trans_bgra)) => {
                                let mut opaque_bgra = Vec::with_capacity(pw * ph * 4);
                                let mut mask = Vec::with_capacity(pw * ph);
                                for p in trans_bgra.chunks_exact(4) {
                                    let a = p[3];
                                    mask.push(a);
                                    let v = 255 - a;
                                    opaque_bgra.extend_from_slice(&[v, v, v, 255]);
                                }
                                let contours = imported
                                    .geometry
                                    .regions
                                    .iter()
                                    .filter(|r| r.bgra[0] < 128 && r.bgra[1] < 128 && r.bgra[2] < 128)
                                    .count();
                                push_event(
                                    hwnd,
                                    &shared,
                                    WorkerEvent::PdfVectorLoaded {
                                        image: loaded,
                                        geometry: Arc::new(imported.geometry),
                                        result_w: pw,
                                        result_h: ph,
                                        result_bgra: Arc::new(opaque_bgra),
                                        mask: Arc::new(mask),
                                        elapsed_ms: t0.elapsed().as_millis() as u64,
                                        contours,
                                        stitched_joins: imported.stitched_joins,
                                    },
                                );
                            }
                            Err(err) => push_event(hwnd, &shared, WorkerEvent::Error(err)),
                        }
                    }
                    Err(err) => push_event(hwnd, &shared, WorkerEvent::Error(err)),
                }
            }
            WorkerCommand::RenderPdfPreview { req_id, bytes, page_1based } => {
                if let Ok(decoded) = rasterize_pdf_page(&bytes, page_1based.saturating_sub(1), 96) {
                    let white = flatten_on_white(&decoded.bgra);
                    let (pw, ph, thumb) = downsample_bgra(&white, decoded.width, decoded.height, 260);
                    push_event(
                        hwnd,
                        &shared,
                        WorkerEvent::PdfPreviewReady {
                            req_id,
                            page_1based,
                            width: pw,
                            height: ph,
                            bgra: Arc::new(thumb),
                        },
                    );
                }
            }
            WorkerCommand::SetSource { image } => {
                source = Some(image);
            }
            WorkerCommand::LoadEncodedBytes { title, bytes, options, vector_options } => {
                let path = PathBuf::from(&title);
                handle_decoded_bytes(
                    hwnd,
                    &shared,
                    &latest_gen,
                    &mut source,
                    path,
                    title,
                    &bytes,
                    options,
                    vector_options,
                );
            }
            WorkerCommand::LoadRawBgra { title, width, height, bgra, options, vector_options } => {
                let page_size_pt = physical_size_pt_from_pixels(width, height, DEFAULT_RASTER_DPI, DEFAULT_RASTER_DPI);
                let loaded = build_loaded_image(PathBuf::from(&title), title, width, height, page_size_pt, &bgra);
                emit_loaded_and_trace(
                    hwnd,
                    &shared,
                    &latest_gen,
                    &mut source,
                    loaded,
                    options,
                    vector_options,
                );
            }
            WorkerCommand::Trace {
                gen_id,
                options,
                vector_options,
                regions,
                trace_vectors,
            } => {
                if latest_gen.load(Ordering::Acquire) != gen_id {
                    continue;
                }
                let Some(src) = &source else {
                    continue;
                };
                match run_trace(
                    src,
                    gen_id,
                    &latest_gen,
                    options,
                    vector_options,
                    &regions,
                    trace_vectors,
                ) {
                    Ok(Some(ev)) => push_event(hwnd, &shared, ev),
                    Ok(None) => {}
                    Err(err) => push_event(hwnd, &shared, WorkerEvent::Error(err)),
                }
            }
            WorkerCommand::CheckUpdates => {
                push_event(hwnd, &shared, WorkerEvent::UpdateChecked(fetch_latest_github_release()));
            }
            WorkerCommand::DownloadUpdateInstaller { url, file_name } => {
                push_event(hwnd, &shared, WorkerEvent::UpdateInstallerReady(download_installer_to_temp(&url, &file_name)));
            }
        }
    }
}

fn winhttp_get_bytes(host_str: &str, path_str: &str, headers_str: &str, max_bytes: usize, timeout_ms: i32) -> Result<Vec<u8>, String> {
    use super::ffi::*;
    use std::ffi::c_void;

    let agent = wide(&format!("StampVector/{}", env!("CARGO_PKG_VERSION")));
    let host = wide(host_str);
    let verb = wide("GET");
    let path = wide(path_str);
    let headers = wide(headers_str);

    let mut body = Vec::new();
    unsafe {
        let session = WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, std::ptr::null(), std::ptr::null(), 0);
        if session.is_null() {
            return Err("Не удалось инициализировать WinHTTP.".into());
        }
        WinHttpSetTimeouts(session, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
        let connect = WinHttpConnect(session, host.as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0);
        if connect.is_null() {
            WinHttpCloseHandle(session);
            return Err(format!("Не удалось подключиться к {host_str}."));
        }
        let request = WinHttpOpenRequest(
            connect,
            verb.as_ptr(),
            path.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            WinHttpCloseHandle(connect);
            WinHttpCloseHandle(session);
            return Err("Не удалось создать HTTPS-запрос к GitHub.".into());
        }
        let ok = WinHttpSendRequest(request, headers.as_ptr(), u32::MAX, std::ptr::null(), 0, 0, 0) != 0
            && WinHttpReceiveResponse(request, std::ptr::null_mut()) != 0;
        if !ok {
            WinHttpCloseHandle(request);
            WinHttpCloseHandle(connect);
            WinHttpCloseHandle(session);
            return Err("Нет ответа от GitHub. Проверьте подключение к интернету.".into());
        }
        loop {
            let mut avail: DWORD = 0;
            if WinHttpQueryDataAvailable(request, &mut avail) == 0 || avail == 0 {
                break;
            }
            let chunk_len = (avail as usize).min(64 * 1024);
            let mut chunk = vec![0u8; chunk_len];
            let mut read: DWORD = 0;
            if WinHttpReadData(request, chunk.as_mut_ptr() as *mut c_void, chunk_len as DWORD, &mut read) == 0 || read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read as usize]);
            if body.len() > max_bytes {
                WinHttpCloseHandle(request);
                WinHttpCloseHandle(connect);
                WinHttpCloseHandle(session);
                return Err("Превышен допустимый размер загружаемого файла.".into());
            }
        }
        WinHttpCloseHandle(request);
        WinHttpCloseHandle(connect);
        WinHttpCloseHandle(session);
    }
    Ok(body)
}

fn fetch_latest_github_release() -> Result<Option<ReleaseInfo>, String> {
    let body = winhttp_get_bytes(
        "api.github.com",
        "/repos/konst252/StampVector/releases/latest",
        "Accept: application/vnd.github+json\r\nUser-Agent: StampVector\r\n",
        512 * 1024,
        6000,
    )?;
    let json: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|_| "Не удалось разобрать ответ GitHub.".to_string())?;
    let Some(tag) = json["tag_name"].as_str() else {
        return Ok(None);
    };
    let html_url = json["html_url"]
        .as_str()
        .unwrap_or("https://github.com/konst252/StampVector/releases/latest")
        .to_string();
    let mut setup_url = None;
    let mut setup_name = None;
    if let Some(assets) = json["assets"].as_array() {
        for asset in assets {
            if let (Some(name), Some(dl)) = (asset["name"].as_str(), asset["browser_download_url"].as_str()) {
                if name.to_ascii_lowercase().ends_with("-setup.exe") {
                    setup_name = Some(name.to_string());
                    setup_url = Some(dl.to_string());
                    break;
                }
            }
        }
    }
    Ok(Some(ReleaseInfo {
        tag: tag.to_string(),
        html_url,
        setup_url,
        setup_name,
    }))
}

fn download_installer_to_temp(url: &str, file_name: &str) -> Result<PathBuf, String> {
    let without_scheme = url
        .strip_prefix("https://")
        .ok_or_else(|| "Поддерживается только HTTPS-загрузка установщика.".to_string())?;
    let (host, path_part) = without_scheme
        .split_once('/')
        .ok_or_else(|| "Некорректный адрес загрузчика.".to_string())?;
    let full_path = format!("/{path_part}");
    let bytes = winhttp_get_bytes(
        host,
        &full_path,
        "Accept: application/octet-stream\r\nUser-Agent: StampVector\r\n",
        64 * 1024 * 1024,
        30_000,
    )?;
    if bytes.len() < 200_000 || !bytes.starts_with(b"MZ") {
        return Err("Скачанный файл не является корректным установщиком Windows (.exe).".into());
    }
    let clean_name = file_name.replace(['\\', '/', ':'], "_");
    let out_path = std::env::temp_dir().join(clean_name);
    std::fs::write(&out_path, &bytes).map_err(|e| format!("Не удалось сохранить установщик во временную папку: {e}"))?;
    Ok(out_path)
}

#[allow(clippy::too_many_arguments)]
fn handle_decoded_bytes(
    hwnd: HWND,
    shared: &(Mutex<QueueState>, Condvar),
    latest_gen: &AtomicU64,
    source_slot: &mut Option<LoadedImage>,
    path: PathBuf,
    display_name: String,
    bytes: &[u8],
    options: StampTraceOptions,
    vector_options: StampVectorOptions,
) {
    match decode_image(bytes) {
        Ok(decoded) => {
            let page_size_pt = resolve_image_physical_size_pt(bytes, decoded.width, decoded.height);
            let loaded = build_loaded_image(path, display_name, decoded.width, decoded.height, page_size_pt, &decoded.bgra);
            emit_loaded_and_trace(
                hwnd,
                shared,
                latest_gen,
                source_slot,
                loaded,
                options,
                vector_options,
            );
        }
        Err(err) => push_event(
            hwnd,
            shared,
            WorkerEvent::Error(format!("Ошибка декодирования изображения: {err}")),
        ),
    }
}

fn emit_loaded_and_trace(
    hwnd: HWND,
    shared: &(Mutex<QueueState>, Condvar),
    latest_gen: &AtomicU64,
    source_slot: &mut Option<LoadedImage>,
    loaded: LoadedImage,
    options: StampTraceOptions,
    vector_options: StampVectorOptions,
) {
    *source_slot = Some(loaded.clone());
    push_event(hwnd, shared, WorkerEvent::Loaded { image: loaded.clone() });
    let gen_id = latest_gen.fetch_add(1, Ordering::AcqRel) + 1;
    match run_trace(
        &loaded,
        gen_id,
        latest_gen,
        options,
        vector_options,
        &[],
        true,
    ) {
        Ok(Some(ev)) => push_event(hwnd, shared, ev),
        Ok(None) => {}
        Err(err) => push_event(hwnd, shared, WorkerEvent::Error(err)),
    }
}
