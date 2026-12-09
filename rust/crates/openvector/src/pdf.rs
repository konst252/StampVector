//! PDF 1.4 output with single-byte header, CRLF offsets and alpha resources.
use crate::decimal_format::stream_fixed_decimal;
use crate::fitting::FitNode;
use crate::pixel_input::format_physical_number;
use crate::vector_file::TextOutput;
use crate::vector_output::*;

pub fn export_pdf(input: &VectorOutputInput<'_>) -> Result<Vec<u8>, VectorOutputError> {
    struct Collector(Vec<u8>);
    impl TextOutput for Collector {
        fn write(&mut self, text: &str, _: bool) -> Result<(), VectorOutputError> {
            for character in text.chars() {
                if character == '\n' { self.0.push(b'\r'); }
                self.0.push(character as u8);
            }
            Ok(())
        }
    }
    let mut output = Collector(Vec::new());
    serialize_pdf(input, &mut output)?;
    Ok(output.0)
}

/// Export a monochrome stamp as pure black vector PDF paths (even-odd `f*`, transparent background).
pub fn export_stamp_pdf(input: &VectorOutputInput<'_>) -> Result<Vec<u8>, VectorOutputError> {
    export_stamp_pdf_with_color(input, [0, 0, 0])
}

/// Export a monochrome stamp as vector PDF paths with a custom RGB fill color (even-odd `f*`, transparent background).
pub fn export_stamp_pdf_with_color(input: &VectorOutputInput<'_>, fill_rgb: [u8; 3]) -> Result<Vec<u8>, VectorOutputError> {
    export_stamp_pdf_with_physical_size(input, fill_rgb, None)
}

/// Export a monochrome stamp as vector PDF paths scaled to exact physical page dimensions `(width_pt, height_pt)`.
pub fn export_stamp_pdf_with_physical_size(
    input: &VectorOutputInput<'_>,
    fill_rgb: [u8; 3],
    size_pt: Option<(f64, f64)>,
) -> Result<Vec<u8>, VectorOutputError> {
    struct Collector(Vec<u8>);
    impl TextOutput for Collector {
        fn write(&mut self, text: &str, _: bool) -> Result<(), VectorOutputError> {
            for character in text.chars() {
                if character == '\n' { self.0.push(b'\r'); }
                self.0.push(character as u8);
            }
            Ok(())
        }
    }
    let mut output = Collector(Vec::new());
    serialize_stamp_pdf_with_physical_size(input, fill_rgb, size_pt, &mut output)?;
    Ok(output.0)
}

pub fn serialize_stamp_pdf(input: &VectorOutputInput<'_>, output: &mut dyn TextOutput) -> Result<(), VectorOutputError> {
    serialize_stamp_pdf_with_color(input, [0, 0, 0], output)
}

pub fn serialize_stamp_pdf_with_color(
    input: &VectorOutputInput<'_>,
    fill_rgb: [u8; 3],
    output: &mut dyn TextOutput,
) -> Result<(), VectorOutputError> {
    serialize_stamp_pdf_with_physical_size(input, fill_rgb, None, output)
}

pub fn serialize_stamp_pdf_with_physical_size(
    input: &VectorOutputInput<'_>,
    fill_rgb: [u8; 3],
    size_pt: Option<(f64, f64)>,
    output: &mut dyn TextOutput,
) -> Result<(), VectorOutputError> {
    let mut stamp_input = *input;
    stamp_input.layout = crate::export_options::Layout::Cutouts;
    stamp_input.thin_stroke = false;
    let options = read_vector_output(&stamp_input, "Stamp PDF")?;
    let physical = size_pt.filter(|&(w, h)| w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0);
    let mut writer = PdfWriter {
        output,
        formatter: ScaledOutputFormatter::new(&options),
        position: 0,
        offsets: [0; 9],
        used_alpha: [false; 256],
        alpha: 255,
        grouped: false,
        thin: false,
    };
    writer.write("%PDF-1.4\n%\u{c7}\u{ec}\u{8f}\u{a2}\n")?;
    writer.object(5)?;
    writer.write("<</Length 6 0 R>>\nstream\n")?;
    let content_start = writer.position;
    let has_ink = stamp_input.geometry.regions.iter().any(|r| {
        r.bgra[3] > 10 && r.bgra[0] < 128 && r.bgra[1] < 128 && r.bgra[2] < 128
    });
    if has_ink {
        let r = writer.formatter.component(fill_rgb[0]);
        let g = writer.formatter.component(fill_rgb[1]);
        let b = writer.formatter.component(fill_rgb[2]);
        writer.write(&format!("{r} {g} {b} RG\n{r} {g} {b} rg\n"))?;
        let mut stamp_writer = StampPdfWriter {
            writer: &mut writer,
            physical_scale: physical.map(|(w_pt, h_pt)| (w_pt / options.width as f64, h_pt / options.height as f64, options.height as f64)),
        };
        walk_vector_output(stamp_input.geometry, &options, &mut stamp_writer)?;
    }
    let content_length = writer.position - content_start + 1;
    writer.write("\nendstream\nendobj\n")?;
    writer.object(6)?;
    writer.write(&format!("{content_length}\nendobj\n"))?;
    writer.object(4)?;
    let (mb_w, mb_h) = match physical {
        Some((w_pt, h_pt)) => (format_physical_number(w_pt, 4), format_physical_number(h_pt, 4)),
        None => (options.output_width.to_string(), options.output_height.to_string()),
    };
    writer.write(&format!(
        "<</Type/Page/MediaBox [0 0 {mb_w} {mb_h}]\n/Parent 3 0 R\n/Resources<</ProcSet[/PDF]>>\n/Contents 5 0 R\n>>\nendobj\n"
    ))?;
    writer.object(3)?;
    writer.write("<< /Type /Pages /Kids [\n4 0 R\n] /Count 1\n>>\nendobj\n")?;
    writer.object(1)?;
    writer.write("<</Type /Catalog /Pages 3 0 R\n>>\nendobj\n")?;
    writer.object(2)?;
    writer.write("<</Producer(StampVector)\n>>endobj\n")?;
    let xref = writer.position;
    writer.write("xref\n0 7\n0000000000 65535 f\n")?;
    for number in 1..7 {
        writer.write(&format!("{:010} 00000 n\n", writer.offsets[number]))?;
    }
    writer.write(&format!("trailer\n<< /Size 7 /Root 1 0 R /Info 2 0 R\n>>\nstartxref\n{xref}\n%%EOF\n"))
}

struct StampPdfWriter<'a, 'b> {
    writer: &'a mut PdfWriter<'b>,
    physical_scale: Option<(f64, f64, f64)>,
}

impl StampPdfWriter<'_, '_> {
    fn format_point(&mut self, x: f64, y: f64) -> String {
        if let Some((sx, sy, src_h)) = self.physical_scale {
            let px = x * sx;
            let py = (src_h - y) * sy;
            format!("{} {}", stream_fixed_decimal(px, 3), stream_fixed_decimal(py, 3))
        } else {
            self.writer.formatter.point(x, y)
        }
    }
}

impl VectorWriter for StampPdfWriter<'_, '_> {
    type Error = VectorOutputError;
    fn accept_color(&mut self, color: &[u8; 4]) -> bool {
        color[3] > 10 && color[0] < 128 && color[1] < 128 && color[2] < 128
    }
    fn begin_shape(&mut self, _: &[u8; 4], _: bool) -> Result<(), Self::Error> {
        Ok(())
    }
    fn end_shape(&mut self, _: &[u8; 4], _: bool) -> Result<(), Self::Error> {
        self.writer.write("h\nf*\n")
    }
    fn line(&mut self, start: &FitNode, end: &FitNode, kind: u8) -> Result<(), Self::Error> {
        if kind == 2 {
            self.writer.write("h\n")?;
        }
        if kind != 0 {
            let point = self.format_point(start.x, start.y);
            self.writer.write(&format!("{point} m\n"))?;
        }
        let point = self.format_point(end.x, end.y);
        self.writer.write(&format!("{point} l\n"))
    }
    fn cubic(&mut self, curve: &[f64; 8], kind: u8, _: bool) -> Result<(), Self::Error> {
        if kind == 2 {
            self.writer.write("h\n")?;
        }
        if kind != 0 {
            let point = self.format_point(curve[0], curve[1]);
            self.writer.write(&format!("{point} m\n"))?;
        }
        for index in [2, 4, 6] {
            let point = self.format_point(curve[index], curve[index + 1]);
            self.writer.write(&format!("{point} "))?;
        }
        self.writer.write("c\n")
    }
}
pub fn serialize_pdf(input: &VectorOutputInput<'_>, output: &mut dyn TextOutput) -> Result<(), VectorOutputError> {
    let options = read_vector_output(input, "PDF")?;
    let mut writer = PdfWriter { output, formatter: ScaledOutputFormatter::new(&options), position: 0,
        offsets: [0; 9], used_alpha: [false; 256], alpha: 255, grouped: options.shape_mode == 2, thin: options.thin_stroke };
    writer.write("%PDF-1.4\n%\u{c7}\u{ec}\u{8f}\u{a2}\n")?;
    writer.object(5)?; writer.write("<</Length 6 0 R>>\nstream\n")?;
    let content_start = writer.position;
    writer.write("0.09375 w\n")?;
    walk_vector_output(input.geometry, &options, &mut writer)?;
    let content_length = writer.position - content_start + 1;
    writer.write("\nendstream\nendobj\n")?;
    writer.object(6)?; writer.write(&format!("{content_length}\nendobj\n"))?;
    writer.object(4)?;
    writer.write(&format!("<</Type/Page/MediaBox [0 0 {} {}]\n/Parent 3 0 R\n/Resources<</ProcSet[/PDF]\n/ExtGState 8 0 R\n>>\n/Contents 5 0 R\n>>\nendobj\n", options.width, options.height))?;
    writer.object(3)?; writer.write("<< /Type /Pages /Kids [\n4 0 R\n] /Count 1\n>>\nendobj\n")?;
    writer.object(1)?; writer.write("<</Type /Catalog /Pages 3 0 R\n>>\nendobj\n")?;
    writer.object(7)?; writer.write("<</Type/ExtGState\n/OPM 1>>endobj\n")?;
    writer.object(8)?; writer.write("<</R7\n7 0 R\n")?;
    for alpha in 0..256 { if writer.used_alpha[alpha] {
        let opacity = writer.formatter.component(alpha as u8);
        writer.write(&format!("/Vmt{alpha} <</CA {opacity}/ca {opacity}>>\n"))?;
    } }
    writer.write(">>endobj\n")?;
    writer.object(2)?; writer.write("<</Producer(OpenVector)     \n>>endobj\n")?;
    let xref = writer.position;
    writer.write("xref\n0 9\n0000000000 65535 f\n")?;
    for number in 1..9 { writer.write(&format!("{:010} 00000 n\n", writer.offsets[number]))?; }
    writer.write(&format!("trailer\n<< /Size 10 /Root 1 0 R /Info 2 0 R\n>>\nstartxref\n{xref}\n%%EOF\n"))
}
struct PdfWriter<'a> { output: &'a mut dyn TextOutput, formatter: ScaledOutputFormatter, position: usize,
    offsets: [usize; 9], used_alpha: [bool; 256], alpha: u8, grouped: bool, thin: bool }
impl PdfWriter<'_> {
    fn write(&mut self, text: &str) -> Result<(), VectorOutputError> {
        self.position += text.chars().count() + text.bytes().filter(|&byte| byte == b'\n').count();
        self.output.write(text, text.ends_with('\n'))
    }
    fn object(&mut self, number: usize) -> Result<(), VectorOutputError> { self.offsets[number] = self.position; self.write(&format!("{number} 0 obj\n")) }
    fn paint(&mut self) -> Result<(), VectorOutputError> { self.write(if self.thin { "b\n" } else { "f\n" }) }
}
impl VectorWriter for PdfWriter<'_> {
    type Error = VectorOutputError;
    fn progress(&mut self, percent: i32) -> Result<(), Self::Error> { self.output.progress(percent) }
    fn accept_color(&mut self, color: &[u8; 4]) -> bool { color[3] > 10 }
    fn end_group(&mut self, _: &[u8; 4]) -> Result<(), Self::Error> { self.paint() }
    fn begin_shape(&mut self, color: &[u8; 4], _: bool) -> Result<(), Self::Error> {
        let rgb = format!("{} {} {}", self.formatter.component(color[2]), self.formatter.component(color[1]), self.formatter.component(color[0]));
        self.write(&format!("{rgb} RG\n{rgb} rg\n"))?;
        if color[3] != self.alpha { self.alpha = color[3]; self.used_alpha[self.alpha as usize] = true; self.write(&format!("/Vmt{} gs\n", self.alpha))?; }
        Ok(())
    }
    fn end_shape(&mut self, _: &[u8; 4], _: bool) -> Result<(), Self::Error> { if self.grouped { Ok(()) } else { self.paint() } }
    fn line(&mut self, start: &FitNode, end: &FitNode, kind: u8) -> Result<(), Self::Error> {
        if kind != 0 { let point = self.formatter.point(start.x, start.y); self.write(&format!("{point} m\n"))?; }
        let point = self.formatter.point(end.x, end.y); self.write(&format!("{point} l\n"))
    }
    fn cubic(&mut self, curve: &[f64; 8], kind: u8, _: bool) -> Result<(), Self::Error> {
        if kind != 0 { let point = self.formatter.point(curve[0], curve[1]); self.write(&format!("{point} m\n"))?; }
        for index in [2, 4, 6] { let point = self.formatter.point(curve[index], curve[index + 1]); self.write(&format!("{point} "))?; }
        self.write("c\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::potrace::{trace_binary_potrace, PotraceConfig};

    #[test]
    fn export_stamp_pdf_emits_evenodd_black_paths_without_white_fill() {
        let w = 24usize;
        let h = 24usize;
        let mut mask = vec![false; w * h];
        for y in 4..20 {
            for x in 4..20 {
                if !(8..16).contains(&x) || !(8..16).contains(&y) {
                    mask[y * w + x] = true;
                }
            }
        }
        let geometry = trace_binary_potrace(w, h, &mask, PotraceConfig::default()).unwrap();
        let bytes = export_stamp_pdf(&VectorOutputInput::new(&geometry, w as i64, h as i64)).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.starts_with("%PDF-1.4"));
        assert!(text.contains("/Producer(StampVector)"));
        assert!(text.contains("0 0 0 rg"));
        assert!(text.contains("f*"));
        assert!(!text.contains("1 1 1 rg"), "stamp PDF must keep holes transparent without white fill");
        assert!(text.contains("%%EOF"));
    }

    #[test]
    fn export_stamp_pdf_physical_size_scales_mediabox_and_coordinates() {
        let w = 120usize;
        let h = 120usize;
        let mut mask = vec![false; w * h];
        for y in 20..100 {
            for x in 20..100 {
                mask[y * w + x] = true;
            }
        }
        let geometry = trace_binary_potrace(w, h, &mask, PotraceConfig::default()).unwrap();
        let w_43mm_pt = 43.0 * 72.0 / 25.4; // ~121.8898 pt
        let bytes = export_stamp_pdf_with_physical_size(
            &VectorOutputInput::new(&geometry, 1463, 1463),
            [0, 0, 0],
            Some((w_43mm_pt, w_43mm_pt)),
        )
        .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("/MediaBox [0 0 121.8898 121.8898]"), "expected 43mm MediaBox in pt, got: {text}");
        assert!(!text.contains("/MediaBox [0 0 1463 1463]"));
    }
}
