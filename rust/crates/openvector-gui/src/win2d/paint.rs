use std::ffi::c_void;
use super::ffi::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn right(self) -> i32 {
        self.x + self.w
    }

    pub const fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w && py < self.y + self.h
    }

    pub fn to_win32(self) -> RECT {
        RECT { left: self.x, top: self.y, right: self.x + self.w, bottom: self.y + self.h }
    }
}

/// Persistent offscreen 32bpp BGRA DIBSection buffer for zero-flicker 2D UI & raster rendering.
pub struct BackBuffer {
    pub width: i32,
    pub height: i32,
    pub mem_dc: HDC,
    pub dib: HBITMAP,
    old_bmp: HGDIOBJ,
    pub bits: *mut u8,
}

impl BackBuffer {
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            mem_dc: 0,
            dib: 0,
            old_bmp: 0,
            bits: std::ptr::null_mut(),
        }
    }

    pub fn ensure(&mut self, screen_dc: HDC, w: i32, h: i32) -> bool {
        let w = w.max(1);
        let h = h.max(1);
        if self.width == w && self.height == h && self.mem_dc != 0 && !self.bits.is_null() {
            return true;
        }
        self.release();
        unsafe {
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc == 0 {
                return false;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down BGRA
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                bmiColors: [0],
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi as *const _ as *const BITMAPINFO, DIB_RGB_COLORS, &mut bits, 0, 0);
            if dib == 0 || bits.is_null() {
                if dib != 0 {
                    DeleteObject(dib);
                }
                DeleteDC(mem_dc);
                return false;
            }
            let old_bmp = SelectObject(mem_dc, dib);
            self.width = w;
            self.height = h;
            self.mem_dc = mem_dc;
            self.dib = dib;
            self.old_bmp = old_bmp;
            self.bits = bits as *mut u8;
            true
        }
    }

    pub fn pixels_mut(&mut self) -> &mut [u32] {
        let len = (self.width.max(0) as usize) * (self.height.max(0) as usize);
        if self.bits.is_null() || len == 0 {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(self.bits as *mut u32, len) }
        }
    }

    fn release(&mut self) {
        unsafe {
            if self.mem_dc != 0 && self.old_bmp != 0 {
                SelectObject(self.mem_dc, self.old_bmp);
            }
            if self.dib != 0 {
                DeleteObject(self.dib);
            }
            if self.mem_dc != 0 {
                DeleteDC(self.mem_dc);
            }
        }
        self.width = 0;
        self.height = 0;
        self.mem_dc = 0;
        self.dib = 0;
        self.old_bmp = 0;
        self.bits = std::ptr::null_mut();
    }
}

impl Drop for BackBuffer {
    fn drop(&mut self) {
        self.release();
    }
}

/// Cached DIB bitmap for hardware/SSE2 AlphaBlend overlay blitting.
pub struct OverlayBitmap {
    pub width: i32,
    pub height: i32,
    pub mem_dc: HDC,
    pub dib: HBITMAP,
    old_bmp: HGDIOBJ,
}

impl OverlayBitmap {
    pub fn from_mask(screen_dc: HDC, width: usize, height: usize, mask: &[u8], rgb_color: u32) -> Option<Self> {
        if width == 0 || height == 0 || mask.len() != width * height {
            return None;
        }
        let r = ((rgb_color >> 16) & 0xff) as u32;
        let g = ((rgb_color >> 8) & 0xff) as u32;
        let b = (rgb_color & 0xff) as u32;
        unsafe {
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc == 0 {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                bmiColors: [0],
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, 0, 0);
            if dib == 0 || bits.is_null() {
                if dib != 0 {
                    DeleteObject(dib);
                }
                DeleteDC(mem_dc);
                return None;
            }
            let old_bmp = SelectObject(mem_dc, dib);
            let dst = std::slice::from_raw_parts_mut(bits as *mut u32, width * height);
            for (d, &a) in dst.iter_mut().zip(mask.iter()) {
                let au = a as u32;
                let pr = (r * au + 127) / 255;
                let pg = (g * au + 127) / 255;
                let pb = (b * au + 127) / 255;
                *d = (au << 24) | (pr << 16) | (pg << 8) | pb;
            }
            Some(Self {
                width: width as i32,
                height: height as i32,
                mem_dc,
                dib,
                old_bmp,
            })
        }
    }

    pub fn from_premul_bgra(screen_dc: HDC, width: usize, height: usize, premul_bgra: &[u8]) -> Option<Self> {
        if width == 0 || height == 0 || premul_bgra.len() != width * height * 4 {
            return None;
        }
        unsafe {
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc == 0 {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                bmiColors: [0],
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, 0, 0);
            if dib == 0 || bits.is_null() {
                if dib != 0 {
                    DeleteObject(dib);
                }
                DeleteDC(mem_dc);
                return None;
            }
            let old_bmp = SelectObject(mem_dc, dib);
            std::ptr::copy_nonoverlapping(premul_bgra.as_ptr(), bits as *mut u8, premul_bgra.len());
            Some(Self {
                width: width as i32,
                height: height as i32,
                mem_dc,
                dib,
                old_bmp,
            })
        }
    }
}

impl Drop for OverlayBitmap {
    fn drop(&mut self) {
        unsafe {
            if self.mem_dc != 0 && self.old_bmp != 0 {
                SelectObject(self.mem_dc, self.old_bmp);
            }
            if self.dib != 0 {
                DeleteObject(self.dib);
            }
            if self.mem_dc != 0 {
                DeleteDC(self.mem_dc);
            }
        }
    }
}

pub struct FontSet {
    pub regular: HFONT,
    pub bold: HFONT,
    pub small: HFONT,
    pub mono: HFONT,
}

impl FontSet {
    pub fn new() -> Self {
        let segoe = wide("Segoe UI");
        let consolas = wide("Consolas");
        unsafe {
            Self {
                regular: CreateFontW(-14, 0, 0, 0, FW_NORMAL, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, DEFAULT_PITCH, segoe.as_ptr()),
                bold: CreateFontW(-14, 0, 0, 0, FW_SEMIBOLD, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, DEFAULT_PITCH, segoe.as_ptr()),
                small: CreateFontW(-12, 0, 0, 0, FW_NORMAL, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, DEFAULT_PITCH, segoe.as_ptr()),
                mono: CreateFontW(-13, 0, 0, 0, FW_NORMAL, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, DEFAULT_PITCH, consolas.as_ptr()),
            }
        }
    }
}

impl Drop for FontSet {
    fn drop(&mut self) {
        unsafe {
            for f in [self.regular, self.bold, self.small, self.mono] {
                if f != 0 {
                    DeleteObject(f);
                }
            }
        }
    }
}

#[inline]
pub fn argb(rgb: u32) -> u32 {
    0xff00_0000 | (rgb & 0x00ff_ffff)
}

#[inline]
fn blend_pixel(dst: u32, src_rgb: u32, cov: f32) -> u32 {
    let a = cov.clamp(0.0, 1.0);
    if a <= 0.001 {
        return dst;
    }
    if a >= 0.999 {
        return argb(src_rgb);
    }
    let dr = ((dst >> 16) & 0xff) as f32;
    let dg = ((dst >> 8) & 0xff) as f32;
    let db = (dst & 0xff) as f32;
    let sr = ((src_rgb >> 16) & 0xff) as f32;
    let sg = ((src_rgb >> 8) & 0xff) as f32;
    let sb = (src_rgb & 0xff) as f32;
    let r = (dr + (sr - dr) * a).round() as u32;
    let g = (dg + (sg - dg) * a).round() as u32;
    let b = (db + (sb - db) * a).round() as u32;
    0xff00_0000 | (r << 16) | (g << 8) | b
}

pub fn fill_rect(buf: &mut [u32], bw: i32, bh: i32, r: Rect, rgb: u32) {
    let x0 = r.x.max(0);
    let y0 = r.y.max(0);
    let x1 = r.right().min(bw);
    let y1 = r.bottom().min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let c = argb(rgb);
    for y in y0..y1 {
        let row = (y * bw) as usize;
        buf[row + x0 as usize..row + x1 as usize].fill(c);
    }
}

pub fn fill_alpha_rect(buf: &mut [u32], bw: i32, bh: i32, r: Rect, rgb: u32, alpha: f32) {
    let x0 = r.x.max(0);
    let y0 = r.y.max(0);
    let x1 = r.right().min(bw);
    let y1 = r.bottom().min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    for y in y0..y1 {
        let row = (y * bw) as usize;
        for x in x0..x1 {
            let idx = row + x as usize;
            buf[idx] = blend_pixel(buf[idx], rgb, alpha);
        }
    }
}

pub fn stroke_rect(buf: &mut [u32], bw: i32, bh: i32, r: Rect, thickness: i32, rgb: u32) {
    if r.w <= 0 || r.h <= 0 || thickness <= 0 {
        return;
    }
    fill_rect(buf, bw, bh, Rect::new(r.x, r.y, r.w, thickness), rgb);
    fill_rect(buf, bw, bh, Rect::new(r.x, r.bottom() - thickness, r.w, thickness), rgb);
    fill_rect(buf, bw, bh, Rect::new(r.x, r.y, thickness, r.h), rgb);
    fill_rect(buf, bw, bh, Rect::new(r.right() - thickness, r.y, thickness, r.h), rgb);
}

/// Fast signed-distance-field anti-aliased rounded rectangle with optional 1px border.
pub fn rounded_rect(buf: &mut [u32], bw: i32, bh: i32, r: Rect, radius: f32, fill_rgb: u32, border_rgb: Option<u32>) {
    let x0 = r.x.max(0);
    let y0 = r.y.max(0);
    let x1 = r.right().min(bw);
    let y1 = r.bottom().min(bh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let rad = radius.min(r.w as f32 * 0.5).min(r.h as f32 * 0.5).max(0.0);
    let hx = r.w as f32 * 0.5;
    let hy = r.h as f32 * 0.5;
    let cx = r.x as f32 + hx;
    let cy = r.y as f32 + hy;
    let inner_hx = (hx - rad).max(0.0);
    let inner_hy = (hy - rad).max(0.0);

    for y in y0..y1 {
        let py = y as f32 + 0.5;
        let dy = (py - cy).abs() - inner_hy;
        let row = (y * bw) as usize;
        for x in x0..x1 {
            let px = x as f32 + 0.5;
            let dx = (px - cx).abs() - inner_hx;
            let qx = dx.max(0.0);
            let qy = dy.max(0.0);
            let dist = (qx * qx + qy * qy).sqrt() + dx.max(dy).min(0.0) - rad;
            let idx = row + x as usize;
            if let Some(brgb) = border_rgb {
                if dist <= -1.0 {
                    buf[idx] = argb(fill_rgb);
                } else if dist < 0.0 {
                    let t = (dist + 1.0).clamp(0.0, 1.0);
                    let mixed = blend_pixel(argb(fill_rgb), brgb, t);
                    buf[idx] = mixed;
                } else if dist < 1.0 {
                    let cov = (1.0 - dist).clamp(0.0, 1.0);
                    buf[idx] = blend_pixel(buf[idx], brgb, cov);
                }
            } else if dist < 0.5 {
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                buf[idx] = blend_pixel(buf[idx], fill_rgb, cov);
            }
        }
    }
}

pub fn circle_aa(buf: &mut [u32], bw: i32, bh: i32, cx: f32, cy: f32, radius: f32, fill_rgb: u32, border_rgb: Option<u32>) {
    let x0 = (cx - radius - 1.5).floor().max(0.0) as i32;
    let y0 = (cy - radius - 1.5).floor().max(0.0) as i32;
    let x1 = (cx + radius + 1.5).ceil().min(bw as f32) as i32;
    let y1 = (cy + radius + 1.5).ceil().min(bh as f32) as i32;
    for y in y0..y1 {
        let dy = y as f32 + 0.5 - cy;
        let row = (y * bw) as usize;
        for x in x0..x1 {
            let dx = x as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt() - radius;
            let idx = row + x as usize;
            if let Some(brgb) = border_rgb {
                if dist <= -1.0 {
                    buf[idx] = argb(fill_rgb);
                } else if dist < 0.0 {
                    buf[idx] = blend_pixel(argb(fill_rgb), brgb, dist + 1.0);
                } else if dist < 1.0 {
                    buf[idx] = blend_pixel(buf[idx], brgb, 1.0 - dist);
                }
            } else if dist < 0.5 {
                buf[idx] = blend_pixel(buf[idx], fill_rgb, 0.5 - dist);
            }
        }
    }
}

/// Draw crisp StampVector seal + nib logo inside `r`.
pub fn draw_seal_logo(buf: &mut [u32], bw: i32, bh: i32, r: Rect) {
    let cx = r.x as f32 + r.w as f32 * 0.5;
    let cy = r.y as f32 + r.h as f32 * 0.5;
    let rad = r.w.min(r.h) as f32 * 0.45;
    let x0 = (r.x - 1).max(0);
    let y0 = (r.y - 1).max(0);
    let x1 = (r.right() + 1).min(bw);
    let y1 = (r.bottom() + 1).min(bh);
    for y in y0..y1 {
        let py = y as f32 + 0.5 - cy;
        let row = (y * bw) as usize;
        for x in x0..x1 {
            let px = x as f32 + 0.5 - cx;
            let d = (px * px + py * py).sqrt();
            let idx = row + x as usize;
            // Outer seal ring + dashed inner circle + center vector nib diamond.
            let outer_ring = 1.0 - ((d - rad).abs() - 0.85).clamp(0.0, 1.0);
            let inner_ring = 1.0 - ((d - rad * 0.68).abs() - 0.55).clamp(0.0, 1.0);
            let nib = (px.abs() * 1.15 + py.abs() * 0.85) - rad * 0.44;
            let nib_cov = (0.7 - nib).clamp(0.0, 1.0);
            if outer_ring > 0.02 {
                buf[idx] = blend_pixel(buf[idx], 0x3b6cf6, outer_ring);
            } else if inner_ring > 0.02 {
                buf[idx] = blend_pixel(buf[idx], 0x7aa2f7, inner_ring * 0.85);
            }
            if nib_cov > 0.02 {
                let hole = (px * px + (py + rad * 0.06).powi(2)).sqrt() < rad * 0.11;
                if !hole {
                    buf[idx] = blend_pixel(buf[idx], 0xe2e8f0, nib_cov);
                }
            }
        }
    }
}

pub fn draw_text(hdc: HDC, font: HFONT, r: Rect, text: &str, rgb: u32, align: UINT) {
    if r.w <= 0 || r.h <= 0 || text.is_empty() {
        return;
    }
    let wtext = wide(text);
    let mut rc = r.to_win32();
    unsafe {
        let old = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, colorref(rgb));
        DrawTextW(hdc, wtext.as_ptr(), (wtext.len() - 1) as i32, &mut rc, align | DT_NOPREFIX);
        SelectObject(hdc, old);
    }
}

/// Blit straight BGRA image onto `mem_dc` clipped to `viewport` using fast GDI StretchDIBits.
pub fn blit_bgra_image(
    mem_dc: HDC,
    viewport: Rect,
    dx: i32,
    dy: i32,
    dw: i32,
    dh: i32,
    src_w: i32,
    src_h: i32,
    bgra: &[u8],
) {
    if dw <= 0 || dh <= 0 || src_w <= 0 || src_h <= 0 || bgra.len() != (src_w as usize) * (src_h as usize) * 4 {
        return;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: src_w,
            biHeight: -src_h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        bmiColors: [0],
    };
    unsafe {
        let saved = SaveDC(mem_dc);
        IntersectClipRect(mem_dc, viewport.x, viewport.y, viewport.right(), viewport.bottom());
        // Sharp crisp pixels when zoomed >= 100%, smooth downscaling when zoomed < 100%.
        let mode = if dw >= src_w && dh >= src_h { COLORONCOLOR } else { HALFTONE };
        SetStretchBltMode(mem_dc, mode);
        StretchDIBits(
            mem_dc,
            dx,
            dy,
            dw,
            dh,
            0,
            0,
            src_w,
            src_h,
            bgra.as_ptr() as *const c_void,
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        RestoreDC(mem_dc, saved);
    }
}

pub fn blend_overlay_image(
    mem_dc: HDC,
    viewport: Rect,
    dx: i32,
    dy: i32,
    dw: i32,
    dh: i32,
    overlay: &OverlayBitmap,
    opacity: f32,
) {
    let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    if dw <= 0 || dh <= 0 || alpha == 0 {
        return;
    }
    unsafe {
        let saved = SaveDC(mem_dc);
        IntersectClipRect(mem_dc, viewport.x, viewport.y, viewport.right(), viewport.bottom());
        let mode = if dw >= overlay.width && dh >= overlay.height { COLORONCOLOR } else { HALFTONE };
        SetStretchBltMode(mem_dc, mode);
        AlphaBlend(
            mem_dc,
            dx,
            dy,
            dw,
            dh,
            overlay.mem_dc,
            0,
            0,
            overlay.width,
            overlay.height,
            BLENDFUNCTION {
                BlendOp: AC_SRC_OVER,
                BlendFlags: 0,
                SourceConstantAlpha: alpha,
                AlphaFormat: AC_SRC_ALPHA,
            },
        );
        RestoreDC(mem_dc, saved);
    }
}

pub fn paint_vector_contours(
    mem_dc: HDC,
    viewport: Rect,
    origin_x: f64,
    origin_y: f64,
    zoom: f64,
    geometry: &openvector::contour_fitting::FittedGeometry,
    stroke_rgb: u32,
    stroke_width: i32,
) {
    if geometry.regions.is_empty() {
        return;
    }
    unsafe {
        let saved = SaveDC(mem_dc);
        IntersectClipRect(mem_dc, viewport.x, viewport.y, viewport.right(), viewport.bottom());
        let pen = CreatePen(PS_SOLID, stroke_width.clamp(1, 2), colorref(stroke_rgb));
        let old_pen = SelectObject(mem_dc, pen);
        let to_pt = |x: f64, y: f64| POINT {
            x: viewport.x + (origin_x + x * zoom).round() as i32,
            y: viewport.y + (origin_y + y * zoom).round() as i32,
        };
        for region in &geometry.regions {
            for edge in &region.edges {
                let n0 = match geometry.nodes.get(edge[3] as usize) {
                    Some(n) => n,
                    None => continue,
                };
                let n1 = match geometry.nodes.get(edge[4] as usize) {
                    Some(n) => n,
                    None => continue,
                };
                if edge[1] == 1 {
                    if let Some(cubic) = geometry.cubics.get(edge[0] as usize) {
                        let p = cubic.points;
                        let pts = [
                            to_pt(p[0], p[1]),
                            to_pt(p[2], p[3]),
                            to_pt(p[4], p[5]),
                            to_pt(p[6], p[7]),
                        ];
                        PolyBezier(mem_dc, pts.as_ptr(), 4);
                        continue;
                    }
                }
                let p0 = to_pt(n0.x, n0.y);
                let p1 = to_pt(n1.x, n1.y);
                MoveToEx(mem_dc, p0.x, p0.y, std::ptr::null_mut());
                LineTo(mem_dc, p1.x, p1.y);
            }
        }
        SelectObject(mem_dc, old_pen);
        DeleteObject(pen);
        RestoreDC(mem_dc, saved);
    }
}

pub fn paint_polyline(
    mem_dc: HDC,
    viewport: Rect,
    points: &[POINT],
    closed: bool,
    stroke_rgb: u32,
    stroke_width: i32,
) {
    if points.len() < 2 {
        return;
    }
    unsafe {
        let saved = SaveDC(mem_dc);
        IntersectClipRect(mem_dc, viewport.x, viewport.y, viewport.right(), viewport.bottom());
        let pen = CreatePen(PS_SOLID, stroke_width.clamp(1, 3), colorref(stroke_rgb));
        let old_pen = SelectObject(mem_dc, pen);
        MoveToEx(mem_dc, points[0].x, points[0].y, std::ptr::null_mut());
        for pt in &points[1..] {
            LineTo(mem_dc, pt.x, pt.y);
        }
        if closed && points.len() >= 3 {
            LineTo(mem_dc, points[0].x, points[0].y);
        }
        SelectObject(mem_dc, old_pen);
        DeleteObject(pen);
        RestoreDC(mem_dc, saved);
    }
}

pub fn paint_crosshair(mem_dc: HDC, viewport: Rect, cx: i32, cy: i32, stroke_rgb: u32) {
    if !viewport.contains(cx, cy) {
        return;
    }
    unsafe {
        let saved = SaveDC(mem_dc);
        IntersectClipRect(mem_dc, viewport.x, viewport.y, viewport.right(), viewport.bottom());
        let pen = CreatePen(PS_SOLID, 1, colorref(stroke_rgb));
        let old_pen = SelectObject(mem_dc, pen);
        MoveToEx(mem_dc, cx - 7, cy, std::ptr::null_mut());
        LineTo(mem_dc, cx + 8, cy);
        MoveToEx(mem_dc, cx, cy - 7, std::ptr::null_mut());
        LineTo(mem_dc, cx, cy + 8);
        SelectObject(mem_dc, old_pen);
        DeleteObject(pen);
        RestoreDC(mem_dc, saved);
    }
}

pub fn paint_dashed_line(mem_dc: HDC, viewport: Rect, x0: i32, y0: i32, x1: i32, y1: i32, stroke_rgb: u32) {
    unsafe {
        let saved = SaveDC(mem_dc);
        IntersectClipRect(mem_dc, viewport.x, viewport.y, viewport.right(), viewport.bottom());
        SetBkMode(mem_dc, TRANSPARENT);
        let pen = CreatePen(PS_DASH, 1, colorref(stroke_rgb));
        let old_pen = SelectObject(mem_dc, pen);
        MoveToEx(mem_dc, x0, y0, std::ptr::null_mut());
        LineTo(mem_dc, x1, y1);
        SelectObject(mem_dc, old_pen);
        DeleteObject(pen);
        RestoreDC(mem_dc, saved);
    }
}

/// Fallback crisp Win32 GDI vector fill renderer for extreme zoom levels (`> 30000 px`).
pub fn paint_vector_filled_gdi(
    mem_dc: HDC,
    clip: Rect,
    origin_x: f64,
    origin_y: f64,
    zoom: f64,
    geometry: &openvector::contour_fitting::FittedGeometry,
    fill_rgb: [u8; 3],
) {
    if geometry.regions.is_empty() || clip.w <= 0 || clip.h <= 0 {
        return;
    }
    let rgb_u32 = ((fill_rgb[0] as u32) << 16) | ((fill_rgb[1] as u32) << 8) | (fill_rgb[2] as u32);
    let to_pt = |x: f64, y: f64| POINT {
        x: (clip.x as f64 + origin_x + x * zoom).round().clamp(-32000.0, 32000.0) as i32,
        y: (clip.y as f64 + origin_y + y * zoom).round().clamp(-32000.0, 32000.0) as i32,
    };
    unsafe {
        let saved = SaveDC(mem_dc);
        IntersectClipRect(mem_dc, clip.x, clip.y, clip.right(), clip.bottom());
        SetPolyFillMode(mem_dc, ALTERNATE);
        let brush = CreateSolidBrush(colorref(rgb_u32));
        let old_brush = SelectObject(mem_dc, brush);
        BeginPath(mem_dc);
        for region in &geometry.regions {
            let mut started = false;
            for edge in &region.edges {
                let Some(n0) = geometry.nodes.get(edge[3] as usize) else { continue };
                let Some(n1) = geometry.nodes.get(edge[4] as usize) else { continue };
                if !started {
                    let p0 = to_pt(n0.x, n0.y);
                    MoveToEx(mem_dc, p0.x, p0.y, std::ptr::null_mut());
                    started = true;
                }
                if edge[1] == 1 {
                    if let Some(cubic) = geometry.cubics.get(edge[0] as usize) {
                        let p = cubic.points;
                        let pts = [to_pt(p[2], p[3]), to_pt(p[4], p[5]), to_pt(p[6], p[7])];
                        PolyBezierTo(mem_dc, pts.as_ptr(), 3);
                        continue;
                    }
                }
                let p1 = to_pt(n1.x, n1.y);
                LineTo(mem_dc, p1.x, p1.y);
            }
            if started {
                CloseFigure(mem_dc);
            }
        }
        EndPath(mem_dc);
        FillPath(mem_dc);
        SelectObject(mem_dc, old_brush);
        DeleteObject(brush);
        RestoreDC(mem_dc, saved);
    }
}

/// Draw a crisp curved Undo (`is_redo = false`) or Redo (`is_redo = true`) arrow icon inside `r`.
pub fn paint_undo_redo_icon(mem_dc: HDC, r: Rect, is_redo: bool, color_rgb: u32) {
    let cx = r.x + r.w / 2;
    let cy = r.y + r.h / 2;
    let dir = if is_redo { 1 } else { -1 };
    let px = |dx: i32| cx + dx * dir;
    let pts = [
        POINT { x: px(-6), y: cy + 5 },
        POINT { x: px(-8), y: cy - 3 },
        POINT { x: px(0), y: cy - 5 },
        POINT { x: px(6), y: cy - 1 },
    ];
    unsafe {
        let saved = SaveDC(mem_dc);
        let pen = CreatePen(PS_SOLID, 2, colorref(color_rgb));
        let old_pen = SelectObject(mem_dc, pen);
        PolyBezier(mem_dc, pts.as_ptr(), 4);
        // Arrowhead at (px(6), cy - 1) pointing along dir
        let tip_x = px(7);
        let tip_y = cy - 1;
        MoveToEx(mem_dc, px(3), cy - 5, std::ptr::null_mut());
        LineTo(mem_dc, tip_x, tip_y);
        LineTo(mem_dc, px(2), cy + 2);
        SelectObject(mem_dc, old_pen);
        DeleteObject(pen);
        RestoreDC(mem_dc, saved);
    }
}
