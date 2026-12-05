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
    pdf_input::{inspect_pdf, is_pdf, rasterize_pdf_page, PdfInfo},
    stamp_trace::{
        prepare_stamp_with_regions, render_stamp_vector_bgra, trace_stamp_with_regions,
        StampRegion, StampTraceOptions, StampVectorOptions,
    },
};
use super::ffi::{PostMessageW, HWND, WM_APP};

pub const WM_APP_WORKER: u32 = WM_APP + 1;

#[derive(Clone)]
pub struct LoadedImage {
    pub path: PathBuf,
    pub display_name: String,
    pub width: usize,
    pub height: usize,
    pub original_bgra: Arc<Vec<u8>>,
    pub display_bgra: Arc<Vec<u8>>,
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
    Shutdown,
}

pub enum WorkerEvent {
    PdfInspected {
        path: PathBuf,
        bytes: Arc<Vec<u8>>,
        info: PdfInfo,
    },
    Loaded {
        image: LoadedImage,
    },
    Traced {
        gen_id: u64,
        width: usize,
        height: usize,
        result_bgra: Arc<Vec<u8>>,
        binary_bgra: Arc<Vec<u8>>,
        mask: Arc<Vec<u8>>,
        geometry: Option<Arc<FittedGeometry>>,
        elapsed_ms: u64,
        contours: usize,
    },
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

/// Composite straight-alpha BGRA pixels onto white `#ffffff` for crisp fast GDI StretchDIBits display.
pub fn flatten_on_white(bgra: &[u8]) -> Vec<u8> {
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
        let binary = prepare_stamp_with_regions(
            source.width,
            source.height,
            &source.original_bgra,
            options,
            regions,
        )?;
        if latest_gen.load(Ordering::Acquire) != gen_id {
            return Ok(None);
        }
        let mut mask = Vec::with_capacity(source.width * source.height);
        for p in binary.bgra.chunks_exact(4) {
            mask.push(if p[0] < 128 { 255 } else { 0 });
        }
        let bin_arc = Arc::new(binary.bgra);
        return Ok(Some(WorkerEvent::Traced {
            gen_id,
            width: binary.width,
            height: binary.height,
            result_bgra: bin_arc.clone(),
            binary_bgra: bin_arc,
            mask: Arc::new(mask),
            geometry: None,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            contours: 0,
        }));
    }

    let (binary, geometry) = trace_stamp_with_regions(
        source.width,
        source.height,
        &source.original_bgra,
        options,
        vector_options,
        regions,
        None,
    )?;
    if latest_gen.load(Ordering::Acquire) != gen_id {
        return Ok(None);
    }

    let (pw, ph, trans_bgra) =
        render_stamp_vector_bgra(binary.width, binary.height, &geometry, 1.0, true)?;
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
        width: pw,
        height: ph,
        result_bgra: Arc::new(opaque_bgra),
        binary_bgra: Arc::new(binary.bgra),
        mask: Arc::new(mask),
        geometry: Some(Arc::new(geometry)),
        elapsed_ms: t0.elapsed().as_millis() as u64,
        contours,
    }))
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
                    let display_bgra = Arc::new(flatten_on_white(&decoded.bgra));
                    let loaded = LoadedImage {
                        path,
                        display_name: title,
                        width: decoded.width,
                        height: decoded.height,
                        original_bgra: Arc::new(decoded.bgra),
                        display_bgra,
                    };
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
                let display = Arc::new(flatten_on_white(&bgra));
                let loaded = LoadedImage {
                    path: PathBuf::from(&title),
                    display_name: title,
                    width,
                    height,
                    original_bgra: Arc::new(bgra),
                    display_bgra: display,
                };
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
        }
    }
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
            let display_bgra = Arc::new(flatten_on_white(&decoded.bgra));
            let loaded = LoadedImage {
                path,
                display_name,
                width: decoded.width,
                height: decoded.height,
                original_bgra: Arc::new(decoded.bgra),
                display_bgra,
            };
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
