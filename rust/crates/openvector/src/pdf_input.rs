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

#[cfg(target_os = "windows")]
fn run_hidden_powershell(script: &str, envs: &[(&str, String)]) -> Result<Vec<u8>, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = std::process::Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script])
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
$file = AwaitOp ([Windows.Storage.StorageFile]::GetFileFromPathAsync($env:OV_PDF_PATH)) ([Windows.Storage.StorageFile])
$doc = AwaitOp ([Windows.Data.Pdf.PdfDocument]::LoadFromFileAsync($file)) ([Windows.Data.Pdf.PdfDocument])
"#;

#[cfg(target_os = "windows")]
fn inspect_pdf_windows(bytes: &[u8]) -> Result<PdfInfo, String> {
    let mut temp = tempfile::Builder::new()
        .suffix(".pdf")
        .tempfile()
        .map_err(|error| format!("Не удалось создать временный PDF: {error}"))?;
    std::io::Write::write_all(&mut temp, bytes).map_err(|error| format!("Ошибка записи временного PDF: {error}"))?;
    let path = temp.path().to_string_lossy().into_owned();
    let script = format!(
        "{WINRT_PREAMBLE}\n\
        $inv = [System.Globalization.CultureInfo]::InvariantCulture\n\
        $count = [int]$doc.PageCount\n\
        $lines = New-Object System.Collections.Generic.List[string]\n\
        for ($i = 0; $i -lt $count; $i++) {{\n\
            $page = $doc.GetPage([uint32]$i)\n\
            $wPt = $page.Size.Width * 72.0 / 96.0\n\
            $hPt = $page.Size.Height * 72.0 / 96.0\n\
            $lines.Add(([string]::Format($inv, '{{0:F2}} {{1:F2}}', $wPt, $hPt)))\n\
            $page.Dispose()\n\
        }}\n\
        [Console]::Write(($lines -join \"`n\"))\n"
    );
    let stdout = run_hidden_powershell(&script, &[("OV_PDF_PATH", path)])?;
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

#[cfg(target_os = "windows")]
fn rasterize_pdf_windows(bytes: &[u8], page_index: usize, dpi: u32) -> Result<DecodedImage, String> {
    let mut pdf_temp = tempfile::Builder::new()
        .suffix(".pdf")
        .tempfile()
        .map_err(|error| format!("Не удалось создать временный PDF: {error}"))?;
    std::io::Write::write_all(&mut pdf_temp, bytes).map_err(|error| format!("Ошибка записи временного PDF: {error}"))?;
    let png_temp = tempfile::Builder::new()
        .suffix(".png")
        .tempfile()
        .map_err(|error| format!("Не удалось создать временный PNG: {error}"))?;
    let pdf_path = pdf_temp.path().to_string_lossy().into_owned();
    let png_path = png_temp.path().to_string_lossy().into_owned();

    let script = format!(
        "{WINRT_PREAMBLE}\n\
        $idx = [uint32][int]$env:OV_PDF_PAGE\n\
        if ($idx -ge $doc.PageCount) {{ throw \"Страница PDF вне диапазона (всего страниц: $($doc.PageCount)).\" }}\n\
        $null = [Windows.Storage.Streams.InMemoryRandomAccessStream, Windows.Storage.Streams, ContentType=WindowsRuntime]\n\
        $null = [Windows.Data.Pdf.PdfPageRenderOptions, Windows.Data.Pdf, ContentType=WindowsRuntime]\n\
        $null = [Windows.UI.Colors, Windows.UI, ContentType=WindowsRuntime]\n\
        $page = $doc.GetPage($idx)\n\
        $dpi = [double][int]$env:OV_PDF_DPI\n\
        $destW = [uint32][Math]::Max(1, [Math]::Round($page.Size.Width / 96.0 * $dpi))\n\
        $destH = [uint32][Math]::Max(1, [Math]::Round($page.Size.Height / 96.0 * $dpi))\n\
        $opts = New-Object Windows.Data.Pdf.PdfPageRenderOptions\n\
        $opts.DestinationWidth = $destW\n\
        $opts.DestinationHeight = $destH\n\
        $opts.BackgroundColor = [Windows.UI.Colors]::White\n\
        $stream = New-Object Windows.Storage.Streams.InMemoryRandomAccessStream\n\
        $t = $asTaskAction.Invoke($null, @($page.RenderToStreamAsync($stream, $opts)))\n\
        $t.Wait()\n\
        $reader = [System.IO.WindowsRuntimeStreamExtensions]::AsStreamForRead($stream.GetInputStreamAt(0))\n\
        $fs = [System.IO.File]::Create($env:OV_PDF_OUT)\n\
        try {{ $reader.CopyTo($fs) }} finally {{ $fs.Dispose(); $reader.Dispose(); $stream.Dispose(); $page.Dispose() }}\n"
    );
    run_hidden_powershell(
        &script,
        &[
            ("OV_PDF_PATH", pdf_path),
            ("OV_PDF_OUT", png_path.clone()),
            ("OV_PDF_PAGE", page_index.to_string()),
            ("OV_PDF_DPI", dpi.to_string()),
        ],
    )?;
    let png_bytes = std::fs::read(&png_path).map_err(|error| format!("Не удалось прочитать растеризованный PDF: {error}"))?;
    decode_png(&png_bytes).map_err(|error| error.to_string())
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
}
