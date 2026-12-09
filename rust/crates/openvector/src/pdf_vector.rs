//! Pure-Rust vector PDF importer: parses PDF paths, strokes, fills, transforms,
//! and Form XObjects, stitches unclosed segments, expands strokes, and merges all
//! shapes via planar boolean union into a single closed [`FittedGeometry`].

use crate::contour_fitting::{FitRegion, FittedEdge, FittedGeometry};
use crate::fitting::FitNode;
use crate::stamp_trace::{render_stamp_vector_bgra_with_color, BinaryImage};
use flate2::read::{DeflateDecoder, ZlibDecoder};
use std::collections::{HashMap, HashSet};
use std::io::Read;

/// Summary statistics returned alongside the imported vector geometry.
#[derive(Clone, Debug, PartialEq)]
pub struct PdfVectorImport {
    pub width: usize,
    pub height: usize,
    pub page_width_pt: f64,
    pub page_height_pt: f64,
    pub geometry: FittedGeometry,
    pub binary: BinaryImage,
    pub raw_path_ops: usize,
    pub stitched_joins: usize,
    pub region_count: usize,
    pub has_text_operators: bool,
    pub has_raster_images: bool,
}

#[derive(Clone, Debug)]
enum PdfVal {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Name(String),
    Str(Vec<u8>),
    Array(Vec<PdfVal>),
    Dict(Vec<(String, PdfVal)>),
    Ref(u32, u16),
    Stream(Vec<(String, PdfVal)>, Vec<u8>),
}

impl PdfVal {
    fn as_dict(&self) -> Option<&[(String, PdfVal)]> {
        match self {
            PdfVal::Dict(d) | PdfVal::Stream(d, _) => Some(d),
            _ => None,
        }
    }
    fn get<'a>(&'a self, key: &str) -> Option<&'a PdfVal> {
        self.as_dict()?.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
    }
    fn as_i64(&self) -> Option<i64> {
        match self {
            PdfVal::Int(i) => Some(*i),
            PdfVal::Real(r) => Some(r.round() as i64),
            _ => None,
        }
    }
    fn as_f64(&self) -> Option<f64> {
        match self {
            PdfVal::Int(i) => Some(*i as f64),
            PdfVal::Real(r) => Some(*r),
            _ => None,
        }
    }
    fn as_name(&self) -> Option<&str> {
        match self {
            PdfVal::Name(s) => Some(s),
            _ => None,
        }
    }
    fn as_array(&self) -> Option<&[PdfVal]> {
        match self {
            PdfVal::Array(a) => Some(a),
            _ => None,
        }
    }
}

struct PdfDoc {
    objects: HashMap<u32, PdfVal>,
    root_ref: Option<u32>,
}

impl PdfDoc {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        let mut objects: HashMap<u32, PdfVal> = HashMap::new();
        let mut root_ref: Option<u32> = None;

        // 1. Scan all top-level indirect objects (`N G obj ... endobj`).
        let mut i = 0usize;
        while i < bytes.len() {
            if let Some((num, _gen, body_start)) = try_parse_obj_header(bytes, i) {
                let mut pos = body_start;
                if let Some((val, next_pos)) = parse_pdf_value(bytes, pos) {
                    let after_ws = skip_ws_and_comments(bytes, next_pos);
                    let final_val = if starts_with_keyword(bytes, after_ws, b"stream") {
                        if let PdfVal::Dict(dict) = val {
                            let st_start = advance_past_stream_keyword(bytes, after_ws + 6);
                            let len_hint = dict
                                .iter()
                                .rev()
                                .find(|(k, _)| k == "Length")
                                .and_then(|(_, v)| v.as_i64())
                                .and_then(|n| if n >= 0 { Some(n as usize) } else { None });
                            let (raw_stream, end_pos) = slice_stream_data(bytes, st_start, len_hint);
                            pos = end_pos;
                            PdfVal::Stream(dict, raw_stream.to_vec())
                        } else {
                            pos = after_ws;
                            val
                        }
                    } else {
                        pos = after_ws;
                        val
                    };
                    if let Some(PdfVal::Name(tp)) = final_val.get("Type") {
                        if tp == "Catalog" {
                            root_ref = Some(num);
                        } else if tp == "XRef" {
                            if let Some(PdfVal::Ref(r, _)) = final_val.get("Root") {
                                root_ref = Some(*r);
                            }
                        }
                    }
                    objects.insert(num, final_val);
                    i = pos;
                    continue;
                }
            }
            // Check trailer dictionary for `/Root`
            if starts_with_keyword(bytes, i, b"trailer") {
                let after = skip_ws_and_comments(bytes, i + 7);
                if let Some((val, next_pos)) = parse_pdf_value(bytes, after) {
                    if let Some(PdfVal::Ref(r, _)) = val.get("Root") {
                        root_ref = Some(*r);
                    }
                    i = next_pos;
                    continue;
                }
            }
            i += 1;
        }

        // 2. Unpack compressed `/Type /ObjStm` object streams (PDF 1.5+, Figma/Chromium).
        let objstm_nums: Vec<u32> = objects
            .iter()
            .filter_map(|(&num, v)| {
                if let PdfVal::Stream(_, _) = v {
                    if v.get("Type").and_then(PdfVal::as_name) == Some("ObjStm") {
                        return Some(num);
                    }
                }
                None
            })
            .collect();
        for num in objstm_nums {
            if let Some(val) = objects.get(&num).cloned() {
                if let Ok(inner) = decode_obj_stream(&val, &objects) {
                    for (sub_num, sub_val) in inner {
                        if sub_val.get("Type").and_then(PdfVal::as_name) == Some("Catalog") && root_ref.is_none() {
                            root_ref = Some(sub_num);
                        }
                        objects.entry(sub_num).or_insert(sub_val);
                    }
                }
            }
        }

        Ok(Self { objects, root_ref })
    }

    fn resolve<'a>(&'a self, val: &'a PdfVal) -> Option<&'a PdfVal> {
        let mut cur = val;
        for _ in 0..12 {
            match cur {
                PdfVal::Ref(num, _) => cur = self.objects.get(num)?,
                _ => return Some(cur),
            }
        }
        Some(cur)
    }

    fn dict_get<'a>(&'a self, dict: &'a PdfVal, key: &str) -> Option<&'a PdfVal> {
        let raw = dict.get(key)?;
        self.resolve(raw)
    }

    fn page_count_and_collect(&self) -> Result<Vec<PageEntry>, String> {
        let root = self
            .root_ref
            .and_then(|r| self.objects.get(&r))
            .or_else(|| {
                self.objects
                    .values()
                    .find(|v| v.get("Type").and_then(PdfVal::as_name) == Some("Catalog"))
            })
            .ok_or_else(|| "Не найден корневой каталог страниц PDF (/Catalog).".to_string())?;
        let pages_root = self
            .dict_get(root, "Pages")
            .ok_or_else(|| "В PDF отсутствует дерево страниц (/Pages).".to_string())?;

        let mut pages = Vec::new();
        self.collect_pages_rec(pages_root, [0.0, 0.0, 595.0, 842.0], None, &mut pages, 0);
        if pages.is_empty() {
            return Err("В PDF не найдено ни одной страницы.".into());
        }
        Ok(pages)
    }

    fn collect_pages_rec(
        &self,
        node: &PdfVal,
        inherited_box: [f64; 4],
        inherited_res: Option<PdfVal>,
        out: &mut Vec<PageEntry>,
        depth: usize,
    ) {
        if depth > 32 {
            return;
        }
        let media_box = self
            .dict_get(node, "MediaBox")
            .and_then(|v| parse_box(self, v))
            .unwrap_or(inherited_box);
        let crop_box = self
            .dict_get(node, "CropBox")
            .and_then(|v| parse_box(self, v))
            .unwrap_or(media_box);
        let res = self.dict_get(node, "Resources").cloned().or(inherited_res);
        let tp = node.get("Type").and_then(PdfVal::as_name);

        if tp == Some("Pages") || node.get("Kids").is_some() {
            if let Some(PdfVal::Array(kids)) = self.dict_get(node, "Kids") {
                for k in kids {
                    if let Some(child) = self.resolve(k) {
                        self.collect_pages_rec(child, media_box, res.clone(), out, depth + 1);
                    }
                }
            }
        } else {
            out.push(PageEntry {
                page_val: node.clone(),
                box_pt: crop_box,
                resources: res,
            });
        }
    }

    fn decode_stream(&self, stream_val: &PdfVal) -> Result<Vec<u8>, String> {
        let PdfVal::Stream(dict, raw) = stream_val else {
            return Err("Ожидался поток PDF.".into());
        };
        let mut filters: Vec<String> = Vec::new();
        if let Some(fval) = dict.iter().rev().find(|(k, _)| k == "Filter").map(|(_, v)| v) {
            if let Some(resolved) = self.resolve(fval) {
                match resolved {
                    PdfVal::Name(n) => filters.push(n.clone()),
                    PdfVal::Array(arr) => {
                        for item in arr {
                            if let Some(PdfVal::Name(n)) = self.resolve(item) {
                                filters.push(n.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut data = raw.clone();
        let decode_parms = self.dict_get(stream_val, "DecodeParms").cloned();

        for flt in &filters {
            match flt.as_str() {
                "ASCIIHexDecode" | "AHx" => {
                    data = decode_ascii_hex(&data);
                }
                "ASCII85Decode" | "A85" => {
                    data = decode_ascii85(&data)?;
                }
                "FlateDecode" | "Fl" => {
                    data = decompress_flate(&data)?;
                    if let Some(ref dp) = decode_parms {
                        let predictor = self.dict_get(dp, "Predictor").and_then(PdfVal::as_i64).unwrap_or(1);
                        if predictor >= 10 {
                            let columns = self.dict_get(dp, "Columns").and_then(PdfVal::as_i64).unwrap_or(1).max(1) as usize;
                            let colors = self.dict_get(dp, "Colors").and_then(PdfVal::as_i64).unwrap_or(1).max(1) as usize;
                            let bpc = self.dict_get(dp, "BitsPerComponent").and_then(PdfVal::as_i64).unwrap_or(8).max(1) as usize;
                            data = undo_png_predictor(&data, columns, colors, bpc)?;
                        }
                    }
                }
                _ => {
                    return Err(format!("Неподдерживаемый фильтр сжатия потока PDF: /{flt}"));
                }
            }
        }
        Ok(data)
    }
}

struct PageEntry {
    page_val: PdfVal,
    box_pt: [f64; 4],
    resources: Option<PdfVal>,
}

fn parse_box(doc: &PdfDoc, val: &PdfVal) -> Option<[f64; 4]> {
    let arr = val.as_array()?;
    if arr.len() < 4 {
        return None;
    }
    let x0 = doc.resolve(&arr[0])?.as_f64()?;
    let y0 = doc.resolve(&arr[1])?.as_f64()?;
    let x1 = doc.resolve(&arr[2])?.as_f64()?;
    let y1 = doc.resolve(&arr[3])?.as_f64()?;
    let min_x = x0.min(x1);
    let max_x = x0.max(x1);
    let min_y = y0.min(y1);
    let max_y = y0.max(y1);
    if max_x - min_x > 0.1 && max_y - min_y > 0.1 {
        Some([min_x, min_y, max_x, max_y])
    } else {
        None
    }
}

fn decode_obj_stream(stream_val: &PdfVal, objects: &HashMap<u32, PdfVal>) -> Result<Vec<(u32, PdfVal)>, String> {
    let dummy_doc = PdfDoc { objects: objects.clone(), root_ref: None };
    let data = dummy_doc.decode_stream(stream_val)?;
    let n = stream_val.get("N").and_then(PdfVal::as_i64).unwrap_or(0).max(0) as usize;
    let first = stream_val.get("First").and_then(PdfVal::as_i64).unwrap_or(0).max(0) as usize;
    if first > data.len() {
        return Ok(Vec::new());
    }
    let header_str = String::from_utf8_lossy(&data[..first]);
    let nums: Vec<usize> = header_str
        .split_whitespace()
        .filter_map(|s| s.parse::<usize>().ok())
        .collect();
    let mut out = Vec::new();
    for pair in nums.chunks_exact(2).take(n) {
        let obj_num = pair[0] as u32;
        let rel_off = pair[1];
        let start = first + rel_off;
        if start < data.len() {
            if let Some((v, _)) = parse_pdf_value(&data, start) {
                out.push((obj_num, v));
            }
        }
    }
    Ok(out)
}

fn decompress_flate(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut z = ZlibDecoder::new(raw);
    if z.read_to_end(&mut out).is_ok() && !out.is_empty() {
        return Ok(out);
    }
    out.clear();
    let mut d = DeflateDecoder::new(raw);
    if d.read_to_end(&mut out).is_ok() {
        return Ok(out);
    }
    // Retry skipping possible leading whitespace
    let trimmed = raw.iter().position(|b| !b.is_ascii_whitespace()).map_or(raw, |i| &raw[i..]);
    let mut z2 = ZlibDecoder::new(trimmed);
    z2.read_to_end(&mut out)
        .map_err(|e| format!("Ошибка распаковки FlateDecode: {e}"))?;
    Ok(out)
}

fn undo_png_predictor(data: &[u8], columns: usize, colors: usize, bpc: usize) -> Result<Vec<u8>, String> {
    let bpp = (colors * bpc).div_ceil(8).max(1);
    let row_bytes = (columns * colors * bpc).div_ceil(8);
    let stride = row_bytes + 1;
    if stride <= 1 || data.is_empty() {
        return Ok(data.to_vec());
    }
    let rows = data.len() / stride;
    let mut out = Vec::with_capacity(rows * row_bytes);
    let mut prev = vec![0u8; row_bytes];
    for r in 0..rows {
        let filter = data[r * stride];
        let src = &data[r * stride + 1..(r + 1) * stride];
        let mut cur = vec![0u8; row_bytes];
        for i in 0..row_bytes {
            let left = if i >= bpp { cur[i - bpp] } else { 0 };
            let up = prev[i];
            let up_left = if i >= bpp { prev[i - bpp] } else { 0 };
            let recon = match filter {
                0 => src[i],
                1 => src[i].wrapping_add(left),
                2 => src[i].wrapping_add(up),
                3 => src[i].wrapping_add((((left as u16) + (up as u16)) / 2) as u8),
                4 => {
                    let a = left as i32;
                    let b = up as i32;
                    let c = up_left as i32;
                    let p = a + b - c;
                    let pa = (p - a).abs();
                    let pb = (p - b).abs();
                    let pc = (p - c).abs();
                    let pr = if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    } as u8;
                    src[i].wrapping_add(pr)
                }
                _ => src[i],
            };
            cur[i] = recon;
        }
        out.extend_from_slice(&cur);
        prev = cur;
    }
    Ok(out)
}

fn decode_ascii_hex(raw: &[u8]) -> Vec<u8> {
    let mut nibbles = Vec::new();
    for &b in raw {
        if b == b'>' {
            break;
        }
        if let Some(d) = match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        } {
            nibbles.push(d);
        }
    }
    let mut out = Vec::with_capacity(nibbles.len().div_ceil(2));
    let mut idx = 0;
    while idx < nibbles.len() {
        let hi = nibbles[idx];
        let lo = nibbles.get(idx + 1).copied().unwrap_or(0);
        out.push((hi << 4) | lo);
        idx += 2;
    }
    out
}

fn decode_ascii85(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut group = [0u32; 5];
    let mut count = 0usize;
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        i += 1;
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'~' {
            break;
        }
        if b == b'z' && count == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            continue;
        }
        group[count] = (b - b'!') as u32;
        count += 1;
        if count == 5 {
            let mut val: u64 = 0;
            for g in &group {
                val = val * 85 + (*g as u64);
            }
            out.extend_from_slice(&(val as u32).to_be_bytes());
            count = 0;
        }
    }
    if count >= 2 {
        for g in group.iter_mut().skip(count) {
            *g = 84;
        }
        let mut val: u64 = 0;
        for g in &group {
            val = val * 85 + (*g as u64);
        }
        let bytes = (val as u32).to_be_bytes();
        out.extend_from_slice(&bytes[..(count - 1)]);
    }
    Ok(out)
}

fn skip_ws_and_comments(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() {
        let b = bytes[pos];
        if b.is_ascii_whitespace() || b == 0 {
            pos += 1;
        } else if b == b'%' {
            while pos < bytes.len() && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
                pos += 1;
            }
        } else {
            break;
        }
    }
    pos
}

fn starts_with_keyword(bytes: &[u8], pos: usize, kw: &[u8]) -> bool {
    if pos + kw.len() > bytes.len() || &bytes[pos..pos + kw.len()] != kw {
        return false;
    }
    let before_ok = pos == 0 || is_delimiter_or_ws(bytes[pos - 1]);
    let after_ok = pos + kw.len() == bytes.len() || is_delimiter_or_ws(bytes[pos + kw.len()]);
    before_ok && after_ok
}

fn is_delimiter_or_ws(b: u8) -> bool {
    b.is_ascii_whitespace()
        || b == 0
        || matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

fn try_parse_obj_header(bytes: &[u8], pos: usize) -> Option<(u32, u16, usize)> {
    if pos > 0 && !is_delimiter_or_ws(bytes[pos - 1]) {
        return None;
    }
    if !bytes.get(pos)?.is_ascii_digit() {
        return None;
    }
    let mut p = pos;
    while p < bytes.len() && bytes[p].is_ascii_digit() {
        p += 1;
    }
    if p - pos > 9 {
        return None;
    }
    let num: u32 = std::str::from_utf8(&bytes[pos..p]).ok()?.parse().ok()?;
    let p2 = skip_ws_and_comments(bytes, p);
    if p2 == p || !bytes.get(p2)?.is_ascii_digit() {
        return None;
    }
    let mut p3 = p2;
    while p3 < bytes.len() && bytes[p3].is_ascii_digit() {
        p3 += 1;
    }
    if p3 - p2 > 5 {
        return None;
    }
    let obj_gen: u16 = std::str::from_utf8(&bytes[p2..p3]).ok()?.parse().ok()?;
    let p4 = skip_ws_and_comments(bytes, p3);
    if p4 == p3 || !starts_with_keyword(bytes, p4, b"obj") {
        return None;
    }
    Some((num, obj_gen, skip_ws_and_comments(bytes, p4 + 3)))
}

fn advance_past_stream_keyword(bytes: &[u8], mut pos: usize) -> usize {
    if bytes.get(pos) == Some(&b'\r') {
        pos += 1;
    }
    if bytes.get(pos) == Some(&b'\n') {
        pos += 1;
    }
    pos
}

fn slice_stream_data<'a>(bytes: &'a [u8], st_start: usize, len_hint: Option<usize>) -> (&'a [u8], usize) {
    if let Some(len) = len_hint {
        if let Some(end) = st_start.checked_add(len) {
            if end <= bytes.len() {
                let after = skip_ws_and_comments(bytes, end);
                if starts_with_keyword(bytes, after, b"endstream") {
                    return (&bytes[st_start..end], after + 9);
                }
            }
        }
    }
    // Fallback scan for `endstream`
    let mut p = st_start;
    while p + 9 <= bytes.len() {
        if &bytes[p..p + 9] == b"endstream" {
            let mut trim = p;
            if trim > st_start && bytes[trim - 1] == b'\n' {
                trim -= 1;
            }
            if trim > st_start && bytes[trim - 1] == b'\r' {
                trim -= 1;
            }
            return (&bytes[st_start..trim], p + 9);
        }
        p += 1;
    }
    (&bytes[st_start..], bytes.len())
}

fn parse_pdf_value(bytes: &[u8], start: usize) -> Option<(PdfVal, usize)> {
    let pos = skip_ws_and_comments(bytes, start);
    let b = *bytes.get(pos)?;
    match b {
        b'<' if bytes.get(pos + 1) == Some(&b'<') => {
            let mut p = pos + 2;
            let mut entries = Vec::new();
            loop {
                p = skip_ws_and_comments(bytes, p);
                if p + 1 < bytes.len() && bytes[p] == b'>' && bytes[p + 1] == b'>' {
                    return Some((PdfVal::Dict(entries), p + 2));
                }
                let (k, np) = parse_pdf_value(bytes, p)?;
                let key = match k {
                    PdfVal::Name(n) => n,
                    _ => return None,
                };
                let (v, np2) = parse_pdf_value(bytes, np)?;
                entries.push((key, v));
                p = np2;
            }
        }
        b'<' => {
            let mut p = pos + 1;
            while p < bytes.len() && bytes[p] != b'>' {
                p += 1;
            }
            let raw = decode_ascii_hex(&bytes[pos + 1..p]);
            Some((PdfVal::Str(raw), (p + 1).min(bytes.len())))
        }
        b'(' => {
            let (s, np) = parse_literal_string(bytes, pos + 1);
            Some((PdfVal::Str(s), np))
        }
        b'[' => {
            let mut p = pos + 1;
            let mut items = Vec::new();
            loop {
                p = skip_ws_and_comments(bytes, p);
                if p >= bytes.len() {
                    break;
                }
                if bytes[p] == b']' {
                    return Some((PdfVal::Array(items), p + 1));
                }
                if let Some((v, np)) = parse_pdf_value(bytes, p) {
                    items.push(v);
                    p = np;
                } else {
                    break;
                }
            }
            Some((PdfVal::Array(items), p))
        }
        b'/' => {
            let mut p = pos + 1;
            let mut name = String::new();
            while p < bytes.len() && !is_delimiter_or_ws(bytes[p]) {
                if bytes[p] == b'#' && p + 2 < bytes.len() {
                    if let Ok(hex) = std::str::from_utf8(&bytes[p + 1..p + 3]) {
                        if let Ok(byte) = u8::from_str_radix(hex, 16) {
                            name.push(byte as char);
                            p += 3;
                            continue;
                        }
                    }
                }
                name.push(bytes[p] as char);
                p += 1;
            }
            Some((PdfVal::Name(name), p))
        }
        b't' if starts_with_keyword(bytes, pos, b"true") => Some((PdfVal::Bool(true), pos + 4)),
        b'f' if starts_with_keyword(bytes, pos, b"false") => Some((PdfVal::Bool(false), pos + 5)),
        b'n' if starts_with_keyword(bytes, pos, b"null") => Some((PdfVal::Null, pos + 4)),
        _ => {
            let mut p = pos;
            while p < bytes.len() && !is_delimiter_or_ws(bytes[p]) {
                p += 1;
            }
            if p == pos {
                return None;
            }
            let tok = std::str::from_utf8(&bytes[pos..p]).ok()?;
            if let Ok(i) = tok.parse::<i64>() {
                // Check for indirect ref `N G R`
                let p_g = skip_ws_and_comments(bytes, p);
                if let Some((PdfVal::Int(g), p_r)) = parse_plain_int(bytes, p_g) {
                    let p_kw = skip_ws_and_comments(bytes, p_r);
                    if bytes.get(p_kw) == Some(&b'R')
                        && (p_kw + 1 >= bytes.len() || is_delimiter_or_ws(bytes[p_kw + 1]))
                        && i >= 0
                        && g >= 0
                    {
                        return Some((PdfVal::Ref(i as u32, g as u16), p_kw + 1));
                    }
                }
                return Some((PdfVal::Int(i), p));
            }
            if let Ok(f) = tok.parse::<f64>() {
                return Some((PdfVal::Real(f), p));
            }
            Some((PdfVal::Name(tok.to_owned()), p))
        }
    }
}

fn parse_plain_int(bytes: &[u8], pos: usize) -> Option<(PdfVal, usize)> {
    let mut p = pos;
    while p < bytes.len() && bytes[p].is_ascii_digit() {
        p += 1;
    }
    if p == pos {
        return None;
    }
    let tok = std::str::from_utf8(&bytes[pos..p]).ok()?;
    let v = tok.parse::<i64>().ok()?;
    Some((PdfVal::Int(v), p))
}

fn parse_literal_string(bytes: &[u8], mut p: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut depth = 1i32;
    while p < bytes.len() && depth > 0 {
        let b = bytes[p];
        p += 1;
        match b {
            b'(' => {
                depth += 1;
                out.push(b);
            }
            b')' => {
                depth -= 1;
                if depth > 0 {
                    out.push(b);
                }
            }
            b'\\' if p < bytes.len() => {
                let esc = bytes[p];
                p += 1;
                match esc {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'\r' => {
                        if bytes.get(p) == Some(&b'\n') {
                            p += 1;
                        }
                    }
                    b'\n' => {}
                    b'0'..=b'7' => {
                        let mut val = esc - b'0';
                        for _ in 0..2 {
                            if let Some(&d @ b'0'..=b'7') = bytes.get(p) {
                                val = val * 8 + (d - b'0');
                                p += 1;
                            } else {
                                break;
                            }
                        }
                        out.push(val);
                    }
                    _ => out.push(esc),
                }
            }
            _ => out.push(b),
        }
    }
    (out, p)
}

// ============================================================================
// Content Stream Tokenization & Vector Path Extraction
// ============================================================================

#[derive(Clone, Debug)]
enum CsTok {
    Num(f64),
    Name(String),
    Array(Vec<CsTok>),
    Dict(Vec<(String, CsTok)>),
    Op(String),
}

fn tokenize_content_stream(bytes: &[u8]) -> Vec<CsTok> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p < bytes.len() {
        p = skip_ws_and_comments(bytes, p);
        if p >= bytes.len() {
            break;
        }
        let b = bytes[p];
        match b {
            b'(' => {
                let (_, np) = parse_literal_string(bytes, p + 1);
                p = np;
            }
            b'<' if bytes.get(p + 1) == Some(&b'<') => {
                if let Some((PdfVal::Dict(entries), np)) = parse_pdf_value(bytes, p) {
                    let converted = entries
                        .into_iter()
                        .map(|(k, v)| (k, pdf_val_to_cs(v)))
                        .collect();
                    out.push(CsTok::Dict(converted));
                    p = np;
                } else {
                    p += 2;
                }
            }
            b'<' => {
                while p < bytes.len() && bytes[p] != b'>' {
                    p += 1;
                }
                p = (p + 1).min(bytes.len());
            }
            b'[' => {
                if let Some((PdfVal::Array(items), np)) = parse_pdf_value(bytes, p) {
                    out.push(CsTok::Array(items.into_iter().map(pdf_val_to_cs).collect()));
                    p = np;
                } else {
                    p += 1;
                }
            }
            b'/' => {
                if let Some((PdfVal::Name(n), np)) = parse_pdf_value(bytes, p) {
                    out.push(CsTok::Name(n));
                    p = np;
                } else {
                    p += 1;
                }
            }
            _ => {
                let start = p;
                while p < bytes.len() && !is_delimiter_or_ws(bytes[p]) {
                    p += 1;
                }
                if p == start {
                    p += 1;
                    continue;
                }
                let s = String::from_utf8_lossy(&bytes[start..p]);
                if let Ok(num) = s.parse::<f64>() {
                    out.push(CsTok::Num(num));
                } else {
                    if s == "BI" {
                        // Skip inline image payload until `EI`
                        let mut q = p;
                        while q < bytes.len() {
                            if starts_with_keyword(bytes, q, b"EI") {
                                p = q + 2;
                                break;
                            }
                            q += 1;
                        }
                        out.push(CsTok::Op("BI".into()));
                        continue;
                    }
                    out.push(CsTok::Op(s.into_owned()));
                }
            }
        }
    }
    out
}

fn pdf_val_to_cs(v: PdfVal) -> CsTok {
    match v {
        PdfVal::Int(i) => CsTok::Num(i as f64),
        PdfVal::Real(r) => CsTok::Num(r),
        PdfVal::Name(n) => CsTok::Name(n),
        PdfVal::Array(a) => CsTok::Array(a.into_iter().map(pdf_val_to_cs).collect()),
        PdfVal::Dict(d) => CsTok::Dict(d.into_iter().map(|(k, v)| (k, pdf_val_to_cs(v))).collect()),
        _ => CsTok::Num(0.0),
    }
}

#[derive(Clone, Debug)]
enum PdfSeg {
    Line([f64; 2]),
    Cubic([f64; 2], [f64; 2], [f64; 2]),
}

#[derive(Clone, Debug)]
struct PdfSubpath {
    start: [f64; 2],
    segs: Vec<PdfSeg>,
    closed: bool,
}

#[derive(Clone, Debug)]
struct ClipMask {
    polygons: Vec<Vec<[f64; 2]>>,
    rule: PaintRule,
    bbox: [f64; 4],
}

#[derive(Clone, Debug)]
struct GState {
    ctm: [f64; 6],
    line_width: f64,
    line_cap: u8,
    line_join: u8,
    miter_limit: f64,
    fill_is_white: bool,
    stroke_is_white: bool,
    fill_is_subtractive_tint: bool,
    stroke_is_subtractive_tint: bool,
    fill_alpha: f64,
    stroke_alpha: f64,
    clips: Vec<ClipMask>,
    dash: Option<()>,
}

impl Default for GState {
    fn default() -> Self {
        Self {
            ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            line_width: 1.0,
            line_cap: 0,
            line_join: 0,
            miter_limit: 10.0,
            fill_is_white: false,
            stroke_is_white: false,
            fill_is_subtractive_tint: false,
            stroke_is_subtractive_tint: false,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            clips: Vec::new(),
            dash: None,
        }
    }
}

fn mul_matrix(a: [f64; 6], b: [f64; 6]) -> [f64; 6] {
    [
        b[0] * a[0] + b[1] * a[2],
        b[0] * a[1] + b[1] * a[3],
        b[2] * a[0] + b[3] * a[2],
        b[2] * a[1] + b[3] * a[3],
        b[4] * a[0] + b[5] * a[2] + a[4],
        b[4] * a[1] + b[5] * a[3] + a[5],
    ]
}

fn transform_pt(m: [f64; 6], x: f64, y: f64) -> [f64; 2] {
    [m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]]
}

fn ctm_scale_avg(m: [f64; 6]) -> f64 {
    let sx = m[0].hypot(m[1]);
    let sy = m[2].hypot(m[3]);
    let avg = (sx + sy) * 0.5;
    if avg.is_finite() && avg > 1e-6 { avg } else { 1.0 }
}

fn rgb_is_white(r: f64, g: f64, b: f64) -> bool {
    let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    lum >= 0.96
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PaintRule {
    NonZero,
    EvenOdd,
}

#[derive(Clone)]
struct PaintLayer {
    polygons: Vec<Vec<[f64; 2]>>,
    rule: PaintRule,
    is_white: bool,
    bbox: [f64; 4],
    clips: Vec<ClipMask>,
}

enum RecordedOp {
    Fill { subpaths: Vec<Vec<[f64; 2]>>, rule: PaintRule, is_white: bool, clips: Vec<ClipMask> },
    Stroke { subpaths: Vec<PdfSubpath>, width_px: f64, cap: u8, join: u8, miter: f64, is_white: bool, clips: Vec<ClipMask> },
}

struct StreamCollector<'a> {
    doc: &'a PdfDoc,
    ops: Vec<RecordedOp>,
    raw_path_ops: usize,
    has_text_operators: bool,
    has_raster_images: bool,
    page_area_px: f64,
}

impl<'a> StreamCollector<'a> {
    fn is_subtractive_colorspace(&self, resources: Option<&PdfVal>, cs_name: &str) -> bool {
        if cs_name == "DeviceCMYK" {
            return true;
        }
        let Some(res) = resources else {
            return false;
        };
        let Some(cs_dict) = self.doc.dict_get(res, "ColorSpace") else {
            return false;
        };
        let Some(cs_val) = self.doc.dict_get(cs_dict, cs_name) else {
            return false;
        };
        if let Some(arr) = cs_val.as_array() {
            if let Some(first) = arr.first().and_then(|v| self.doc.resolve(v)).and_then(PdfVal::as_name) {
                return matches!(first, "Separation" | "DeviceN" | "DeviceCMYK");
            }
        }
        false
    }

    fn run_stream(&mut self, stream_bytes: &[u8], resources: Option<&PdfVal>, mut state: GState, depth: usize) {
        if depth > 16 {
            return;
        }
        let tokens = tokenize_content_stream(stream_bytes);
        let mut stack: Vec<GState> = Vec::new();
        let mut operands: Vec<CsTok> = Vec::new();
        let mut subpaths: Vec<PdfSubpath> = Vec::new();
        let mut cur_pt: Option<[f64; 2]> = None;
        let mut pending_clip: Option<PaintRule> = None;

        for tok in tokens {
            match tok {
                CsTok::Op(op) => {
                    match op.as_str() {
                        "q" => stack.push(state.clone()),
                        "Q" => {
                            if let Some(prev) = stack.pop() {
                                state = prev;
                            }
                        }
                        "cm" => {
                            if operands.len() >= 6 {
                                let n = operands.len();
                                if let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) = (
                                    tok_num(&operands[n - 6]),
                                    tok_num(&operands[n - 5]),
                                    tok_num(&operands[n - 4]),
                                    tok_num(&operands[n - 3]),
                                    tok_num(&operands[n - 2]),
                                    tok_num(&operands[n - 1]),
                                ) {
                                    state.ctm = mul_matrix(state.ctm, [a, b, c, d, e, f]);
                                }
                            }
                        }
                        "w" => {
                            if let Some(lw) = operands.last().and_then(tok_num) {
                                state.line_width = lw.abs();
                            }
                        }
                        "J" => {
                            if let Some(c) = operands.last().and_then(tok_num) {
                                state.line_cap = c.round().clamp(0.0, 2.0) as u8;
                            }
                        }
                        "j" => {
                            if let Some(j) = operands.last().and_then(tok_num) {
                                state.line_join = j.round().clamp(0.0, 2.0) as u8;
                            }
                        }
                        "M" => {
                            if let Some(ml) = operands.last().and_then(tok_num) {
                                state.miter_limit = ml.max(1.0);
                            }
                        }
                        "d" => {
                            let _ = state.dash;
                        }
                        "g" => {
                            if let Some(g) = operands.last().and_then(tok_num) {
                                state.fill_is_white = rgb_is_white(g, g, g);
                            }
                        }
                        "G" => {
                            if let Some(g) = operands.last().and_then(tok_num) {
                                state.stroke_is_white = rgb_is_white(g, g, g);
                            }
                        }
                        "rg" => {
                            if operands.len() >= 3 {
                                let n = operands.len();
                                if let (Some(r), Some(g), Some(b)) =
                                    (tok_num(&operands[n - 3]), tok_num(&operands[n - 2]), tok_num(&operands[n - 1]))
                                {
                                    state.fill_is_white = rgb_is_white(r, g, b);
                                }
                            }
                        }
                        "RG" => {
                            if operands.len() >= 3 {
                                let n = operands.len();
                                if let (Some(r), Some(g), Some(b)) =
                                    (tok_num(&operands[n - 3]), tok_num(&operands[n - 2]), tok_num(&operands[n - 1]))
                                {
                                    state.stroke_is_white = rgb_is_white(r, g, b);
                                }
                            }
                        }
                        "k" => {
                            if operands.len() >= 4 {
                                let n = operands.len();
                                if let (Some(c), Some(m), Some(y), Some(k)) = (
                                    tok_num(&operands[n - 4]),
                                    tok_num(&operands[n - 3]),
                                    tok_num(&operands[n - 2]),
                                    tok_num(&operands[n - 1]),
                                ) {
                                    let r = (1.0 - c) * (1.0 - k);
                                    let g = (1.0 - m) * (1.0 - k);
                                    let b = (1.0 - y) * (1.0 - k);
                                    state.fill_is_white = rgb_is_white(r, g, b);
                                }
                            }
                        }
                        "K" => {
                            if operands.len() >= 4 {
                                let n = operands.len();
                                if let (Some(c), Some(m), Some(y), Some(k)) = (
                                    tok_num(&operands[n - 4]),
                                    tok_num(&operands[n - 3]),
                                    tok_num(&operands[n - 2]),
                                    tok_num(&operands[n - 1]),
                                ) {
                                    let r = (1.0 - c) * (1.0 - k);
                                    let g = (1.0 - m) * (1.0 - k);
                                    let b = (1.0 - y) * (1.0 - k);
                                    state.stroke_is_white = rgb_is_white(r, g, b);
                                }
                            }
                        }
                        "cs" => {
                            if let Some(CsTok::Name(name)) = operands.last() {
                                state.fill_is_subtractive_tint = self.is_subtractive_colorspace(resources, name);
                            }
                        }
                        "CS" => {
                            if let Some(CsTok::Name(name)) = operands.last() {
                                state.stroke_is_subtractive_tint = self.is_subtractive_colorspace(resources, name);
                            }
                        }
                        "sc" | "scn" => {
                            let nums: Vec<f64> = operands.iter().filter_map(tok_num).collect();
                            if nums.len() == 1 {
                                let v = if state.fill_is_subtractive_tint { 1.0 - nums[0] } else { nums[0] };
                                state.fill_is_white = rgb_is_white(v, v, v);
                            } else if nums.len() == 3 {
                                state.fill_is_white = rgb_is_white(nums[0], nums[1], nums[2]);
                            } else if nums.len() >= 4 {
                                let r = (1.0 - nums[0]) * (1.0 - nums[3]);
                                let g = (1.0 - nums[1]) * (1.0 - nums[3]);
                                let b = (1.0 - nums[2]) * (1.0 - nums[3]);
                                state.fill_is_white = rgb_is_white(r, g, b);
                            }
                        }
                        "SC" | "SCN" => {
                            let nums: Vec<f64> = operands.iter().filter_map(tok_num).collect();
                            if nums.len() == 1 {
                                let v = if state.stroke_is_subtractive_tint { 1.0 - nums[0] } else { nums[0] };
                                state.stroke_is_white = rgb_is_white(v, v, v);
                            } else if nums.len() == 3 {
                                state.stroke_is_white = rgb_is_white(nums[0], nums[1], nums[2]);
                            } else if nums.len() >= 4 {
                                let r = (1.0 - nums[0]) * (1.0 - nums[3]);
                                let g = (1.0 - nums[1]) * (1.0 - nums[3]);
                                let b = (1.0 - nums[2]) * (1.0 - nums[3]);
                                state.stroke_is_white = rgb_is_white(r, g, b);
                            }
                        }
                        "gs" => {
                            if let (Some(res), Some(CsTok::Name(gs_name))) = (resources, operands.last()) {
                                if let Some(ext_gs) = self.doc.dict_get(res, "ExtGState") {
                                    if let Some(gs_dict) = self.doc.dict_get(ext_gs, gs_name) {
                                        if let Some(ca) = self.doc.dict_get(gs_dict, "ca").and_then(PdfVal::as_f64) {
                                            state.fill_alpha = ca;
                                        }
                                        if let Some(ca) = self.doc.dict_get(gs_dict, "CA").and_then(PdfVal::as_f64) {
                                            state.stroke_alpha = ca;
                                        }
                                        if let Some(lw) = self.doc.dict_get(gs_dict, "LW").and_then(PdfVal::as_f64) {
                                            state.line_width = lw.abs();
                                        }
                                        if let Some(lc) = self.doc.dict_get(gs_dict, "LC").and_then(PdfVal::as_i64) {
                                            state.line_cap = lc.clamp(0, 2) as u8;
                                        }
                                        if let Some(lj) = self.doc.dict_get(gs_dict, "LJ").and_then(PdfVal::as_i64) {
                                            state.line_join = lj.clamp(0, 2) as u8;
                                        }
                                    }
                                }
                            }
                        }
                        "m" => {
                            if operands.len() >= 2 {
                                let n = operands.len();
                                if let (Some(x), Some(y)) = (tok_num(&operands[n - 2]), tok_num(&operands[n - 1])) {
                                    let p = transform_pt(state.ctm, x, y);
                                    subpaths.push(PdfSubpath { start: p, segs: Vec::new(), closed: false });
                                    cur_pt = Some(p);
                                }
                            }
                        }
                        "l" => {
                            if operands.len() >= 2 {
                                let n = operands.len();
                                if let (Some(x), Some(y)) = (tok_num(&operands[n - 2]), tok_num(&operands[n - 1])) {
                                    let p = transform_pt(state.ctm, x, y);
                                    if let Some(sp) = subpaths.last_mut() {
                                        sp.segs.push(PdfSeg::Line(p));
                                        cur_pt = Some(p);
                                    }
                                }
                            }
                        }
                        "c" => {
                            if operands.len() >= 6 {
                                let n = operands.len();
                                if let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x3), Some(y3)) = (
                                    tok_num(&operands[n - 6]),
                                    tok_num(&operands[n - 5]),
                                    tok_num(&operands[n - 4]),
                                    tok_num(&operands[n - 3]),
                                    tok_num(&operands[n - 2]),
                                    tok_num(&operands[n - 1]),
                                ) {
                                    let p1 = transform_pt(state.ctm, x1, y1);
                                    let p2 = transform_pt(state.ctm, x2, y2);
                                    let p3 = transform_pt(state.ctm, x3, y3);
                                    if let Some(sp) = subpaths.last_mut() {
                                        sp.segs.push(PdfSeg::Cubic(p1, p2, p3));
                                        cur_pt = Some(p3);
                                    }
                                }
                            }
                        }
                        "v" => {
                            if operands.len() >= 4 {
                                let n = operands.len();
                                if let (Some(p0), Some(x2), Some(y2), Some(x3), Some(y3)) = (
                                    cur_pt,
                                    tok_num(&operands[n - 4]),
                                    tok_num(&operands[n - 3]),
                                    tok_num(&operands[n - 2]),
                                    tok_num(&operands[n - 1]),
                                ) {
                                    let p2 = transform_pt(state.ctm, x2, y2);
                                    let p3 = transform_pt(state.ctm, x3, y3);
                                    if let Some(sp) = subpaths.last_mut() {
                                        sp.segs.push(PdfSeg::Cubic(p0, p2, p3));
                                        cur_pt = Some(p3);
                                    }
                                }
                            }
                        }
                        "y" => {
                            if operands.len() >= 4 {
                                let n = operands.len();
                                if let (Some(x1), Some(y1), Some(x3), Some(y3)) = (
                                    tok_num(&operands[n - 4]),
                                    tok_num(&operands[n - 3]),
                                    tok_num(&operands[n - 2]),
                                    tok_num(&operands[n - 1]),
                                ) {
                                    let p1 = transform_pt(state.ctm, x1, y1);
                                    let p3 = transform_pt(state.ctm, x3, y3);
                                    if let Some(sp) = subpaths.last_mut() {
                                        sp.segs.push(PdfSeg::Cubic(p1, p3, p3));
                                        cur_pt = Some(p3);
                                    }
                                }
                            }
                        }
                        "re" => {
                            if operands.len() >= 4 {
                                let n = operands.len();
                                if let (Some(x), Some(y), Some(w), Some(h)) = (
                                    tok_num(&operands[n - 4]),
                                    tok_num(&operands[n - 3]),
                                    tok_num(&operands[n - 2]),
                                    tok_num(&operands[n - 1]),
                                ) {
                                    let p0 = transform_pt(state.ctm, x, y);
                                    let p1 = transform_pt(state.ctm, x + w, y);
                                    let p2 = transform_pt(state.ctm, x + w, y + h);
                                    let p3 = transform_pt(state.ctm, x, y + h);
                                    subpaths.push(PdfSubpath {
                                        start: p0,
                                        segs: vec![PdfSeg::Line(p1), PdfSeg::Line(p2), PdfSeg::Line(p3)],
                                        closed: true,
                                    });
                                    cur_pt = Some(p0);
                                }
                            }
                        }
                        "h" => {
                            if let Some(sp) = subpaths.last_mut() {
                                sp.closed = true;
                                cur_pt = Some(sp.start);
                            }
                        }
                        "W" => {
                            pending_clip = Some(PaintRule::NonZero);
                        }
                        "W*" => {
                            pending_clip = Some(PaintRule::EvenOdd);
                        }
                        "f" | "F" | "f*" => {
                            let rule = if op == "f*" { PaintRule::EvenOdd } else { PaintRule::NonZero };
                            let path_list = std::mem::take(&mut subpaths);
                            cur_pt = None;
                            let new_clip = pending_clip.take().map(|cr| build_clip_mask(&path_list, cr));
                            self.push_fill(path_list, rule, state.fill_is_white, state.fill_alpha, &state.clips);
                            if let Some(Some(cm)) = new_clip {
                                state.clips.push(cm);
                            }
                        }
                        "S" | "s" => {
                            let mut path_list = std::mem::take(&mut subpaths);
                            if op == "s" {
                                for sp in &mut path_list {
                                    sp.closed = true;
                                }
                            }
                            cur_pt = None;
                            let new_clip = pending_clip.take().map(|cr| build_clip_mask(&path_list, cr));
                            self.push_stroke(&path_list, &state);
                            if let Some(Some(cm)) = new_clip {
                                state.clips.push(cm);
                            }
                        }
                        "B" | "B*" | "b" | "b*" => {
                            let mut path_list = std::mem::take(&mut subpaths);
                            if op.starts_with('b') {
                                for sp in &mut path_list {
                                    sp.closed = true;
                                }
                            }
                            let rule = if op.ends_with('*') { PaintRule::EvenOdd } else { PaintRule::NonZero };
                            cur_pt = None;
                            let new_clip = pending_clip.take().map(|cr| build_clip_mask(&path_list, cr));
                            self.push_fill(path_list.clone(), rule, state.fill_is_white, state.fill_alpha, &state.clips);
                            self.push_stroke(&path_list, &state);
                            if let Some(Some(cm)) = new_clip {
                                state.clips.push(cm);
                            }
                        }
                        "n" => {
                            let path_list = std::mem::take(&mut subpaths);
                            cur_pt = None;
                            if let Some(cr) = pending_clip.take() {
                                if let Some(cm) = build_clip_mask(&path_list, cr) {
                                    state.clips.push(cm);
                                }
                            }
                        }
                        "Do" => {
                            if let (Some(res), Some(CsTok::Name(xname))) = (resources, operands.last()) {
                                if let Some(xobjs) = self.doc.dict_get(res, "XObject") {
                                    if let Some(xobj) = self.doc.dict_get(xobjs, xname) {
                                        let subtype = xobj.get("Subtype").and_then(PdfVal::as_name);
                                        if subtype == Some("Image") {
                                            self.has_raster_images = true;
                                        } else if subtype == Some("Form") {
                                            if let Ok(form_bytes) = self.doc.decode_stream(xobj) {
                                                let mut form_state = state.clone();
                                                if let Some(PdfVal::Array(m)) = self.doc.dict_get(xobj, "Matrix") {
                                                    let nums: Vec<f64> = m
                                                        .iter()
                                                        .filter_map(|v| self.doc.resolve(v).and_then(PdfVal::as_f64))
                                                        .collect();
                                                    if nums.len() >= 6 {
                                                        form_state.ctm = mul_matrix(
                                                            state.ctm,
                                                            [nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]],
                                                        );
                                                    }
                                                }
                                                let form_res = self.doc.dict_get(xobj, "Resources").or(resources);
                                                self.run_stream(&form_bytes, form_res, form_state, depth + 1);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        "BI" => {
                            self.has_raster_images = true;
                        }
                        "Tj" | "TJ" | "'" | "\"" => {
                            self.has_text_operators = true;
                        }
                        _ => {}
                    }
                    operands.clear();
                }
                other => operands.push(other),
            }
        }
    }

    fn push_fill(&mut self, path_list: Vec<PdfSubpath>, rule: PaintRule, is_white: bool, alpha: f64, clips: &[ClipMask]) {
        if alpha <= 0.02 || path_list.is_empty() {
            return;
        }
        let mut polys = Vec::new();
        for sp in path_list {
            let mut poly = flatten_subpath(&sp, 0.04);
            if poly.len() >= 3 {
                dedup_consecutive(&mut poly, 1e-4);
                if poly.len() >= 3 {
                    polys.push(poly);
                }
            }
        }
        if polys.is_empty() {
            return;
        }
        if is_white {
            let area: f64 = polys.iter().map(|p| polygon_signed_area(p).abs()).sum();
            if area >= self.page_area_px * 0.90 {
                // Skip full-page white background fill
                return;
            }
        }
        self.raw_path_ops += 1;
        self.ops.push(RecordedOp::Fill { subpaths: polys, rule, is_white, clips: clips.to_vec() });
    }

    fn push_stroke(&mut self, path_list: &[PdfSubpath], state: &GState) {
        if state.stroke_alpha <= 0.02 || path_list.is_empty() {
            return;
        }
        let width_px = (state.line_width * ctm_scale_avg(state.ctm)).max(0.45);
        self.raw_path_ops += 1;
        self.ops.push(RecordedOp::Stroke {
            subpaths: path_list.to_vec(),
            width_px,
            cap: state.line_cap,
            join: state.line_join,
            miter: state.miter_limit,
            is_white: state.stroke_is_white,
            clips: state.clips.clone(),
        });
    }
}

fn tok_num(t: &CsTok) -> Option<f64> {
    match t {
        CsTok::Num(v) => Some(*v),
        _ => None,
    }
}

// ============================================================================
// Curve Flattening, Endpoint Stitching, and Stroke Expansion
// ============================================================================

fn flatten_subpath(sp: &PdfSubpath, tol: f64) -> Vec<[f64; 2]> {
    let mut pts = Vec::with_capacity(sp.segs.len() * 4 + 1);
    pts.push(sp.start);
    let mut cur = sp.start;
    for seg in &sp.segs {
        match *seg {
            PdfSeg::Line(p) => {
                pts.push(p);
                cur = p;
            }
            PdfSeg::Cubic(p1, p2, p3) => {
                flatten_cubic(cur, p1, p2, p3, tol, 0, &mut pts);
                cur = p3;
            }
        }
    }
    if pts.len() >= 2 && dist2(pts[0], *pts.last().unwrap()) < 1e-6 {
        pts.pop();
    }
    pts
}

fn flatten_cubic(p0: [f64; 2], p1: [f64; 2], p2: [f64; 2], p3: [f64; 2], tol: f64, depth: usize, out: &mut Vec<[f64; 2]>) {
    let dx = p3[0] - p0[0];
    let dy = p3[1] - p0[1];
    let len = dx.hypot(dy);
    let (d1, d2) = if len > 1e-8 {
        (
            ((p1[0] - p0[0]) * dy - (p1[1] - p0[1]) * dx).abs() / len,
            ((p2[0] - p0[0]) * dy - (p2[1] - p0[1]) * dx).abs() / len,
        )
    } else {
        (dist(p0, p1), dist(p0, p2))
    };
    if (d1 <= tol && d2 <= tol && len <= 12.0) || depth >= 10 {
        out.push(p3);
        return;
    }
    let m01 = mid(p0, p1);
    let m12 = mid(p1, p2);
    let m23 = mid(p2, p3);
    let m012 = mid(m01, m12);
    let m123 = mid(m12, m23);
    let m0123 = mid(m012, m123);
    flatten_cubic(p0, m01, m012, m0123, tol, depth + 1, out);
    flatten_cubic(m0123, m123, m23, p3, tol, depth + 1, out);
}

#[derive(Clone)]
struct PolyChain {
    pts: Vec<[f64; 2]>,
    closed: bool,
}

/// Stitch open stroked polylines whose endpoints meet within `tol`, eliminating seam breaks
/// and closing connected wireframes so corners form clean joins.
fn stitch_polylines(chains: Vec<PolyChain>, tol: f64) -> (Vec<PolyChain>, usize) {
    let mut work = chains;
    let mut joins = 0usize;
    let tol2 = tol * tol;

    // First close single chains whose own endpoints touch
    for c in &mut work {
        if !c.closed && c.pts.len() >= 3 && dist2(c.pts[0], *c.pts.last().unwrap()) <= tol2 {
            c.pts.pop();
            c.closed = true;
            joins += 1;
        }
    }

    let mut idx = 0usize;
    while idx < work.len() {
        if work[idx].closed || work[idx].pts.len() < 2 {
            idx += 1;
            continue;
        }
        let mut merged_any = false;
        let a_start = work[idx].pts[0];
        let a_end = *work[idx].pts.last().unwrap();

        let mut best: Option<(usize, u8, f64)> = None;
        for j in 0..work.len() {
            if j == idx || work[j].closed || work[j].pts.len() < 2 {
                continue;
            }
            let b_start = work[j].pts[0];
            let b_end = *work[j].pts.last().unwrap();
            let candidates = [
                (0u8, dist2(a_end, b_start)),   // a_end -> b_start
                (1u8, dist2(a_end, b_end)),     // a_end -> rev(b)
                (2u8, dist2(a_start, b_end)),   // b_end -> a_start
                (3u8, dist2(a_start, b_start)), // rev(b) -> a_start
            ];
            for (kind, d2) in candidates {
                if d2 <= tol2 && best.is_none_or(|b| d2 < b.2) {
                    best = Some((j, kind, d2));
                }
            }
        }

        if let Some((j, kind, _)) = best {
            let mut b = work.remove(j);
            let target_idx = if j < idx { idx - 1 } else { idx };
            let a = &mut work[target_idx].pts;
            match kind {
                0 => {
                    let avg = mid(*a.last().unwrap(), b.pts[0]);
                    *a.last_mut().unwrap() = avg;
                    a.extend_from_slice(&b.pts[1..]);
                }
                1 => {
                    b.pts.reverse();
                    let avg = mid(*a.last().unwrap(), b.pts[0]);
                    *a.last_mut().unwrap() = avg;
                    a.extend_from_slice(&b.pts[1..]);
                }
                2 => {
                    let avg = mid(*b.pts.last().unwrap(), a[0]);
                    a[0] = avg;
                    b.pts.pop();
                    b.pts.extend_from_slice(a);
                    *a = b.pts;
                }
                _ => {
                    b.pts.reverse();
                    let avg = mid(*b.pts.last().unwrap(), a[0]);
                    a[0] = avg;
                    b.pts.pop();
                    b.pts.extend_from_slice(a);
                    *a = b.pts;
                }
            }
            joins += 1;
            if a.len() >= 3 && dist2(a[0], *a.last().unwrap()) <= tol2 {
                let avg = mid(a[0], *a.last().unwrap());
                a[0] = avg;
                a.pop();
                work[target_idx].closed = true;
                joins += 1;
            }
            idx = target_idx;
            merged_any = true;
        }
        if !merged_any {
            idx += 1;
        }
    }

    (work, joins)
}

fn build_clip_mask(path_list: &[PdfSubpath], rule: PaintRule) -> Option<ClipMask> {
    let mut polys = Vec::new();
    for sp in path_list {
        let mut poly = flatten_subpath(sp, 0.04);
        if poly.len() >= 3 {
            dedup_consecutive(&mut poly, 1e-4);
            if poly.len() >= 3 {
                polys.push(poly);
            }
        }
    }
    if polys.is_empty() {
        return None;
    }
    let bbox = layer_bbox(&polys);
    Some(ClipMask { polygons: polys, rule, bbox })
}

fn expand_chain_to_convex_parts(
    chain: &PolyChain,
    half_w: f64,
    cap: u8,
    join: u8,
    miter_limit: f64,
    out: &mut Vec<Vec<[f64; 2]>>,
) {
    let mut pts = chain.pts.clone();
    dedup_consecutive(&mut pts, 1e-4);
    if pts.is_empty() {
        return;
    }
    if pts.len() == 1 {
        if cap == 1 {
            out.push(circle_poly(pts[0], half_w, 16));
        } else {
            let p = pts[0];
            out.push(vec![
                [p[0] - half_w, p[1] - half_w],
                [p[0] + half_w, p[1] - half_w],
                [p[0] + half_w, p[1] + half_w],
                [p[0] - half_w, p[1] + half_w],
            ]);
        }
        return;
    }

    let n = pts.len();
    let seg_count = if chain.closed { n } else { n - 1 };
    let mut dirs: Vec<[f64; 2]> = Vec::with_capacity(seg_count);
    for i in 0..seg_count {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = dx.hypot(dy);
        if len > 1e-6 {
            let d = [dx / len, dy / len];
            let ln = [-d[1], d[0]];
            let mut a0 = a;
            let mut b0 = b;
            if !chain.closed && cap == 2 {
                if i == 0 {
                    a0 = [a[0] - d[0] * half_w, a[1] - d[1] * half_w];
                }
                if i + 1 == seg_count {
                    b0 = [b[0] + d[0] * half_w, b[1] + d[1] * half_w];
                }
            }
            out.push(vec![
                [a0[0] + ln[0] * half_w, a0[1] + ln[1] * half_w],
                [b0[0] + ln[0] * half_w, b0[1] + ln[1] * half_w],
                [b0[0] - ln[0] * half_w, b0[1] - ln[1] * half_w],
                [a0[0] - ln[0] * half_w, a0[1] - ln[1] * half_w],
            ]);
            dirs.push(d);
        } else {
            dirs.push([1.0, 0.0]);
        }
    }

    // Add simple convex joins at every corner (no inner offset self-intersections!)
    let corner_range = if chain.closed { 0..n } else { 1..seg_count };
    for i in corner_range {
        let prev_i = if i == 0 { seg_count - 1 } else { i - 1 };
        let d1 = dirs[prev_i];
        let d2 = dirs[i];
        let dot = d1[0] * d2[0] + d1[1] * d2[1];
        if dot > 0.99998 {
            continue;
        }
        let p = pts[i];
        if join == 1 {
            out.push(circle_poly(p, half_w, 12));
        } else {
            let cross = d1[0] * d2[1] - d1[1] * d2[0];
            if cross.abs() > 1e-5 {
                let sign = if cross < 0.0 { 1.0 } else { -1.0 };
                let n1 = [-d1[1] * sign, d1[0] * sign];
                let n2 = [-d2[1] * sign, d2[0] * sign];
                let p1 = [p[0] + n1[0] * half_w, p[1] + n1[1] * half_w];
                let p2 = [p[0] + n2[0] * half_w, p[1] + n2[1] * half_w];
                if join == 0 {
                    let miter_v = [n1[0] + n2[0], n1[1] + n2[1]];
                    let ml = miter_v[0].hypot(miter_v[1]);
                    let half_sin = ((1.0 + dot) * 0.5).max(0.0);
                    if half_sin > 1e-6 && (1.0 / half_sin.sqrt()) <= miter_limit && ml > 1e-6 {
                        let scale = half_w / half_sin.sqrt();
                        let u = [miter_v[0] / ml, miter_v[1] / ml];
                        let m_pt = [p[0] + u[0] * scale, p[1] + u[1] * scale];
                        out.push(vec![p, p1, m_pt, p2]);
                        continue;
                    }
                }
                out.push(vec![p, p1, p2]);
            }
        }
    }

    if !chain.closed && cap == 1 {
        out.push(circle_poly(pts[0], half_w, 12));
        out.push(circle_poly(pts[n - 1], half_w, 12));
    }
}

fn circle_poly(c: [f64; 2], r: f64, steps: usize) -> Vec<[f64; 2]> {
    (0..steps)
        .map(|i| {
            let ang = 2.0 * std::f64::consts::PI * (i as f64 / steps as f64);
            [c[0] + r * ang.cos(), c[1] + r * ang.sin()]
        })
        .collect()
}

// ============================================================================
// Planar Segment Arrangement + Boolean Union into FittedGeometry
// ============================================================================

#[derive(Clone, Copy)]
struct Seg {
    a: [f64; 2],
    b: [f64; 2],
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

fn layer_bbox(polys: &[Vec<[f64; 2]>]) -> [f64; 4] {
    let mut bx = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for poly in polys {
        for p in poly {
            bx[0] = bx[0].min(p[0]);
            bx[1] = bx[1].min(p[1]);
            bx[2] = bx[2].max(p[0]);
            bx[3] = bx[3].max(p[1]);
        }
    }
    bx
}

fn point_in_polys_rule(polys: &[Vec<[f64; 2]>], rule: PaintRule, bbox: [f64; 4], p: [f64; 2]) -> bool {
    if p[0] < bbox[0] - 1e-4
        || p[0] > bbox[2] + 1e-4
        || p[1] < bbox[1] - 1e-4
        || p[1] > bbox[3] + 1e-4
    {
        return false;
    }
    match rule {
        PaintRule::EvenOdd => {
            let mut inside = false;
            for poly in polys {
                if point_in_poly_evenodd(poly, p) {
                    inside = !inside;
                }
            }
            inside
        }
        PaintRule::NonZero => {
            let mut wind = 0i32;
            for poly in polys {
                wind += poly_winding(poly, p);
            }
            wind != 0
        }
    }
}

fn point_in_layer(layer: &PaintLayer, p: [f64; 2]) -> bool {
    for clip in &layer.clips {
        if !point_in_polys_rule(&clip.polygons, clip.rule, clip.bbox, p) {
            return false;
        }
    }
    point_in_polys_rule(&layer.polygons, layer.rule, layer.bbox, p)
}

fn point_in_poly_evenodd(poly: &[[f64; 2]], p: [f64; 2]) -> bool {
    let n = poly.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let a = poly[i];
        let b = poly[j];
        if (a[1] > p[1]) != (b[1] > p[1]) {
            let x_int = a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
            if p[0] < x_int {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

fn poly_winding(poly: &[[f64; 2]], p: [f64; 2]) -> i32 {
    let n = poly.len();
    if n < 3 {
        return 0;
    }
    let mut wn = 0i32;
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        if a[1] <= p[1] {
            if b[1] > p[1] && ((b[0] - a[0]) * (p[1] - a[1]) - (p[0] - a[0]) * (b[1] - a[1])) > 0.0 {
                wn += 1;
            }
        } else if b[1] <= p[1] && ((b[0] - a[0]) * (p[1] - a[1]) - (p[0] - a[0]) * (b[1] - a[1])) < 0.0 {
            wn -= 1;
        }
    }
    wn
}

fn eval_painter_ink(layers: &[PaintLayer], p: [f64; 2]) -> bool {
    let mut ink = false;
    for layer in layers {
        if point_in_layer(layer, p) {
            ink = !layer.is_white;
        }
    }
    ink
}

fn build_unified_geometry(layers: &[PaintLayer]) -> FittedGeometry {
    let mut segs: Vec<Seg> = Vec::new();
    let mut g_min_x = f64::INFINITY;
    let mut g_min_y = f64::INFINITY;
    let mut g_max_x = f64::NEG_INFINITY;
    let mut g_max_y = f64::NEG_INFINITY;

    let mut add_poly_segs = |poly: &[[f64; 2]]| {
        let n = poly.len();
        for i in 0..n {
            let a = poly[i];
            let b = poly[(i + 1) % n];
            if dist2(a, b) <= 1e-10 {
                continue;
            }
            g_min_x = g_min_x.min(a[0]).min(b[0]);
            g_min_y = g_min_y.min(a[1]).min(b[1]);
            g_max_x = g_max_x.max(a[0]).max(b[0]);
            g_max_y = g_max_y.max(a[1]).max(b[1]);
            segs.push(Seg {
                a,
                b,
                min_x: a[0].min(b[0]),
                min_y: a[1].min(b[1]),
                max_x: a[0].max(b[0]),
                max_y: a[1].max(b[1]),
            });
        }
    };
    for layer in layers {
        for poly in &layer.polygons {
            add_poly_segs(poly);
        }
        for clip in &layer.clips {
            for poly in &clip.polygons {
                add_poly_segs(poly);
            }
        }
    }

    if segs.is_empty() {
        return FittedGeometry { cubic_storage_slots: 0, cubics: Vec::new(), nodes: Vec::new(), regions: Vec::new() };
    }

    // 1. Spatial grid to accelerate segment-segment intersection discovery
    let span = (g_max_x - g_min_x).max(g_max_y - g_min_y).max(1.0);
    let cell = (span / ((segs.len() as f64).sqrt().max(4.0))).max(2.0);
    let mut grid: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
    for (idx, s) in segs.iter().enumerate() {
        let x0 = ((s.min_x - 1e-3 - g_min_x) / cell).floor() as i32;
        let x1 = ((s.max_x + 1e-3 - g_min_x) / cell).floor() as i32;
        let y0 = ((s.min_y - 1e-3 - g_min_y) / cell).floor() as i32;
        let y1 = ((s.max_y + 1e-3 - g_min_y) / cell).floor() as i32;
        for gy in y0..=y1 {
            for gx in x0..=x1 {
                grid.entry((gx, gy)).or_default().push(idx);
            }
        }
    }

    let mut splits: Vec<Vec<f64>> = vec![vec![0.0, 1.0]; segs.len()];
    let mut tested_pairs: HashSet<(usize, usize)> = HashSet::new();

    for bucket in grid.values() {
        if bucket.len() < 2 {
            continue;
        }
        for i_pos in 0..bucket.len() {
            let i = bucket[i_pos];
            let s1 = segs[i];
            for &j in &bucket[i_pos + 1..] {
                if i == j {
                    continue;
                }
                let pair = if i < j { (i, j) } else { (j, i) };
                if !tested_pairs.insert(pair) {
                    continue;
                }
                let s2 = segs[j];
                if s1.max_x + 1e-4 < s2.min_x
                    || s2.max_x + 1e-4 < s1.min_x
                    || s1.max_y + 1e-4 < s2.min_y
                    || s2.max_y + 1e-4 < s1.min_y
                {
                    continue;
                }
                let (lo, hi) = if i < j { (i, j) } else { (j, i) };
                let (left_s, right_s) = splits.split_at_mut(hi);
                if i < j {
                    collect_seg_intersections(s1, s2, &mut left_s[lo], &mut right_s[0]);
                } else {
                    collect_seg_intersections(s1, s2, &mut right_s[0], &mut left_s[lo]);
                }
            }
        }
    }

    // 2. Quantize & weld vertices so touching split endpoints share exact integer vertex IDs
    const SNAP_SCALE: f64 = 1000.0;
    let mut vert_map: HashMap<(i64, i64), usize> = HashMap::new();
    let mut vert_sums: Vec<([f64; 2], usize)> = Vec::new();
    let mut intern_vertex = |p: [f64; 2]| -> usize {
        let kx = (p[0] * SNAP_SCALE).round() as i64;
        let ky = (p[1] * SNAP_SCALE).round() as i64;
        if let Some(&id) = vert_map.get(&(kx, ky)) {
            vert_sums[id].0[0] += p[0];
            vert_sums[id].0[1] += p[1];
            vert_sums[id].1 += 1;
            return id;
        }
        let id = vert_sums.len();
        vert_map.insert((kx, ky), id);
        vert_sums.push((p, 1));
        id
    };

    let mut unique_undirected: HashSet<(usize, usize)> = HashSet::new();
    let mut cand_edges: Vec<(usize, usize)> = Vec::new();

    for (idx, s) in segs.iter().enumerate() {
        let ts = &mut splits[idx];
        ts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mut prev_u = intern_vertex(s.a);
        let mut prev_t = 0.0f64;
        for &t in ts.iter().skip(1) {
            if t - prev_t <= 1e-7 && t < 1.0 - 1e-7 {
                continue;
            }
            let p = [s.a[0] + (s.b[0] - s.a[0]) * t, s.a[1] + (s.b[1] - s.a[1]) * t];
            let v = intern_vertex(p);
            if v != prev_u {
                let key = if prev_u < v { (prev_u, v) } else { (v, prev_u) };
                if unique_undirected.insert(key) {
                    cand_edges.push((prev_u, v));
                }
                prev_u = v;
                prev_t = t;
            }
        }
    }

    let vertices: Vec<[f64; 2]> = vert_sums
        .into_iter()
        .map(|(sum, c)| [sum[0] / c as f64, sum[1] / c as f64])
        .collect();

    // Index candidate edges in grid to safely bound probe offset near thin gaps
    let mut edge_grid: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
    for (eidx, &(u, v)) in cand_edges.iter().enumerate() {
        let a = vertices[u];
        let b = vertices[v];
        let x0 = ((a[0].min(b[0]) - 0.1 - g_min_x) / cell).floor() as i32;
        let x1 = ((a[0].max(b[0]) + 0.1 - g_min_x) / cell).floor() as i32;
        let y0 = ((a[1].min(b[1]) - 0.1 - g_min_y) / cell).floor() as i32;
        let y1 = ((a[1].max(b[1]) + 0.1 - g_min_y) / cell).floor() as i32;
        for gy in y0..=y1 {
            for gx in x0..=x1 {
                edge_grid.entry((gx, gy)).or_default().push(eidx);
            }
        }
    }

    // 3. Probe left and right of every unique split segment's midpoint -> keep ink boundary edges
    let mut boundary_edges: Vec<(usize, usize)> = Vec::new();
    for &(u, v) in &cand_edges {
        let a = vertices[u];
        let b = vertices[v];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = dx.hypot(dy);
        if len <= 2e-3 {
            continue;
        }
        let mid_pt = [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
        let gx = ((mid_pt[0] - g_min_x) / cell).floor() as i32;
        let gy = ((mid_pt[1] - g_min_y) / cell).floor() as i32;

        // Check nearest non-incident split edge in neighboring cells so delta never crosses narrow truss gaps
        let mut min_other_d2 = f64::INFINITY;
        for oy in (gy - 1)..=(gy + 1) {
            for ox in (gx - 1)..=(gx + 1) {
                if let Some(list) = edge_grid.get(&(ox, oy)) {
                    for &k in list {
                        let (cu, cv) = cand_edges[k];
                        if (cu == u && cv == v) || (cu == v && cv == u) {
                            continue;
                        }
                        let d2 = point_to_seg_dist2(mid_pt, vertices[cu], vertices[cv]);
                        if d2 > 1e-12 {
                            min_other_d2 = min_other_d2.min(d2);
                        }
                    }
                }
            }
        }

        let safe_near = min_other_d2.sqrt() * 0.25;
        let delta = (len * 0.05).min(safe_near).min(1e-2).max(1e-6);
        // Unit normal pointing RIGHT in Y-down if vector goes RIGHT (+x -> n_right = (0, +1))
        let n_unit = [-dy / len, dx / len];
        let p_a = [mid_pt[0] + n_unit[0] * delta, mid_pt[1] + n_unit[1] * delta];
        let p_b = [mid_pt[0] - n_unit[0] * delta, mid_pt[1] - n_unit[1] * delta];
        let ink_a = eval_painter_ink(layers, p_a);
        let ink_b = eval_painter_ink(layers, p_b);
        if ink_a == ink_b {
            continue;
        }
        // Keep consistent CCW-in-Y-down orientation (ink on `a` side = left of directed edge u->v when n_unit=[-dy,dx])
        if ink_a && !ink_b {
            boundary_edges.push((u, v));
        } else {
            boundary_edges.push((v, u));
        }
    }

    // 4. Prune degree-1 isolated numerical spurs and trace closed loops
    let loops = trace_closed_loops(&vertices, boundary_edges);
    build_fitted_geometry_from_loops(loops)
}

fn trace_closed_loops(vertices: &[[f64; 2]], mut edges: Vec<(usize, usize)>) -> Vec<Vec<[f64; 2]>> {
    // Prune any dangling dead-end vertices iteratively
    loop {
        let mut out_deg: HashMap<usize, usize> = HashMap::new();
        let mut in_deg: HashMap<usize, usize> = HashMap::new();
        for &(u, v) in &edges {
            *out_deg.entry(u).or_insert(0) += 1;
            *in_deg.entry(v).or_insert(0) += 1;
        }
        let before = edges.len();
        edges.retain(|&(u, v)| out_deg.get(&v).copied().unwrap_or(0) > 0 && in_deg.get(&u).copied().unwrap_or(0) > 0);
        if edges.len() == before {
            break;
        }
    }

    let mut outgoing: HashMap<usize, Vec<usize>> = HashMap::new();
    for (ei, &(u, _)) in edges.iter().enumerate() {
        outgoing.entry(u).or_default().push(ei);
    }

    let mut used = vec![false; edges.len()];
    let mut result = Vec::new();

    for start_ei in 0..edges.len() {
        if used[start_ei] {
            continue;
        }
        let mut ring_verts = Vec::new();
        let mut cur_ei = start_ei;
        let start_v = edges[start_ei].0;

        for _ in 0..edges.len() + 2 {
            if used[cur_ei] {
                break;
            }
            used[cur_ei] = true;
            let (u, v) = edges[cur_ei];
            ring_verts.push(u);
            if v == start_v {
                break;
            }
            let Some(cands) = outgoing.get(&v) else {
                break;
            };
            let prev_dir = [vertices[v][0] - vertices[u][0], vertices[v][1] - vertices[u][1]];
            let prev_ang = prev_dir[1].atan2(prev_dir[0]);
            let mut next_ei = None;
            let mut best_turn = f64::INFINITY;
            for &cei in cands {
                if used[cei] {
                    continue;
                }
                let nv = edges[cei].1;
                let dir = [vertices[nv][0] - vertices[v][0], vertices[nv][1] - vertices[v][1]];
                let ang = dir[1].atan2(dir[0]);
                let turn = (ang - prev_ang - std::f64::consts::PI).rem_euclid(2.0 * std::f64::consts::PI);
                if turn < best_turn {
                    best_turn = turn;
                    next_ei = Some(cei);
                }
            }
            match next_ei {
                Some(n) => cur_ei = n,
                None => break,
            }
        }

        if ring_verts.len() >= 3 && edges[cur_ei].1 == start_v {
            let mut pts: Vec<[f64; 2]> = ring_verts.into_iter().map(|vi| vertices[vi]).collect();
            simplify_collinear_closed(&mut pts);
            if pts.len() >= 3 && polygon_signed_area(&pts).abs() > 1e-2 {
                result.push(pts);
            }
        }
    }

    result
}

fn simplify_collinear_closed(pts: &mut Vec<[f64; 2]>) {
    dedup_consecutive(pts, 1e-4);
    let mut i = 0;
    while pts.len() > 3 && i < pts.len() {
        let k = pts.len();
        let a = pts[(i + k - 1) % k];
        let b = pts[i];
        let c = pts[(i + 1) % k];
        let d1x = b[0] - a[0];
        let d1y = b[1] - a[1];
        let d2x = c[0] - a[0];
        let d2y = c[1] - a[1];
        let base = d2x.hypot(d2y);
        if base > 1e-7 && ((d1x * d2y - d1y * d2x).abs() / base) < 1e-4 && (d1x * d2x + d1y * d2y) >= 0.0 {
            pts.remove(i);
        } else {
            i += 1;
        }
    }
}

fn build_fitted_geometry_from_loops(mut loops: Vec<Vec<[f64; 2]>>) -> FittedGeometry {
    // Sort loops from largest outer area to smallest nested holes/islands
    loops.sort_by(|a, b| {
        polygon_signed_area(b)
            .abs()
            .partial_cmp(&polygon_signed_area(a).abs())
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // Assign parent by smallest strictly containing ancestor loop (depth parity -> black/white/black)
    let m = loops.len();
    let mut parents = vec![-1i32; m];
    let mut depths = vec![0usize; m];
    for i in 0..m {
        let probe = interior_probe_point(&loops[i]);
        let mut parent = -1i32;
        let mut depth = 0usize;
        for j in (0..i).rev() {
            if point_in_poly_evenodd(&loops[j], probe) {
                if parent == -1 {
                    parent = j as i32;
                }
                depth += 1;
            }
        }
        parents[i] = parent;
        depths[i] = depth;
    }

    let mut nodes = Vec::new();
    let mut regions = Vec::with_capacity(m);
    for (i, mut pts) in loops.into_iter().enumerate() {
        let is_hole = depths[i] % 2 == 1;
        // Enforce standard CW outer (positive signed area in Y-down) or opposite for child hole
        let area = polygon_signed_area(&pts);
        if (!is_hole && area < 0.0) || (is_hole && area > 0.0) {
            pts.reverse();
        }
        let base = nodes.len();
        let cnt = pts.len();
        for p in &pts {
            nodes.push(FitNode { x: p[0], y: p[1], kind: 0, cubic: -1 });
        }
        let parent = parents[i];
        let bgra = if is_hole { [255, 255, 255, 255] } else { [0, 0, 0, 255] };
        let edges: Vec<FittedEdge> = (0..cnt)
            .map(|k| {
                let n0 = (base + k) as i64;
                let n1 = (base + (k + 1) % cnt) as i64;
                [k as i64, 0, parent as i64, n0, n1, k as i64, ((k + 1) % cnt) as i64]
            })
            .collect();
        regions.push(FitRegion {
            bgra,
            pixel_count: polygon_signed_area(&pts).abs().round().max(1.0) as i32,
            color_index: if is_hole { 1 } else { 0 },
            parent,
            contour: (base..base + cnt).collect(),
            boundary: Vec::new(),
            edges,
        });
    }

    FittedGeometry {
        cubic_storage_slots: 0,
        cubics: Vec::new(),
        nodes,
        regions,
    }
}

fn interior_probe_point(poly: &[[f64; 2]]) -> [f64; 2] {
    // Pick midpoint of any edge shifted slightly inward so nested touch tests work reliably
    let n = poly.len();
    let area = polygon_signed_area(poly);
    let sign = if area >= 0.0 { 1.0 } else { -1.0 };
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = dx.hypot(dy);
        if len > 1e-3 {
            let m = [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
            let cand = [m[0] - sign * dy / len * 1e-2, m[1] + sign * dx / len * 1e-2];
            if point_in_poly_evenodd(poly, cand) {
                return cand;
            }
        }
    }
    poly[0]
}

fn collect_seg_intersections(s1: Seg, s2: Seg, t1_out: &mut Vec<f64>, t2_out: &mut Vec<f64>) {
    let r = [s1.b[0] - s1.a[0], s1.b[1] - s1.a[1]];
    let s = [s2.b[0] - s2.a[0], s2.b[1] - s2.a[1]];
    let rxs = r[0] * s[1] - r[1] * s[0];
    let q_p = [s2.a[0] - s1.a[0], s2.a[1] - s1.a[1]];
    let qpxr = q_p[0] * r[1] - q_p[1] * r[0];
    let r_len2 = r[0] * r[0] + r[1] * r[1];
    let s_len2 = s[0] * s[0] + s[1] * s[1];

    if rxs.abs() <= 1e-7 * (r_len2.sqrt() * s_len2.sqrt()).max(1e-6) {
        // Parallel: check collinear overlap
        let perp_dist = qpxr.abs() / r_len2.sqrt().max(1e-9);
        if perp_dist <= 1e-4 && r_len2 > 1e-12 && s_len2 > 1e-12 {
            let t0 = (q_p[0] * r[0] + q_p[1] * r[1]) / r_len2;
            let t1 = t0 + (s[0] * r[0] + s[1] * r[1]) / r_len2;
            for t in [t0, t1] {
                if t > 1e-6 && t < 1.0 - 1e-6 {
                    t1_out.push(t);
                }
            }
            let u0 = -((q_p[0] * s[0] + q_p[1] * s[1]) / s_len2);
            let u1 = u0 + (r[0] * s[0] + r[1] * s[1]) / s_len2;
            for u in [u0, u1] {
                if u > 1e-6 && u < 1.0 - 1e-6 {
                    t2_out.push(u);
                }
            }
        }
        return;
    }

    let t = (q_p[0] * s[1] - q_p[1] * s[0]) / rxs;
    let u = qpxr / rxs;
    if (-1e-6..=1.0 + 1e-6).contains(&t) && (-1e-6..=1.0 + 1e-6).contains(&u) {
        let tc = t.clamp(0.0, 1.0);
        let uc = u.clamp(0.0, 1.0);
        if tc > 1e-6 && tc < 1.0 - 1e-6 {
            t1_out.push(tc);
        }
        if uc > 1e-6 && uc < 1.0 - 1e-6 {
            t2_out.push(uc);
        }
    }
}

fn point_to_seg_dist2(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let l2 = dx * dx + dy * dy;
    if l2 <= 1e-12 {
        return dist2(p, a);
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / l2).clamp(0.0, 1.0);
    let proj = [a[0] + t * dx, a[1] + t * dy];
    dist2(p, proj)
}

fn polygon_signed_area(pts: &[[f64; 2]]) -> f64 {
    let n = pts.len();
    if n < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        sum += a[0] * b[1] - b[0] * a[1];
    }
    sum * 0.5
}

fn dedup_consecutive(pts: &mut Vec<[f64; 2]>, eps: f64) {
    let eps2 = eps * eps;
    let mut out = Vec::with_capacity(pts.len());
    for &p in pts.iter() {
        if out.last().is_none_or(|&prev| dist2(prev, p) > eps2) {
            out.push(p);
        }
    }
    if out.len() >= 2 && dist2(out[0], *out.last().unwrap()) <= eps2 {
        out.pop();
    }
    *pts = out;
}

#[inline]
fn dist2(a: [f64; 2], b: [f64; 2]) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    dx * dx + dy * dy
}

#[inline]
fn dist(a: [f64; 2], b: [f64; 2]) -> f64 {
    dist2(a, b).sqrt()
}

#[inline]
fn mid(a: [f64; 2], b: [f64; 2]) -> [f64; 2] {
    [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5]
}

// ============================================================================
// Public Entry Point
// ============================================================================

/// Import a PDF page strictly from vector operators, stitching nearby unclosed strokes,
/// expanding strokes to closed contours, and merging all shapes into one unified compound SVG [`FittedGeometry`].
pub fn import_pdf_vector_page(bytes: &[u8], page_index: usize) -> Result<PdfVectorImport, String> {
    let doc = PdfDoc::parse(bytes)?;
    let pages = doc.page_count_and_collect()?;
    let page = pages
        .get(page_index)
        .ok_or_else(|| format!("Страница {} не найдена (всего {}).", page_index + 1, pages.len()))?;

    let [x0, y0, x1, y1] = page.box_pt;
    let w_pt = (x1 - x0).max(1.0);
    let h_pt = (y1 - y0).max(1.0);
    let long_pt = w_pt.max(h_pt);
    let scale = (1600.0 / long_pt).clamp(2.0, 12.0);
    let width = ((w_pt * scale).round().max(16.0) as usize).min(4096);
    let height = ((h_pt * scale).round().max(16.0) as usize).min(4096);

    // Collect /Contents streams on page
    let mut content_bytes = Vec::new();
    if let Some(cval) = doc.dict_get(&page.page_val, "Contents") {
        match cval {
            PdfVal::Stream(_, _) => {
                if let Ok(part) = doc.decode_stream(cval) {
                    content_bytes.extend_from_slice(&part);
                }
            }
            PdfVal::Array(arr) => {
                for item in arr {
                    if let Some(st) = doc.resolve(item) {
                        if let Ok(part) = doc.decode_stream(st) {
                            content_bytes.extend_from_slice(&part);
                            content_bytes.push(b'\n');
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if content_bytes.is_empty() {
        return Err("Страница PDF не содержит потока команд.".into());
    }

    let mut collector = StreamCollector {
        doc: &doc,
        ops: Vec::new(),
        raw_path_ops: 0,
        has_text_operators: false,
        has_raster_images: false,
        page_area_px: (width as f64) * (height as f64),
    };
    let mut init_state = GState::default();
    init_state.ctm = [scale, 0.0, 0.0, -scale, -x0 * scale, y1 * scale];
    collector.run_stream(&content_bytes, page.resources.as_ref(), init_state, 0);

    if collector.ops.is_empty() {
        let hint = if collector.has_raster_images || collector.has_text_operators {
            "На странице нет векторных кривых (обнаружен растр или непереведённый в кривые текст). Переключитесь на вкладку «Растр»."
        } else {
            "На странице не найдено векторных кривых для импорта."
        };
        return Err(hint.into());
    }

    // Group adjacent compatible Stroke ops so Figma's split segments stitch together before expansion!
    let mut layers: Vec<PaintLayer> = Vec::new();
    let mut stitched_joins = 0usize;

    let mut idx = 0usize;
    while idx < collector.ops.len() {
        match &collector.ops[idx] {
            RecordedOp::Fill { subpaths, rule, is_white, clips } => {
                layers.push(PaintLayer {
                    polygons: subpaths.clone(),
                    rule: *rule,
                    is_white: *is_white,
                    bbox: layer_bbox(subpaths),
                    clips: clips.clone(),
                });
                idx += 1;
            }
            RecordedOp::Stroke { width_px, cap, join, miter, is_white, clips, .. } => {
                let target_w = *width_px;
                let target_cap = *cap;
                let target_join = *join;
                let target_miter = *miter;
                let target_white = *is_white;
                let target_clips = clips.clone();
                let same_clips = |c2: &[ClipMask]| -> bool {
                    c2.len() == target_clips.len()
                        && c2.iter().zip(target_clips.iter()).all(|(a, b)| a.bbox == b.bbox && a.rule == b.rule)
                };

                let mut chains: Vec<PolyChain> = Vec::new();
                while idx < collector.ops.len() {
                    if let RecordedOp::Stroke { subpaths, width_px: w2, cap: c2, join: j2, is_white: iw2, clips: cl2, .. } = &collector.ops[idx] {
                        if (*w2 - target_w).abs() <= 0.15
                            && *c2 == target_cap
                            && *j2 == target_join
                            && *iw2 == target_white
                            && same_clips(cl2)
                        {
                            for sp in subpaths {
                                let pts = flatten_subpath(sp, 0.04);
                                if !pts.is_empty() {
                                    chains.push(PolyChain { pts, closed: sp.closed });
                                }
                            }
                            idx += 1;
                            continue;
                        }
                    }
                    break;
                }

                let stitch_tol = (target_w * 0.25).min(0.25).max(0.05);
                let (stitched, joins) = stitch_polylines(chains, stitch_tol);
                stitched_joins += joins;
                let half_w = (target_w * 0.5).max(0.22);
                let mut expanded: Vec<Vec<[f64; 2]>> = Vec::new();
                for ch in &stitched {
                    expand_chain_to_convex_parts(ch, half_w, target_cap, target_join, target_miter, &mut expanded);
                }
                if !expanded.is_empty() {
                    layers.push(PaintLayer {
                        bbox: layer_bbox(&expanded),
                        polygons: expanded,
                        rule: PaintRule::NonZero,
                        is_white: target_white,
                        clips: target_clips,
                    });
                }
            }
        }
    }

    let geometry = build_unified_geometry(&layers);
    if geometry.regions.is_empty() {
        return Err("После объединения кривых не осталось замкнутых контуров (попробуйте вкладку «Растр»).".into());
    }
    let region_count = geometry.regions.len();
    let (_, _, bgra) = render_stamp_vector_bgra_with_color(width, height, &geometry, 1.0, false, [0, 0, 0])?;

    Ok(PdfVectorImport {
        width,
        height,
        page_width_pt: w_pt,
        page_height_pt: h_pt,
        geometry,
        binary: BinaryImage { width, height, bgra },
        raw_path_ops: collector.raw_path_ops,
        stitched_joins,
        region_count,
        has_text_operators: collector.has_text_operators,
        has_raster_images: collector.has_raster_images,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svg::export_stamp_svg;
    use crate::vector_output::VectorOutputInput;

    fn build_test_pdf(content_stream: &str, compress: bool) -> Vec<u8> {
        use flate2::{write::ZlibEncoder, Compression};
        use std::io::Write;
        let stream_bytes = if compress {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            enc.write_all(content_stream.as_bytes()).unwrap();
            enc.finish().unwrap()
        } else {
            content_stream.as_bytes().to_vec()
        };
        let filter = if compress { "/Filter /FlateDecode " } else { "" };
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
        pdf.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n");
        pdf.extend_from_slice(b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R >> endobj\n");
        pdf.extend_from_slice(format!("4 0 obj << {filter}/Length {} >>\nstream\n", stream_bytes.len()).as_bytes());
        pdf.extend_from_slice(&stream_bytes);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
        pdf
    }

    #[test]
    fn stitches_figma_open_strokes_into_single_closed_svg_contour() {
        // Four separate open strokes forming a square frame (unclosed in PDF) + diagonal cross inside
        let stream = "\
            4 w 0 0 0 RG\n\
            20 20 m 80 20 l S\n\
            80 20 m 80 80 l S\n\
            80 80 m 20 80 l S\n\
            20 80 m 20 20 l S\n\
            20 20 m 80 80 l S\n";
        let pdf = build_test_pdf(stream, true);
        let res = import_pdf_vector_page(&pdf, 0).expect("vector import must succeed");
        assert!(res.stitched_joins >= 4, "open corner endpoints must stitch (joins={})", res.stitched_joins);
        assert_eq!(res.geometry.regions.len(), 3, "hollow frame cut by diagonal creates 1 outer loop + 2 triangular holes");
        let svg = export_stamp_svg(&VectorOutputInput::new(&res.geometry, res.width as i64, res.height as i64)).unwrap();
        assert_eq!(svg.matches("<path ").count(), 1);
        assert_eq!(svg.matches("M").count(), 3);
    }

    #[test]
    fn merges_overlapping_fills_and_white_knockout_into_clean_evenodd_svg() {
        // Two overlapping black rectangles + smaller white rectangle punch inside
        let stream = "\
            0 0 0 rg\n\
            10 20 50 50 re f\n\
            40 30 50 50 re f\n\
            1 1 1 rg\n\
            25 35 20 20 re f\n";
        let pdf = build_test_pdf(stream, false);
        let res = import_pdf_vector_page(&pdf, 0).unwrap();
        assert_eq!(res.geometry.regions.len(), 2, "two overlapping black rects + 1 white punch must union into 1 outer + 1 hole");
        assert_eq!(res.geometry.regions[0].parent, -1);
        assert_eq!(res.geometry.regions[1].parent, 0);
        let svg = export_stamp_svg(&VectorOutputInput::new(&res.geometry, res.width as i64, res.height as i64)).unwrap();
        assert_eq!(svg.matches("<path ").count(), 1);
    }

    #[test]
    fn empty_or_text_only_pdf_reports_raster_tab_hint() {
        let stream = "BT /F1 12 Tf 10 50 Td (Hello) Tj ET\n";
        let pdf = build_test_pdf(stream, false);
        let err = import_pdf_vector_page(&pdf, 0).unwrap_err();
        assert!(err.contains("Растр"));
    }

    #[test]
    fn sharp_acute_truss_triangles_preserve_white_interiors() {
        // Closed acute triangle (truss bay) + crossing diagonal bar stroked with miter join
        let stream = "\
            2 w 0 j 10 M 0 0 0 RG\n\
            10 10 m 90 35 l 15 55 l h S\n\
            10 55 m 90 35 l 15 90 l h S\n";
        let pdf = build_test_pdf(stream, false);
        let res = import_pdf_vector_page(&pdf, 0).expect("acute truss must parse");
        // Must have outer hull + at least 2 white triangular interior holes!
        let holes = res.geometry.regions.iter().filter(|r| r.parent >= 0 && r.bgra == [255, 255, 255, 255]).count();
        assert!(holes >= 2, "acute triangle interiors must remain white holes (got {holes})");
    }

    #[test]
    fn clipping_path_restricts_stroked_grid_to_clip_bounds() {
        let stream = "\
            q\n\
            20 20 60 60 re W n\n\
            2 w 0 0 0 RG\n\
            0 50 m 100 50 l S\n\
            Q\n";
        let pdf = build_test_pdf(stream, false);
        let res = import_pdf_vector_page(&pdf, 0).expect("clipped line must parse");
        let min_x = res.geometry.nodes.iter().map(|n| n.x).fold(f64::INFINITY, f64::min);
        let max_x = res.geometry.nodes.iter().map(|n| n.x).fold(f64::NEG_INFINITY, f64::max);
        // MediaBox is 100pt -> 20..80pt is 20%..80% of res.width
        assert!(min_x >= res.width as f64 * 0.19 && max_x <= res.width as f64 * 0.81, "clip must constrain stroke ({min_x}..{max_x} in {})", res.width);
    }
}
