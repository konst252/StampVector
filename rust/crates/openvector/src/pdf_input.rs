//! PDF inspection and page rasterization for stamp and vectorization inputs.
//!
//! On Windows, uses the built-in `Windows.Data.Pdf` WinRT API (Windows 10/11)
//! without external DLLs. On Unix-like systems, falls back to `pdftoppm`,
//! `mutool`, or `gs` if installed.

use crate::image_input::decode_png;
use crate::pixel_input::DecodedImage;

#[derive(Clone, Debug, PartialEq)]
pub struct PdfInfo {
    pub page_count: usize,
    /// Page sizes in points (1 pt = 1/72 in) when available.
    pub page_sizes_pt: Vec<(f64, f64)>,
}

/// Maximum pixel dimension (width or height) when rasterizing a PDF page.
pub const MAX_PDF_RASTER_DIM: u32 = 8192;

/// Compute bounded pixel dimensions `(width, height)` for a PDF page in points at `dpi`.
pub fn pdf_render_dimensions(width_pt: f64, height_pt: f64, dpi: u32) -> (u32, u32) {
    let w_pt = if width_pt.is_finite() && width_pt > 0.0 { width_pt } else { 595.0 };
    let h_pt = if height_pt.is_finite() && height_pt > 0.0 { height_pt } else { 842.0 };
    let dpi = dpi.clamp(72, 1200) as f64;
    let raw_w = (w_pt / 72.0 * dpi).max(1.0);
    let raw_h = (h_pt / 72.0 * dpi).max(1.0);
    let long_side = raw_w.max(raw_h);
    let scale = if long_side > MAX_PDF_RASTER_DIM as f64 {
        MAX_PDF_RASTER_DIM as f64 / long_side
    } else {
        1.0
    };
    (
        (raw_w * scale).round().max(1.0) as u32,
        (raw_h * scale).round().max(1.0) as u32,
    )
}

/// Returns `true` when `bytes` begins with a PDF header (`%PDF-`).
pub fn is_pdf(bytes: &[u8]) -> bool {
    let prefix = &bytes[..bytes.len().min(1024)];
    prefix.windows(5).any(|window| window == b"%PDF-")
}

/// Inspect PDF page count and page dimensions.
pub fn inspect_pdf(bytes: &[u8]) -> Result<PdfInfo, String> {
    if !is_pdf(bytes) {
        return Err("Файл не является корректным документом PDF.".into());
    }
    #[cfg(target_os = "windows")]
    {
        inspect_pdf_windows(bytes)
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "wasi")))]
    {
        inspect_pdf_unix(bytes)
    }
    #[cfg(target_os = "wasi")]
    {
        let _ = bytes;
        Err("Прямая растеризация PDF в браузерной версии пока не поддерживается. Сохраните страницу PDF в PNG или используйте десктопную версию.".into())
    }
}

/// Resolve physical page size `(width_pt, height_pt)` for a rasterized PDF page.
pub fn resolve_pdf_page_size_pt(
    bytes: &[u8],
    page_index: usize,
    fallback_px: (usize, usize),
    dpi: u32,
) -> (f64, f64) {
    if let Ok(info) = inspect_pdf(bytes) {
        if let Some(&(w_pt, h_pt)) = info.page_sizes_pt.get(page_index) {
            if w_pt.is_finite() && h_pt.is_finite() && w_pt > 0.0 && h_pt > 0.0 {
                return (w_pt, h_pt);
            }
        }
    }
    let dpi_f = dpi.clamp(72, 1200) as f64;
    crate::pixel_input::physical_size_pt_from_pixels(fallback_px.0, fallback_px.1, dpi_f, dpi_f)
}

/// Rasterize a single PDF page (0-based `page_index`) at `dpi` (clamped 72..=1200).
pub fn rasterize_pdf_page(bytes: &[u8], page_index: usize, dpi: u32) -> Result<DecodedImage, String> {
    if !is_pdf(bytes) {
        return Err("Файл не является корректным документом PDF.".into());
    }
    let dpi = dpi.clamp(72, 1200);
    #[cfg(target_os = "windows")]
    {
        rasterize_pdf_windows(bytes, page_index, dpi)
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "wasi")))]
    {
        rasterize_pdf_unix(bytes, page_index, dpi)
    }
    #[cfg(target_os = "wasi")]
    {
        let _ = (page_index, dpi);
        Err("Прямая растеризация PDF в браузерной версии пока не поддерживается. Сохраните страницу PDF в PNG или используйте десктопную версию.".into())
    }
}

#[cfg(any(target_os = "windows", test))]
fn encode_utf16le_base64(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = *chunk.get(1).unwrap_or(&0) as usize;
        let b2 = *chunk.get(2).unwrap_or(&0) as usize;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) & 63] as char);
        out.push(TABLE[(n >> 12) & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n & 63] as char } else { '=' });
    }
    out
}

#[cfg(target_os = "windows")]
fn run_hidden_powershell(script: &str, envs: &[(&str, String)]) -> Result<Vec<u8>, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let encoded = encode_utf16le_base64(script);
    let mut command = std::process::Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encoded])
        .creation_flags(CREATE_NO_WINDOW);
    for (key, value) in envs {
        command.env(key, value);
    }
    let output = command.output().map_err(|error| format!("Не удалось запустить системный обработчик PDF: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(if detail.is_empty() {
            "Не удалось прочитать PDF через системный модуль Windows.".into()
        } else {
            format!("Ошибка чтения PDF: {detail}")
        });
    }
    Ok(output.stdout)
}

#[cfg(target_os = "windows")]
const WINRT_PREAMBLE: &str = r#"
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
    $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
})[0]
$asTaskAction = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
    $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncAction'
})[0]
function AwaitOp($op, $type) {
    $t = $asTaskGeneric.MakeGenericMethod($type).Invoke($null, @($op))
    $t.Wait()
    return $t.Result
}
$null = [Windows.Storage.StorageFile, Windows.Storage, ContentType=WindowsRuntime]
$null = [Windows.Data.Pdf.PdfDocument, Windows.Data.Pdf, ContentType=WindowsRuntime]
$fullPdfPath = [System.IO.Path]::GetFullPath($env:OV_PDF_PATH)
$file = AwaitOp ([Windows.Storage.StorageFile]::GetFileFromPathAsync($fullPdfPath)) ([Windows.Storage.StorageFile])
$doc = AwaitOp ([Windows.Data.Pdf.PdfDocument]::LoadFromFileAsync($file)) ([Windows.Data.Pdf.PdfDocument])
"#;

#[cfg(target_os = "windows")]
fn write_unheld_temp_pdf(bytes: &[u8]) -> Result<(tempfile::TempDir, std::path::PathBuf), String> {
    // Windows rejects shared/WinRT reads and overwrites on an open `NamedTempFile` handle,
    // so write and close the temporary file inside an isolated directory before spawning PowerShell.
    let dir = tempfile::tempdir().map_err(|error| format!("Не удалось создать временный каталог PDF: {error}"))?;
    let pdf_path = dir.path().join("input.pdf");
    std::fs::write(&pdf_path, bytes).map_err(|error| format!("Ошибка записи временного PDF: {error}"))?;
    Ok((dir, pdf_path))
}

#[cfg(target_os = "windows")]
fn find_windows_pdf_fallback_tool(name: &str, extra_candidates: &[&str]) -> Option<std::path::PathBuf> {
    if let Ok(path) = std::env::var("PATH") {
        for entry in std::env::split_paths(&path) {
            let candidate = entry.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    extra_candidates
        .iter()
        .map(std::path::PathBuf::from)
        .find(|p| p.is_file())
}

#[cfg(target_os = "windows")]
fn rasterize_pdf_windows_fallback(
    pdf_path: &std::path::Path,
    png_path: &std::path::Path,
    page_index: usize,
    dpi: u32,
) -> Option<DecodedImage> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let page_1based = (page_index + 1).to_string();

    if let Some(pdftoppm) = find_windows_pdf_fallback_tool("pdftoppm.exe", &[]) {
        let prefix = png_path.with_extension("");
        if let Ok(out) = std::process::Command::new(pdftoppm)
            .args(["-png", "-r", &dpi.to_string(), "-f", &page_1based, "-l", &page_1based, "-singlefile"])
            .arg(pdf_path)
            .arg(&prefix)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            if out.status.success() {
                if let Ok(png_bytes) = std::fs::read(png_path) {
                    if let Ok(decoded) = decode_png(&png_bytes) {
                        return Some(decoded);
                    }
                }
            }
        }
    }

    if let Some(inkscape) = find_windows_pdf_fallback_tool(
        "inkscape.exe",
        &[
            r"C:\Program Files\Inkscape\bin\inkscape.exe",
            r"C:\Program Files (x86)\Inkscape\bin\inkscape.exe",
        ],
    ) {
        if let Ok(out) = std::process::Command::new(inkscape)
            .arg(pdf_path)
            .args([
                &format!("--pdf-page={page_1based}"),
                "--export-type=png",
                &format!("--export-dpi={dpi}"),
                "--export-background=#ffffff",
                "--export-background-opacity=1.0",
            ])
            .arg(format!("--export-filename={}", png_path.display()))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            if out.status.success() {
                if let Ok(png_bytes) = std::fs::read(png_path) {
                    if let Ok(decoded) = decode_png(&png_bytes) {
                        return Some(decoded);
                    }
                }
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn inspect_pdf_windows(bytes: &[u8]) -> Result<PdfInfo, String> {
    let (_dir, pdf_path) = write_unheld_temp_pdf(bytes)?;
    let path = pdf_path.to_string_lossy().into_owned();
    let script = format!(
        "{WINRT_PREAMBLE}\n\
        try {{\n\
            $inv = [System.Globalization.CultureInfo]::InvariantCulture\n\
            $count = [int]$doc.PageCount\n\
            $lines = New-Object System.Collections.Generic.List[string]\n\
            for ($i = 0; $i -lt $count; $i++) {{\n\
                $page = $doc.GetPage([uint32]$i)\n\
                try {{\n\
                    $wPt = $page.Size.Width * 72.0 / 96.0\n\
                    $hPt = $page.Size.Height * 72.0 / 96.0\n\
                    $lines.Add(([string]::Format($inv, '{{0:F2}} {{1:F2}}', $wPt, $hPt)))\n\
                }} finally {{\n\
                    $page.Dispose()\n\
                }}\n\
            }}\n\
            [Console]::Write(($lines -join \"`n\"))\n\
        }} finally {{\n\
            if ($doc -is [System.IDisposable]) {{ $doc.Dispose() }}\n\
        }}\n"
    );
    match run_hidden_powershell(&script, &[("OV_PDF_PATH", path)]) {
        Ok(stdout) => {
            let text = String::from_utf8_lossy(&stdout);
            let mut page_sizes_pt = Vec::new();
            for line in text.lines() {
                let mut parts = line.split_whitespace();
                if let (Some(w), Some(h)) = (parts.next(), parts.next()) {
                    let width = w.parse::<f64>().unwrap_or(595.0);
                    let height = h.parse::<f64>().unwrap_or(842.0);
                    page_sizes_pt.push((width, height));
                }
            }
            if page_sizes_pt.is_empty() {
                return Err("В документе PDF не найдено страниц.".into());
            }
            Ok(PdfInfo { page_count: page_sizes_pt.len(), page_sizes_pt })
        }
        Err(winrt_err) => {
            // Fallback inspection if WinRT PDF is unavailable (e.g. older Windows / stripped image)
            // when a desktop CLI fallback tool like Inkscape or pdftoppm exists.
            if find_windows_pdf_fallback_tool("pdftoppm.exe", &[]).is_some()
                || find_windows_pdf_fallback_tool(
                    "inkscape.exe",
                    &[
                        r"C:\Program Files\Inkscape\bin\inkscape.exe",
                        r"C:\Program Files (x86)\Inkscape\bin\inkscape.exe",
                    ],
                )
                .is_some()
            {
                let count = bytes.windows(5).filter(|window| *window == b"/Page").count().max(1);
                Ok(PdfInfo { page_count: count, page_sizes_pt: vec![(595.0, 842.0); count] })
            } else {
                Err(winrt_err)
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn rasterize_pdf_windows(bytes: &[u8], page_index: usize, dpi: u32) -> Result<DecodedImage, String> {
    let (dir, pdf_path) = write_unheld_temp_pdf(bytes)?;
    let png_path = dir.path().join("page.png");
    let pdf_path_str = pdf_path.to_string_lossy().into_owned();
    let png_path_str = png_path.to_string_lossy().into_owned();

    let script = format!(
        "{WINRT_PREAMBLE}\n\
        try {{\n\
            $idx = [uint32][int]$env:OV_PDF_PAGE\n\
            if ($idx -ge $doc.PageCount) {{ throw \"Страница PDF вне диапазона (всего страниц: $($doc.PageCount)).\" }}\n\
            $null = [Windows.Storage.Streams.InMemoryRandomAccessStream, Windows.Storage.Streams, ContentType=WindowsRuntime]\n\
            $null = [Windows.Data.Pdf.PdfPageRenderOptions, Windows.Data.Pdf, ContentType=WindowsRuntime]\n\
            $null = [Windows.UI.Colors, Windows.UI, ContentType=WindowsRuntime]\n\
            $page = $doc.GetPage($idx)\n\
            try {{\n\
                $dpi = [double][int]$env:OV_PDF_DPI\n\
                $rawW = [Math]::Max(1.0, $page.Size.Width / 96.0 * $dpi)\n\
                $rawH = [Math]::Max(1.0, $page.Size.Height / 96.0 * $dpi)\n\
                $maxDim = [double]{MAX_PDF_RASTER_DIM}\n\
                $scale = 1.0\n\
                $longSide = [Math]::Max($rawW, $rawH)\n\
                if ($longSide -gt $maxDim) {{ $scale = $maxDim / $longSide }}\n\
                $destW = [uint32][Math]::Max(1, [Math]::Round($rawW * $scale))\n\
                $destH = [uint32][Math]::Max(1, [Math]::Round($rawH * $scale))\n\
                $opts = New-Object Windows.Data.Pdf.PdfPageRenderOptions\n\
                $opts.DestinationWidth = $destW\n\
                $opts.DestinationHeight = $destH\n\
                $opts.BackgroundColor = [Windows.UI.Colors]::White\n\
                if ($null -ne $opts.PSObject.Properties['IsIgnoringHighContrast']) {{\n\
                    $opts.IsIgnoringHighContrast = $true\n\
                }}\n\
                $stream = New-Object Windows.Storage.Streams.InMemoryRandomAccessStream\n\
                try {{\n\
                    $t = $asTaskAction.Invoke($null, @($page.RenderToStreamAsync($stream, $opts)))\n\
                    $t.Wait()\n\
                    $reader = [System.IO.WindowsRuntimeStreamExtensions]::AsStreamForRead($stream.GetInputStreamAt(0))\n\
                    $fs = [System.IO.File]::Create($env:OV_PDF_OUT)\n\
                    try {{ $reader.CopyTo($fs) }} finally {{ $fs.Dispose(); $reader.Dispose() }}\n\
                }} finally {{\n\
                    $stream.Dispose()\n\
                }}\n\
            }} finally {{\n\
                $page.Dispose()\n\
            }}\n\
        }} finally {{\n\
            if ($doc -is [System.IDisposable]) {{ $doc.Dispose() }}\n\
        }}\n"
    );
    match run_hidden_powershell(
        &script,
        &[
            ("OV_PDF_PATH", pdf_path_str),
            ("OV_PDF_OUT", png_path_str),
            ("OV_PDF_PAGE", page_index.to_string()),
            ("OV_PDF_DPI", dpi.to_string()),
        ],
    ) {
        Ok(_) => {
            let png_bytes = std::fs::read(&png_path)
                .map_err(|error| format!("Не удалось прочитать растеризованный PDF: {error}"))?;
            decode_png(&png_bytes).map_err(|error| error.to_string())
        }
        Err(winrt_err) => {
            if let Some(decoded) = rasterize_pdf_windows_fallback(&pdf_path, &png_path, page_index, dpi) {
                Ok(decoded)
            } else {
                Err(winrt_err)
            }
        }
    }
}

#[cfg(all(not(target_os = "windows"), not(target_os = "wasi")))]
fn inspect_pdf_unix(bytes: &[u8]) -> Result<PdfInfo, String> {
    if let Ok(output) = run_unix_tool(bytes, "pdfinfo", &[]) {
        let text = String::from_utf8_lossy(&output);
        if let Some(pages) = text
            .lines()
            .find_map(|line| line.strip_prefix("Pages:"))
            .and_then(|rest| rest.trim().parse::<usize>().ok())
        {
            return Ok(PdfInfo { page_count: pages.max(1), page_sizes_pt: vec![(595.0, 842.0); pages.max(1)] });
        }
    }
    // Lightweight fallback: count `/Type /Page` markers when external tools are absent.
    let count = bytes.windows(5).filter(|window| *window == b"/Page").count().max(1);
    Ok(PdfInfo { page_count: count, page_sizes_pt: vec![(595.0, 842.0); count] })
}

#[cfg(all(not(target_os = "windows"), not(target_os = "wasi")))]
fn rasterize_pdf_unix(bytes: &[u8], page_index: usize, dpi: u32) -> Result<DecodedImage, String> {
    let mut pdf_temp = tempfile::Builder::new()
        .suffix(".pdf")
        .tempfile()
        .map_err(|error| format!("Не удалось создать временный PDF: {error}"))?;
    std::io::Write::write_all(&mut pdf_temp, bytes).map_err(|error| format!("Ошибка записи временного PDF: {error}"))?;
    let out_dir = tempfile::tempdir().map_err(|error| format!("Не удалось создать временный каталог: {error}"))?;
    let prefix = out_dir.path().join("page");
    let page_num = (page_index + 1).to_string();
    let status = std::process::Command::new("pdftoppm")
        .args(["-png", "-r", &dpi.to_string(), "-f", &page_num, "-l", &page_num, "-singlefile"])
        .arg(pdf_temp.path())
        .arg(&prefix)
        .output();
    if let Ok(output) = status {
        if output.status.success() {
            let png_path = out_dir.path().join("page.png");
            let png_bytes = std::fs::read(&png_path).map_err(|error| format!("Не удалось прочитать страницу PDF: {error}"))?;
            return decode_png(&png_bytes).map_err(|error| error.to_string());
        }
    }
    Err("Для чтения PDF в Linux/macOS установите poppler (`pdftoppm`), или сохраните PDF в PNG.".into())
}

#[cfg(all(not(target_os = "windows"), not(target_os = "wasi")))]
fn run_unix_tool(bytes: &[u8], tool: &str, extra: &[&str]) -> Result<Vec<u8>, String> {
    let mut pdf_temp = tempfile::Builder::new().suffix(".pdf").tempfile().map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut pdf_temp, bytes).map_err(|e| e.to_string())?;
    let output = std::process::Command::new(tool)
        .args(extra)
        .arg(pdf_temp.path())
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_pdf_signature() {
        assert!(is_pdf(b"%PDF-1.7\n..."));
        assert!(is_pdf(b"\xef\xbb\xbf%PDF-1.4\n"));
        assert!(!is_pdf(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn computes_bounded_pdf_render_dimensions() {
        // Standard A4 (~595 x 842 pt) at 300 DPI: ~2479 x 3508 px
        let (w300, h300) = pdf_render_dimensions(595.0, 842.0, 300);
        assert_eq!((w300, h300), (2479, 3508));

        // 1200 DPI caps the long edge at MAX_PDF_RASTER_DIM while preserving aspect ratio
        let (w1200, h1200) = pdf_render_dimensions(595.0, 842.0, 1200);
        assert_eq!(h1200, MAX_PDF_RASTER_DIM);
        assert!((w1200 as f64 / h1200 as f64 - 595.0 / 842.0).abs() < 0.01);
    }

    #[test]
    fn encodes_powershell_utf16le_base64() {
        // "abc" in UTF-16LE is 61 00 62 00 63 00 -> YQBiAGMA
        assert_eq!(encode_utf16le_base64("abc"), "YQBiAGMA");
        assert_eq!(encode_utf16le_base64("a"), "YQA=");
    }
}
