//! Pure-Rust monochrome bitmap-to-vector tracer following Peter Selinger's
//! Potrace algorithm (path decomposition with XOR parity holes, optimal
//! minimum-vertex polygon, corner/smooth cubic classification via `alphamax`,
//! and consecutive curve merging via `opttolerance`).

use crate::contour_fitting::{Cubic, FitRegion, FittedEdge, FittedGeometry};
use crate::fitting::FitNode;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PotraceConfig {
    /// Suppress speckles up to this pixel area (Inkscape "Пятна").
    pub turdsize: usize,
    /// Corner threshold in [0.0, 1.334] (Inkscape "Сглаживание углов", default 1.0).
    pub alphamax: f64,
    /// Only apply full `alphamax` smoothing to corners whose shorter leg <= `smooth_max_step` px
    /// (0.0 = apply uniformly to all corners like classic Potrace).
    pub smooth_max_step: f64,
    /// Merge consecutive smooth Bezier segments within `opttolerance`.
    pub opticurve: bool,
    /// Curve optimization tolerance in [0.0, 1.0] (Inkscape "Оптимизация", default 0.2).
    pub opttolerance: f64,
}

impl Default for PotraceConfig {
    fn default() -> Self {
        Self {
            turdsize: 2,
            alphamax: 1.0,
            smooth_max_step: 0.0,
            opticurve: true,
            opttolerance: 0.2,
        }
    }
}

/// Original grayscale luminance map used for subpixel boundary alignment (`L(x, y) == threshold`).
#[derive(Clone, Copy)]
pub struct LumaEdgeGuide<'a> {
    pub width: usize,
    pub height: usize,
    pub lum: &'a [u8],
    pub threshold: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DPoint {
    x: f64,
    y: f64,
}

impl DPoint {
    const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IPoint {
    x: i32,
    y: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum CurveTag {
    Corner(DPoint, DPoint),
    Bezier(DPoint, DPoint, DPoint),
}

#[derive(Clone, Debug)]
struct TracedLoop {
    is_outer: bool,
    area: usize,
    bbox: [i32; 4],
    segments: Vec<CurveTag>,
}

/// Trace a binary foreground mask (`true` = black ink, `false` = white background)
/// into OpenVector's `FittedGeometry` preserving all nested holes via `parent` links.
pub fn trace_binary_potrace(
    width: usize,
    height: usize,
    black: &[bool],
    config: PotraceConfig,
) -> Result<FittedGeometry, String> {
    trace_binary_potrace_guided(width, height, black, config, None)
}

/// Trace a binary mask with optional subpixel grayscale edge snapping against `luma_guide`.
pub fn trace_binary_potrace_guided(
    width: usize,
    height: usize,
    black: &[bool],
    config: PotraceConfig,
    luma_guide: Option<LumaEdgeGuide<'_>>,
) -> Result<FittedGeometry, String> {
    if width == 0 || height == 0 || width.checked_mul(height) != Some(black.len()) {
        return Err("Potrace requires a non-empty binary mask matching width * height.".into());
    }
    let alphamax = config.alphamax.clamp(0.0, 1.334);
    let opttolerance = config.opttolerance.clamp(0.0, 1.0);
    let smooth_max_step = config.smooth_max_step.clamp(0.0, 64.0);
    let guide = luma_guide.filter(|g| g.width == width && g.height == height && g.lum.len() == width * height);

    let raw_loops = decompose_paths(width, height, black, config.turdsize);
    let mut traced = Vec::with_capacity(raw_loops.len());
    for raw in raw_loops {
        if let Some(loop_curves) = vectorize_grid_loop(
            &raw,
            alphamax,
            smooth_max_step,
            config.opticurve,
            opttolerance,
            guide.as_ref(),
        ) {
            traced.push(loop_curves);
        }
    }

    Ok(build_fitted_geometry(width, height, &traced))
}

struct RawLoop {
    pts: Vec<IPoint>,
    is_outer: bool,
    area: usize,
    bbox: [i32; 4],
}

fn decompose_paths(width: usize, height: usize, orig: &[bool], turdsize: usize) -> Vec<RawLoop> {
    let mut bm = orig.to_vec();
    let mut loops = Vec::new();
    let mut crossings: Vec<(i32, i32)> = Vec::new();
    let mut pts: Vec<IPoint> = Vec::with_capacity(256);
    let w = width as i32;
    let h = height as i32;

    let pixel_at = |bm: &[bool], x: i32, y: i32| -> bool {
        if x < 0 || y < 0 || x >= w || y >= h {
            false
        } else {
            bm[y as usize * width + x as usize]
        }
    };

    for py in 0..h {
        for px in 0..w {
            if !bm[py as usize * width + px as usize] {
                continue;
            }
            let is_outer = orig[py as usize * width + px as usize];
            let start_x = px;
            let start_y = py;
            let mut vx = start_x;
            let mut vy = start_y;
            let mut dx = 0i32;
            let mut dy = 1i32;
            pts.clear();
            let mut min_x = vx;
            let mut min_y = vy;
            let mut max_x = vx;
            let mut max_y = vy;

            let max_steps = (width + 2) * (height + 2) * 4;
            loop {
                pts.push(IPoint { x: vx, y: vy });
                min_x = min_x.min(vx);
                min_y = min_y.min(vy);
                max_x = max_x.max(vx);
                max_y = max_y.max(vy);

                vx += dx;
                vy += dy;
                if (vx == start_x && vy == start_y) || pts.len() >= max_steps {
                    break;
                }

                // Keep black on the left of the directed boundary segment.
                let (lx, ly, rx, ry) = match (dx, dy) {
                    (0, 1) => (vx, vy, vx - 1, vy),
                    (1, 0) => (vx, vy - 1, vx, vy),
                    (0, -1) => (vx - 1, vy - 1, vx, vy - 1),
                    _ => (vx - 1, vy, vx - 1, vy - 1), // (-1, 0)
                };
                let left = pixel_at(&bm, lx, ly);
                let right = pixel_at(&bm, rx, ry);
                if right && !left {
                    // Saddle checkerboard: minority turn keeps diagonal strokes connected on outer paths.
                    if is_outer {
                        let ndx = -dy;
                        let ndy = dx;
                        dx = ndx;
                        dy = ndy;
                    } else {
                        let ndx = dy;
                        let ndy = -dx;
                        dx = ndx;
                        dy = ndy;
                    }
                } else if right {
                    // Both black ahead -> turn right.
                    let ndx = -dy;
                    let ndy = dx;
                    dx = ndx;
                    dy = ndy;
                } else if !left {
                    // Both white ahead -> turn left.
                    let ndx = dy;
                    let ndy = -dx;
                    dx = ndx;
                    dy = ndy;
                }
            }

            // XOR interior pixels using exact scanline crossings of vertical segments.
            if max_y > min_y {
                crossings.clear();
                let n = pts.len();
                let mut area2: i64 = 0;
                for i in 0..n {
                    let a = pts[i];
                    let b = pts[(i + 1) % n];
                    area2 += a.x as i64 * b.y as i64 - b.x as i64 * a.y as i64;
                    if a.x == b.x && a.y != b.y {
                        let row = a.y.min(b.y);
                        if row >= 0 && row < h {
                            crossings.push((row, a.x));
                        }
                    }
                }
                crossings.sort_unstable();
                for pair in crossings.chunks_exact(2) {
                    if pair[0].0 != pair[1].0 {
                        continue;
                    }
                    let row_offset = pair[0].0 as usize * width;
                    let x0 = pair[0].1.max(0) as usize;
                    let x1 = pair[1].1.min(w) as usize;
                    for x in x0..x1 {
                        bm[row_offset + x] = !bm[row_offset + x];
                    }
                }
                let area = (area2.abs() / 2) as usize;
                if area > turdsize && pts.len() >= 4 {
                    loops.push(RawLoop {
                        pts: pts.clone(),
                        is_outer,
                        area,
                        bbox: [min_x, min_y, max_x, max_y],
                    });
                }
            }
        }
    }
    loops
}

#[derive(Clone, Copy, Default)]
struct Sums {
    x: f64,
    y: f64,
    xy: f64,
    x2: f64,
    y2: f64,
}

fn sign(v: i32) -> i32 {
    if v > 0 { 1 } else if v < 0 { -1 } else { 0 }
}

fn xprod_i(a: IPoint, b: IPoint) -> i64 {
    a.x as i64 * b.y as i64 - a.y as i64 * b.x as i64
}

fn xprod_f(a: DPoint, b: DPoint) -> f64 {
    a.x * b.y - a.y * b.x
}

fn dpara(p0: DPoint, p1: DPoint, p2: DPoint) -> f64 {
    let x1 = p1.x - p0.x;
    let y1 = p1.y - p0.y;
    let x2 = p2.x - p0.x;
    let y2 = p2.y - p0.y;
    x1 * y2 - x2 * y1
}

fn ddist(p: DPoint, q: DPoint) -> f64 {
    ((p.x - q.x).powi(2) + (p.y - q.y).powi(2)).sqrt()
}

fn interval(lambda: f64, a: DPoint, b: DPoint) -> DPoint {
    DPoint::new(a.x + lambda * (b.x - a.x), a.y + lambda * (b.y - a.y))
}

fn bezier(t: f64, p0: DPoint, p1: DPoint, p2: DPoint, p3: DPoint) -> DPoint {
    let s = 1.0 - t;
    DPoint::new(
        s * s * s * p0.x + 3.0 * (s * s * t) * p1.x + 3.0 * (s * t * t) * p2.x + t * t * t * p3.x,
        s * s * s * p0.y + 3.0 * (s * s * t) * p1.y + 3.0 * (s * t * t) * p2.y + t * t * t * p3.y,
    )
}

fn bezier_deriv(t: f64, p0: DPoint, p1: DPoint, p2: DPoint, p3: DPoint) -> DPoint {
    let s = 1.0 - t;
    DPoint::new(
        3.0 * (s * s * (p1.x - p0.x) + 2.0 * s * t * (p2.x - p1.x) + t * t * (p3.x - p2.x)),
        3.0 * (s * s * (p1.y - p0.y) + 2.0 * s * t * (p2.y - p1.y) + t * t * (p3.y - p2.y)),
    )
}

fn cyclic(a: i32, b: i32, c: i32) -> bool {
    if a <= c {
        a <= b && b < c
    } else {
        a <= b || b < c
    }
}

fn vectorize_grid_loop(
    raw: &RawLoop,
    alphamax: f64,
    smooth_max_step: f64,
    opticurve: bool,
    opttolerance: f64,
    luma_guide: Option<&LumaEdgeGuide<'_>>,
) -> Option<TracedLoop> {
    let n = raw.pts.len();
    if n < 4 {
        return None;
    }
    let pt = &raw.pts;
    let x0 = pt[0].x as f64;
    let y0 = pt[0].y as f64;

    // 1. Prefix sums for O(1) least-squares penalty queries.
    let mut sums = vec![Sums::default(); n + 1];
    for i in 0..n {
        let x = pt[i].x as f64 - x0;
        let y = pt[i].y as f64 - y0;
        sums[i + 1] = Sums {
            x: sums[i].x + x,
            y: sums[i].y + y,
            xy: sums[i].xy + x * y,
            x2: sums[i].x2 + x * x,
            y2: sums[i].y2 + y * y,
        };
    }

    // 2. Furthest straight-segment reachability (`lon[i]`) within ±0.5px pixel tube.
    let mut nc = vec![0usize; n];
    let mut k = 0usize;
    for i in (0..n).rev() {
        if pt[i].x != pt[k].x && pt[i].y != pt[k].y {
            k = (i + 1) % n;
        }
        nc[i] = k;
    }

    let mut pivk = vec![0usize; n];
    for i in (0..n).rev() {
        let mut ct = [0i32; 4];
        let mut cur = IPoint { x: 0, y: 0 };
        let mut off = IPoint { x: 0, y: 0 };
        let mut dir = (3 + 3 * (pt[(i + 1) % n].x - pt[i].x) + (pt[(i + 1) % n].y - pt[i].y)) / 2;
        ct[dir as usize] += 1;
        let mut c0 = IPoint { x: 0, y: 0 };
        let mut c1 = IPoint { x: 0, y: 0 };
        let mut k = (i + 1) % n;
        let mut k1 = i;
        let mut found = false;
        loop {
            dir = (3 + 3 * sign(pt[k].x - pt[k1].x) + sign(pt[k].y - pt[k1].y)) / 2;
            ct[dir as usize] += 1;
            if ct[0] > 0 && ct[1] > 0 && ct[2] > 0 && ct[3] > 0 {
                pivk[i] = k1;
                found = true;
                break;
            }
            cur.x = pt[k].x - pt[i].x;
            cur.y = pt[k].y - pt[i].y;
            if xprod_i(c0, cur) < 0 || xprod_i(c1, cur) > 0 {
                break;
            }
            if cur.x.abs() <= 1 && cur.y.abs() <= 1 {
                // Within 1px square, no constraint update needed yet.
            } else {
                off.x = cur.x + (if cur.y >= 0 && (cur.y > 0 || cur.x < 0) { 1 } else { -1 });
                off.y = cur.y + (if cur.x <= 0 && (cur.x < 0 || cur.y < 0) { 1 } else { -1 });
                if xprod_i(c0, off) >= 0 {
                    c0 = off;
                }
                off.x = cur.x + (if cur.y <= 0 && (cur.y < 0 || cur.x < 0) { 1 } else { -1 });
                off.y = cur.y + (if cur.x >= 0 && (cur.x > 0 || cur.y < 0) { 1 } else { -1 });
                if xprod_i(c1, off) <= 0 {
                    c1 = off;
                }
            }
            k1 = k;
            k = nc[k1];
            if !cyclic(k as i32, i as i32, k1 as i32) {
                break;
            }
        }
        if !found {
            let dk = IPoint {
                x: sign(pt[k].x - pt[k1].x),
                y: sign(pt[k].y - pt[k1].y),
            };
            cur.x = pt[k1].x - pt[i].x;
            cur.y = pt[k1].y - pt[i].y;
            let a = xprod_i(c0, cur);
            let b = xprod_i(c0, dk);
            let c = xprod_i(c1, cur);
            let d = xprod_i(c1, dk);
            let mut j = 10_000_000i64;
            if b < 0 {
                j = (a / -b).min(j);
            }
            if d > 0 {
                j = (-c / d).min(j);
            }
            pivk[i] = (k1 + j.max(0) as usize) % n;
        }
    }

    let mut lon = vec![0usize; n];
    let mut j = pivk[n - 1];
    lon[n - 1] = j;
    for i in (0..n - 1).rev() {
        if cyclic((i + 1) as i32, pivk[i] as i32, j as i32) {
            j = pivk[i];
        }
        lon[i] = j;
    }
    let mut i = n - 1;
    while cyclic(lon[i] as i32, i as i32, j as i32) {
        lon[i] = j;
        if i == 0 {
            break;
        }
        i -= 1;
    }

    // 3. Minimum-vertex polygon via DP (`best_polygon`).
    let penalty3 = |i: usize, j: usize| -> f64 {
        let mut r = 0usize;
        let (j_idx, k_inc) = if j >= n { (j - n, 1usize) } else { (j, 0usize) };
        let k = sums[j_idx + 1].x - sums[i].x + k_inc as f64 * sums[n].x;
        let l = sums[j_idx + 1].y - sums[i].y + k_inc as f64 * sums[n].y;
        let x2 = sums[j_idx + 1].x2 - sums[i].x2 + k_inc as f64 * sums[n].x2;
        let xy = sums[j_idx + 1].xy - sums[i].xy + k_inc as f64 * sums[n].xy;
        let y2 = sums[j_idx + 1].y2 - sums[i].y2 + k_inc as f64 * sums[n].y2;
        let count = (j + 1 - i) as f64;
        let _ = &mut r;
        let px_avg = (pt[i].x + pt[j % n].x) as f64 / 2.0 - x0;
        let py_avg = (pt[i].y + pt[j % n].y) as f64 / 2.0 - y0;
        let ey = (pt[j % n].x - pt[i].x) as f64;
        let ex = -(pt[j % n].y - pt[i].y) as f64;
        let a = (x2 - 2.0 * k * px_avg) / count + px_avg * px_avg;
        let b = (xy - k * py_avg - l * px_avg) / count + px_avg * py_avg;
        let c = (y2 - 2.0 * l * py_avg) / count + py_avg * py_avg;
        let s = ex * ex * a + 2.0 * ex * ey * b + ey * ey * c;
        s.max(0.0).sqrt()
    };

    let mut clip0 = vec![0usize; n];
    for i in 0..n {
        let mut c = (lon[(i + n - 1) % n] + n - 1) % n;
        if c == i {
            c = (i + 1) % n;
        }
        clip0[i] = if c < i { n } else { c };
    }

    let mut clip1 = vec![0usize; n + 1];
    let mut j = 1usize;
    for i in 0..n {
        while j <= clip0[i] {
            clip1[j] = i;
            j += 1;
        }
    }

    let mut seg0 = vec![0usize; n + 1];
    let mut seg1 = vec![0usize; n + 1];
    let mut j = 0usize;
    let mut i = 0usize;
    while i < n {
        seg0[j] = i;
        i = clip0[i];
        j += 1;
    }
    seg0[j] = n;
    let m = j;

    let mut i = n;
    let mut j = m;
    while j > 0 {
        seg1[j] = i;
        i = clip1[i];
        j -= 1;
    }
    seg1[0] = 0;

    let mut pen = vec![0.0f64; n + 1];
    let mut prev = vec![0usize; n + 1];
    pen[0] = 0.0;
    for j in 1..=m {
        for i in seg1[j]..=seg0[j] {
            let mut best = -1.0f64;
            let mut best_k = seg0[j - 1];
            let mut k = seg0[j - 1];
            loop {
                if k < clip1[i] {
                    break;
                }
                let thispen = penalty3(k, i) + pen[k];
                if best < 0.0 || thispen < best {
                    best_k = k;
                    best = thispen;
                }
                if k == 0 {
                    break;
                }
                k -= 1;
            }
            prev[i] = best_k;
            pen[i] = best;
        }
    }

    let mut po = vec![0usize; m];
    let mut i = n;
    for j in (0..m).rev() {
        i = prev[i];
        po[j] = i;
    }
    if m < 3 {
        return None;
    }

    // 4. Adjust polygon vertices (`adjust_vertices`) via least-squares edge lines + quadform box clamp.
    let mut ctr = vec![DPoint::new(0.0, 0.0); m];
    let mut dir = vec![DPoint::new(0.0, 0.0); m];
    for i in 0..m {
        let mut j = po[(i + 1) % m];
        if j < po[i] {
            j += n;
        }
        let (c, d) = point_slope(pt, &sums, x0, y0, po[i], j);
        ctr[i] = c;
        dir[i] = d;
    }

    let mut q = vec![DPoint::new(0.0, 0.0); m];
    for i in 0..m {
        let j = (i + 1) % m;
        let vx = pt[po[j]].x as f64;
        let vy = pt[po[j]].y as f64;
        let det = xprod_f(dir[i], dir[j]);
        if det.abs() > 1e-6 {
            let c_diff = DPoint::new(ctr[j].x - ctr[i].x, ctr[j].y - ctr[i].y);
            let t = xprod_f(c_diff, dir[j]) / det;
            let cand = DPoint::new(ctr[i].x + t * dir[i].x, ctr[i].y + t * dir[i].y);
            if (cand.x - vx).abs() <= 0.5 && (cand.y - vy).abs() <= 0.5 {
                q[j] = cand;
                continue;
            }
        }
        // Constrained minimum of squared perpendicular distance to lines `i` and `j` on [vx-0.5, vx+0.5]^2.
        q[j] = optimize_vertex_in_box(vx, vy, ctr[i], dir[i], ctr[j], dir[j]);
    }

    // 4b. Subpixel grayscale edge snapping: slide vertices along local luminance gradient toward `L == threshold`.
    if let Some(guide) = luma_guide {
        for j in 0..m {
            let vx = pt[po[j]].x as f64;
            let vy = pt[po[j]].y as f64;
            q[j] = snap_vertex_to_luma(q[j], vx, vy, guide);
        }
    }

    // 5. Smooth corners (`smooth`) using Potrace's L-inf box distance + `alphamax` + optional step-size limit.
    let mut curve: Vec<CurveTag> = Vec::with_capacity(m);
    for i in 0..m {
        let j = (i + 1) % m;
        let k = (i + 2) % m;
        let p4 = interval(0.5, q[k], q[j]);
        let denom = ddenom(q[i], q[k]);
        let alpha = if denom.abs() > 1e-9 {
            let d = (dpara(q[i], q[j], q[k]) / denom).abs();
            if d > 1.0 {
                (4.0 / 3.0) * (1.0 - 1.0 / d)
            } else {
                0.0
            }
        } else {
            4.0 / 3.0
        };
        let local_alphamax = if smooth_max_step > 0.0 {
            let v1x = q[j].x - q[i].x;
            let v1y = q[j].y - q[i].y;
            let v2x = q[k].x - q[j].x;
            let v2y = q[k].y - q[j].y;
            let l1 = (v1x * v1x + v1y * v1y).sqrt();
            let l2 = (v2x * v2x + v2y * v2y).sqrt();
            let leg = l1.min(l2);
            let cos_turn = if l1 > 1e-9 && l2 > 1e-9 {
                (v1x * v2x + v1y * v2y) / (l1 * l2)
            } else {
                -1.0
            };
            // Keep sharp geometric turns crisp when both legs exceed `smooth_max_step`;
            // keep gentle curve segments (`cos_turn >= 0.78`, <~38 deg) smooth.
            if leg > smooth_max_step && cos_turn <= 0.25 {
                0.0
            } else if leg > smooth_max_step && cos_turn < 0.78 {
                alphamax.min(0.45)
            } else {
                alphamax
            }
        } else {
            alphamax
        };
        if alpha >= local_alphamax {
            curve.push(CurveTag::Corner(q[j], p4));
        } else {
            let a_clamped = alpha.clamp(0.55, 1.0);
            let p2 = interval(0.5 + 0.5 * a_clamped, q[i], q[j]);
            let p3 = interval(0.5 + 0.5 * a_clamped, q[k], q[j]);
            curve.push(CurveTag::Bezier(p2, p3, p4));
        }
    }

    // 6. Curve optimization (`opticurve`): greedy multi-segment cubic Bezier merging with wrap-around.
    let segments = if opticurve && opttolerance > 0.0 {
        optimize_curves(&curve, opttolerance)
    } else {
        curve
    };

    Some(TracedLoop {
        is_outer: raw.is_outer,
        area: raw.area,
        bbox: raw.bbox,
        segments,
    })
}

fn sample_luma_and_grad(guide: &LumaEdgeGuide<'_>, x: f64, y: f64) -> (f64, f64, f64) {
    let fx = (x - 0.5).clamp(0.0, (guide.width - 1) as f64);
    let fy = (y - 0.5).clamp(0.0, (guide.height - 1) as f64);
    let x0 = (fx.floor() as usize).min(guide.width.saturating_sub(2));
    let y0 = (fy.floor() as usize).min(guide.height.saturating_sub(2));
    let x1 = (x0 + 1).min(guide.width - 1);
    let y1 = (y0 + 1).min(guide.height - 1);
    let tx = (fx - x0 as f64).clamp(0.0, 1.0);
    let ty = (fy - y0 as f64).clamp(0.0, 1.0);

    let l00 = guide.lum[y0 * guide.width + x0] as f64;
    let l10 = guide.lum[y0 * guide.width + x1] as f64;
    let l01 = guide.lum[y1 * guide.width + x0] as f64;
    let l11 = guide.lum[y1 * guide.width + x1] as f64;

    let top = l00 + tx * (l10 - l00);
    let bot = l01 + tx * (l11 - l01);
    let val = top + ty * (bot - top);
    let gx = (1.0 - ty) * (l10 - l00) + ty * (l11 - l01);
    let gy = (1.0 - tx) * (l01 - l00) + tx * (l11 - l10);
    (val, gx, gy)
}

fn snap_vertex_to_luma(mut p: DPoint, vx: f64, vy: f64, guide: &LumaEdgeGuide<'_>) -> DPoint {
    if guide.width < 2 || guide.height < 2 {
        return p;
    }
    let w = guide.width as f64;
    let h = guide.height as f64;
    let pin_x = vx <= 0.0 || vx >= w;
    let pin_y = vy <= 0.0 || vy >= h;
    if pin_x && pin_y {
        return DPoint::new(vx, vy);
    }

    let target = guide.threshold as f64;
    let min_x = (vx - 0.48).max(0.0);
    let max_x = (vx + 0.48).min(w);
    let min_y = (vy - 0.48).max(0.0);
    let max_y = (vy + 0.48).min(h);
    const MAX_STEP_PX: f64 = 0.35;

    for _ in 0..3 {
        let (val, gx, gy) = sample_luma_and_grad(guide, p.x, p.y);
        let err = (val - target).abs();
        if err < 0.25 {
            break;
        }
        let eff_gx = if pin_x { 0.0 } else { gx };
        let eff_gy = if pin_y { 0.0 } else { gy };
        let g2 = eff_gx * eff_gx + eff_gy * eff_gy;
        if g2 < 25.0 {
            break;
        }
        let inv_g2 = (target - val) / g2;
        let mut dx = inv_g2 * eff_gx;
        let mut dy = inv_g2 * eff_gy;
        let dist = (dx * dx + dy * dy).sqrt();
        if dist > MAX_STEP_PX {
            let scale = MAX_STEP_PX / dist;
            dx *= scale;
            dy *= scale;
        }

        let cand = DPoint::new(
            if pin_x { vx } else { (p.x + dx).clamp(min_x, max_x) },
            if pin_y { vy } else { (p.y + dy).clamp(min_y, max_y) },
        );
        let (next_val, _, _) = sample_luma_and_grad(guide, cand.x, cand.y);
        if (next_val - target).abs() <= err {
            p = cand;
        } else {
            // Half-step backtracking protects thin 1px strokes from jumping onto the opposite edge.
            let half = DPoint::new(
                if pin_x { vx } else { (p.x + 0.5 * dx).clamp(min_x, max_x) },
                if pin_y { vy } else { (p.y + 0.5 * dy).clamp(min_y, max_y) },
            );
            let (half_val, _, _) = sample_luma_and_grad(guide, half.x, half.y);
            if (half_val - target).abs() < err {
                p = half;
            } else {
                break;
            }
        }
    }
    p
}

fn ddenom(p0: DPoint, p2: DPoint) -> f64 {
    let dx = p2.x - p0.x;
    let dy = p2.y - p0.y;
    let rx = if dy > 0.0 { -1.0 } else if dy < 0.0 { 1.0 } else { 0.0 };
    let ry = if dx > 0.0 { 1.0 } else if dx < 0.0 { -1.0 } else { 0.0 };
    ry * dx - rx * dy
}

fn optimize_vertex_in_box(
    vx: f64,
    vy: f64,
    c0: DPoint,
    d0: DPoint,
    c1: DPoint,
    d1: DPoint,
) -> DPoint {
    // Normals n0, n1 to the two fitted lines; minimize sum of squared perpendicular distances
    // on the 1x1 pixel cell [vx-0.5, vx+0.5] x [vy-0.5, vy+0.5].
    let n0 = DPoint::new(-d0.y, d0.x);
    let n1 = DPoint::new(-d1.y, d1.x);
    let a = n0.x * n0.x + n1.x * n1.x;
    let b = n0.x * n0.y + n1.x * n1.y;
    let c = n0.y * n0.y + n1.y * n1.y;
    let r0 = n0.x * (vx - c0.x) + n0.y * (vy - c0.y);
    let r1 = n1.x * (vx - c1.x) + n1.y * (vy - c1.y);
    let g = n0.x * r0 + n1.x * r1;
    let h = n0.y * r0 + n1.y * r1;
    let eval = |dx: f64, dy: f64| -> f64 {
        let e0 = n0.x * dx + n0.y * dy + r0;
        let e1 = n1.x * dx + n1.y * dy + r1;
        e0 * e0 + e1 * e1
    };

    let mut best_dx = 0.0;
    let mut best_dy = 0.0;
    let mut best_err = eval(0.0, 0.0);

    let mut consider = |dx: f64, dy: f64| {
        let dx = dx.clamp(-0.5, 0.5);
        let dy = dy.clamp(-0.5, 0.5);
        let err = eval(dx, dy);
        if err < best_err {
            best_err = err;
            best_dx = dx;
            best_dy = dy;
        }
    };

    // Unconstrained interior minimum (if it exists)
    let det = a * c - b * b;
    if det.abs() > 1e-9 {
        consider((-c * g + b * h) / det, (b * g - a * h) / det);
    }
    // Check each of the 4 edges of [-0.5, 0.5]^2
    if c > 1e-9 {
        consider(-0.5, -(h - 0.5 * b) / c);
        consider(0.5, -(h + 0.5 * b) / c);
    }
    if a > 1e-9 {
        consider(-(g - 0.5 * b) / a, -0.5);
        consider(-(g + 0.5 * b) / a, 0.5);
    }
    for cx in [-0.5, 0.5] {
        for cy in [-0.5, 0.5] {
            consider(cx, cy);
        }
    }
    DPoint::new(vx + best_dx, vy + best_dy)
}

fn point_slope(
    pt: &[IPoint],
    sums: &[Sums],
    x0: f64,
    y0: f64,
    i: usize,
    j: usize,
) -> (DPoint, DPoint) {
    let n = pt.len();
    // `sums[j_idx + 1] - sums[i]` covers inclusive index range i..=j, so count = j - i + 1.
    let r = (j - i + 1) as f64;
    let k_inc = if j >= n { 1.0 } else { 0.0 };
    let j_idx = j % n;
    let sx = sums[j_idx + 1].x - sums[i].x + k_inc * sums[n].x;
    let sy = sums[j_idx + 1].y - sums[i].y + k_inc * sums[n].y;
    let sx2 = sums[j_idx + 1].x2 - sums[i].x2 + k_inc * sums[n].x2;
    let sxy = sums[j_idx + 1].xy - sums[i].xy + k_inc * sums[n].xy;
    let sy2 = sums[j_idx + 1].y2 - sums[i].y2 + k_inc * sums[n].y2;
    let mx = sx / r;
    let my = sy / r;
    let a = sx2 / r - mx * mx;
    let b = sxy / r - mx * my;
    let c = sy2 / r - my * my;
    let lambda2 = (a + c + ((a - c).powi(2) + 4.0 * b * b).sqrt()) * 0.5;
    let (dx, dy) = if (a - lambda2).abs() > (c - lambda2).abs() {
        (b, lambda2 - a)
    } else {
        (lambda2 - c, b)
    };
    let len = (dx * dx + dy * dy).sqrt();
    let dir = if len > 1e-9 {
        DPoint::new(dx / len, dy / len)
    } else {
        DPoint::new(1.0, 0.0)
    };
    (DPoint::new(x0 + mx, y0 + my), dir)
}

fn segment_end(seg: CurveTag) -> DPoint {
    match seg {
        CurveTag::Corner(_, end) | CurveTag::Bezier(_, _, end) => end,
    }
}

fn try_merge_bezier_run_with_err(
    ordered: &[CurveTag],
    initial_start: DPoint,
    end_idx: usize,
    start_idx: usize,
    tolerance: f64,
) -> Option<(CurveTag, f64)> {
    let count = end_idx - start_idx + 1;
    if count < 2 {
        return None;
    }
    let p0 = initial_start;
    let (c1_first, _, _) = match ordered[start_idx] {
        CurveTag::Bezier(c1, c2, end) => (c1, c2, end),
        CurveTag::Corner(_, _) => return None,
    };
    let (_, c2_last, p3) = match ordered[end_idx] {
        CurveTag::Bezier(c1, c2, end) => (c1, c2, end),
        CurveTag::Corner(_, _) => return None,
    };

    let chord = ddist(p0, p3);
    if chord <= 1e-4 {
        return None;
    }

    let t0x = c1_first.x - p0.x;
    let t0y = c1_first.y - p0.y;
    let t0_len = (t0x * t0x + t0y * t0y).sqrt();
    let t3x = c2_last.x - p3.x;
    let t3y = c2_last.y - p3.y;
    let t3_len = (t3x * t3x + t3y * t3y).sqrt();
    if t0_len <= 1e-6 || t3_len <= 1e-6 {
        return None;
    }
    let u0 = DPoint::new(t0x / t0_len, t0y / t0_len);
    let u3 = DPoint::new(t3x / t3_len, t3y / t3_len);

    // Reject arcs turning more than ~110 deg or containing an inflection relative to the chord.
    let fwd_dot = u0.x * (-u3.x) + u0.y * (-u3.y);
    if fwd_dot < -0.35 {
        return None;
    }
    let s0 = dpara(p0, DPoint::new(p0.x + u0.x, p0.y + u0.y), p3);
    let s1 = dpara(p0, DPoint::new(p3.x + u3.x, p3.y + u3.y), p3);
    if (s0 > 1e-6 && s1 < -1e-6) || (s0 < -1e-6 && s1 > 1e-6) {
        return None;
    }

    // Sample interior points along the Bezier chain and parameterize by cumulative chord length.
    let mut samples: Vec<DPoint> = Vec::with_capacity(count * 4);
    let mut seg_start = p0;
    for seg in &ordered[start_idx..=end_idx] {
        let (c1, c2, seg_end) = match *seg {
            CurveTag::Bezier(c1, c2, end) => (c1, c2, end),
            CurveTag::Corner(_, _) => return None,
        };
        for &u in &[0.25, 0.5, 0.75, 1.0] {
            samples.push(bezier(u, seg_start, c1, c2, seg_end));
        }
        seg_start = seg_end;
    }
    // Exclude final endpoint `p3` from interior least-squares samples.
    samples.pop();
    if samples.is_empty() {
        return None;
    }

    let mut cum = Vec::with_capacity(samples.len() + 1);
    let mut total_len = 0.0;
    let mut prev = p0;
    for &q in &samples {
        total_len += ddist(prev, q);
        cum.push(total_len);
        prev = q;
    }
    total_len += ddist(prev, p3);
    if total_len <= 1e-6 {
        return None;
    }

    // Solve 2x2 normal equations for optimal handle lengths (alpha, beta) along (u0, u3).
    let mut m00 = 0.0;
    let mut m01 = 0.0;
    let mut m11 = 0.0;
    let mut rhs0 = 0.0;
    let mut rhs1 = 0.0;
    for (idx, &q) in samples.iter().enumerate() {
        let t = cum[idx] / total_len;
        let s = 1.0 - t;
        let b0_w = s * s * s + 3.0 * s * s * t;
        let b3_w = 3.0 * s * t * t + t * t * t;
        let base_x = b0_w * p0.x + b3_w * p3.x;
        let base_y = b0_w * p0.y + b3_w * p3.y;
        let dx = q.x - base_x;
        let dy = q.y - base_y;

        let wa = 3.0 * s * s * t;
        let wb = 3.0 * s * t * t;
        let ax = wa * u0.x;
        let ay = wa * u0.y;
        let bx = wb * u3.x;
        let by = wb * u3.y;

        m00 += ax * ax + ay * ay;
        m01 += ax * bx + ay * by;
        m11 += bx * bx + by * by;
        rhs0 += ax * dx + ay * dy;
        rhs1 += bx * dx + by * dy;
    }

    let det = m00 * m11 - m01 * m01;
    if det.abs() <= 1e-12 {
        return None;
    }
    let alpha = (rhs0 * m11 - rhs1 * m01) / det;
    let beta = (m00 * rhs1 - m01 * rhs0) / det;
    if !(alpha > 0.02 * chord && beta > 0.02 * chord && alpha <= 1.25 * chord && beta <= 1.25 * chord) {
        return None;
    }

    let new_c1 = DPoint::new(p0.x + alpha * u0.x, p0.y + alpha * u0.y);
    let new_c2 = DPoint::new(p3.x + beta * u3.x, p3.y + beta * u3.y);

    // Ensure every sampled point stays within orthogonal tolerance of the merged cubic.
    let mut max_err = 0.0f64;
    for (idx, &q) in samples.iter().enumerate() {
        let t = cum[idx] / total_len;
        let fit = bezier(t, p0, new_c1, new_c2, p3);
        let mut err = ddist(fit, q);
        if err > tolerance {
            let deriv = bezier_deriv(t, p0, new_c1, new_c2, p3);
            let d2 = deriv.x * deriv.x + deriv.y * deriv.y;
            if d2 > 1e-9 {
                let dt = ((fit.x - q.x) * deriv.x + (fit.y - q.y) * deriv.y) / d2;
                let t2 = (t - dt).clamp(0.0, 1.0);
                let fit2 = bezier(t2, p0, new_c1, new_c2, p3);
                let err2 = ddist(fit2, q);
                if err2 < err {
                    err = err2;
                }
            }
        }
        if err > tolerance {
            return None;
        }
        max_err = max_err.max(err);
    }

    Some((CurveTag::Bezier(new_c1, new_c2, p3), max_err))
}

/// Shortest-path DP optimization across a contiguous slice of `Bezier` segments `ordered[run_start..run_end]`.
/// Returns `(optimized_segments, first_span_len)`.
fn dp_optimize_bezier_run(
    ordered: &[CurveTag],
    run_start: usize,
    run_end: usize,
    tolerance: f64,
) -> (Vec<CurveTag>, usize) {
    let m = ordered.len();
    let k = run_end - run_start;
    if k < 2 {
        return (ordered[run_start..run_end].to_vec(), k);
    }

    let run_initial_pt = segment_end(ordered[(run_start + m - 1) % m]);
    let seg_start = |local_idx: usize| -> DPoint {
        if local_idx == 0 {
            run_initial_pt
        } else {
            segment_end(ordered[run_start + local_idx - 1])
        }
    };

    const MAX_SPAN: usize = 16;
    let mut best_count = vec![usize::MAX; k + 1];
    let mut best_err = vec![f64::INFINITY; k + 1];
    let mut choice: Vec<Option<(usize, CurveTag)>> = vec![None; k + 1];
    best_count[0] = 0;
    best_err[0] = 0.0;

    for i in 0..k {
        if best_count[i] == usize::MAX {
            continue;
        }
        let next_count = best_count[i] + 1;
        // 1. Keep single original segment.
        let single_err = best_err[i];
        if next_count < best_count[i + 1] || (next_count == best_count[i + 1] && single_err < best_err[i + 1]) {
            best_count[i + 1] = next_count;
            best_err[i + 1] = single_err;
            choice[i + 1] = Some((i, ordered[run_start + i]));
        }
        // 2. Try merging 2..=MAX_SPAN consecutive Bezier segments.
        let start_pt = seg_start(i);
        let max_j = (i + MAX_SPAN).min(k);
        for j in (i + 1)..max_j {
            let Some((merged, err)) =
                try_merge_bezier_run_with_err(ordered, start_pt, run_start + j, run_start + i, tolerance)
            else {
                break;
            };
            let cand_err = best_err[i] + err;
            if next_count < best_count[j + 1] || (next_count == best_count[j + 1] && cand_err < best_err[j + 1]) {
                best_count[j + 1] = next_count;
                best_err[j + 1] = cand_err;
                choice[j + 1] = Some((i, merged));
            }
        }
    }

    let mut out = Vec::with_capacity(best_count[k].min(k));
    let mut cur = k;
    let mut first_span = k;
    while cur > 0 {
        let (prev, seg) = choice[cur].expect("DP always has single-segment fallback");
        if prev == 0 {
            first_span = cur;
        }
        out.push(seg);
        cur = prev;
    }
    out.reverse();
    (out, first_span)
}

fn optimize_curves(segments: &[CurveTag], tolerance: f64) -> Vec<CurveTag> {
    let m = segments.len();
    if m < 4 || tolerance <= 0.0 {
        return segments.to_vec();
    }

    // Start immediately after a Corner when one exists so smooth runs don't split across index 0.
    let start_offset = segments
        .iter()
        .position(|s| matches!(s, CurveTag::Corner(_, _)))
        .map(|pos| (pos + 1) % m)
        .unwrap_or(0);
    let ordered: Vec<CurveTag> = (0..m).map(|k| segments[(start_offset + k) % m]).collect();

    // Closed smooth loop with no corners: run DP once to locate an optimal breakpoint, then re-run
    // rotated to that breakpoint so the arbitrary pixel start index never splits an arc.
    if start_offset == 0 && ordered.iter().all(|s| matches!(s, CurveTag::Bezier(_, _, _))) {
        let (pass1, first_span) = dp_optimize_bezier_run(&ordered, 0, m, tolerance);
        let mut best = if first_span > 0 && first_span < m {
            let rotated: Vec<CurveTag> = (0..m).map(|k| ordered[(first_span + k) % m]).collect();
            let (pass2, _) = dp_optimize_bezier_run(&rotated, 0, m, tolerance);
            if pass2.len() <= pass1.len() { pass2 } else { pass1 }
        } else {
            pass1
        };
        while best.len() >= 4 {
            let pair = [best[best.len() - 1], best[0]];
            let pair_start = segment_end(best[best.len() - 2]);
            if let Some((merged, _)) = try_merge_bezier_run_with_err(&pair, pair_start, 1, 0, tolerance) {
                best[0] = merged;
                best.pop();
            } else {
                break;
            }
        }
        return best;
    }

    let mut out = Vec::with_capacity(m);
    let mut i = 0usize;
    while i < m {
        if !matches!(ordered[i], CurveTag::Bezier(_, _, _)) {
            out.push(ordered[i]);
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < m && matches!(ordered[j], CurveTag::Bezier(_, _, _)) {
            j += 1;
        }
        let (optimized, _) = dp_optimize_bezier_run(&ordered, i, j, tolerance);
        out.extend(optimized);
        i = j;
    }
    out
}

fn build_fitted_geometry(width: usize, height: usize, loops: &[TracedLoop]) -> FittedGeometry {
    let mut nodes: Vec<FitNode> = Vec::new();
    let mut cubics: Vec<Cubic> = Vec::new();
    let mut regions: Vec<FitRegion> = Vec::new();

    if loops.is_empty() {
        // Emit a valid single white background region when artwork is completely blank.
        nodes.extend([
            FitNode { x: 0.0, y: 0.0, kind: 0, cubic: -1 },
            FitNode { x: width as f64, y: 0.0, kind: 0, cubic: -1 },
            FitNode { x: width as f64, y: height as f64, kind: 0, cubic: -1 },
            FitNode { x: 0.0, y: height as f64, kind: 0, cubic: -1 },
        ]);
        regions.push(FitRegion {
            bgra: [255, 255, 255, 255],
            pixel_count: (width * height) as i32,
            color_index: 0,
            parent: -1,
            contour: vec![0, 1, 2, 3],
            boundary: Vec::new(),
            edges: (0..4)
                .map(|i| [i as i64, 0, -1, i as i64, ((i + 1) % 4) as i64, i as i64, ((i + 1) % 4) as i64])
                .collect(),
        });
        return FittedGeometry { cubic_storage_slots: 0, cubics, nodes, regions };
    }

    // Determine parent index for holes (`!is_outer`) and nested islands (`is_outer` inside a hole).
    // Sort indices by area ascending so the first enclosing loop of opposite parity is the tightest parent.
    let mut by_area: Vec<usize> = (0..loops.len()).collect();
    by_area.sort_unstable_by_key(|&i| loops[i].area);
    let mut parents = vec![-1i32; loops.len()];
    for pos in 0..by_area.len() {
        let idx = by_area[pos];
        let lp = &loops[idx];
        let probe = segment_end(lp.segments[0]);
        for &cand_idx in &by_area[pos + 1..] {
            let cand = &loops[cand_idx];
            if cand.area <= lp.area || cand.is_outer == lp.is_outer {
                continue;
            }
            if probe.x >= cand.bbox[0] as f64
                && probe.x <= cand.bbox[2] as f64
                && probe.y >= cand.bbox[1] as f64
                && probe.y <= cand.bbox[3] as f64
                && loop_contains_point(cand, probe)
            {
                parents[idx] = cand_idx as i32;
                break;
            }
        }
    }

    // Build regions first so edge neighbors can reference parent region indices accurately.
    for (idx, lp) in loops.iter().enumerate() {
        let mut pts: Vec<(DPoint, Option<(DPoint, DPoint, DPoint)>)> = Vec::new();
        let m = lp.segments.len();
        let mut prev_end = segment_end(lp.segments[m - 1]);
        for &seg in &lp.segments {
            match seg {
                CurveTag::Corner(corner, end) => {
                    if ddist(prev_end, corner) > 1e-4 {
                        pts.push((prev_end, None));
                    }
                    if ddist(corner, end) > 1e-4 {
                        pts.push((corner, None));
                    }
                    prev_end = end;
                }
                CurveTag::Bezier(c1, c2, end) => {
                    pts.push((prev_end, Some((c1, c2, end))));
                    prev_end = end;
                }
            }
        }
        if pts.len() < 3 {
            // Degenerate tiny polygon fallback: ensure at least 3 contour nodes.
            pts.clear();
            let b = lp.bbox;
            pts.push((DPoint::new(b[0] as f64, b[1] as f64), None));
            pts.push((DPoint::new(b[2] as f64, b[1] as f64), None));
            pts.push((DPoint::new(b[2] as f64, b[3] as f64), None));
            pts.push((DPoint::new(b[0] as f64, b[3] as f64), None));
        }

        let base_node = nodes.len();
        let count = pts.len();
        for (k, (p, _)) in pts.iter().enumerate() {
            let _ = k;
            nodes.push(FitNode { x: p.x, y: p.y, kind: 0, cubic: -1 });
        }

        let neighbor = parents[idx] as i64;
        let mut contour = Vec::with_capacity(count);
        let mut edges: Vec<FittedEdge> = Vec::with_capacity(count);
        for k in 0..count {
            let next_k = (k + 1) % count;
            let n0 = base_node + k;
            let n1 = base_node + next_k;
            contour.push(n0);
            if let Some((c1, c2, _)) = pts[k].1 {
                let cubic_idx = cubics.len();
                let p0 = pts[k].0;
                let p3 = pts[next_k].0;
                cubics.push(Cubic {
                    index: cubic_idx,
                    points: [p0.x, p0.y, c1.x, c1.y, c2.x, c2.y, p3.x, p3.y],
                });
                edges.push([cubic_idx as i64, 1, neighbor, n0 as i64, n1 as i64, k as i64, next_k as i64]);
            } else {
                edges.push([k as i64, 0, neighbor, n0 as i64, n1 as i64, k as i64, next_k as i64]);
            }
        }

        regions.push(FitRegion {
            bgra: if lp.is_outer { [0, 0, 0, 255] } else { [255, 255, 255, 255] },
            pixel_count: lp.area as i32,
            color_index: if lp.is_outer { 0 } else { 1 },
            parent: parents[idx],
            contour,
            boundary: Vec::new(),
            edges,
        });
    }

    FittedGeometry {
        cubic_storage_slots: cubics.len(),
        cubics,
        nodes,
        regions,
    }
}

fn loop_contains_point(lp: &TracedLoop, point: DPoint) -> bool {
    let mut inside = false;
    let m = lp.segments.len();
    let mut prev = segment_end(lp.segments[m - 1]);
    for &seg in &lp.segments {
        let vertices: [DPoint; 2] = match seg {
            CurveTag::Corner(corner, end) => [corner, end],
            CurveTag::Bezier(c1, c2, end) => [bezier(0.5, prev, c1, c2, end), end],
        };
        for curr in vertices {
            if (prev.y > point.y) != (curr.y > point.y)
                && point.x < (point.y - prev.y) * (curr.x - prev.x) / (curr.y - prev.y) + prev.x
            {
                inside = !inside;
            }
            prev = curr;
        }
    }
    inside
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svg::export_stamp_svg;
    use crate::vector_output::VectorOutputInput;

    #[test]
    fn traces_hollow_letter_o_preserving_hole_and_speckle_filter() {
        let w = 24usize;
        let h = 24usize;
        let mut mask = vec![false; w * h];
        // Hollow square O at 4..20 with hole 8..16
        for y in 4..20 {
            for x in 4..20 {
                if !(8..16).contains(&x) || !(8..16).contains(&y) {
                    mask[y * w + x] = true;
                }
            }
        }
        // 1px speckle in corner
        mask[1 * w + 1] = true;

        let geometry = trace_binary_potrace(w, h, &mask, PotraceConfig::default()).unwrap();
        assert_eq!(geometry.regions.len(), 2);
        assert_eq!(geometry.regions[0].bgra, [0, 0, 0, 255]);
        assert_eq!(geometry.regions[1].bgra, [255, 255, 255, 255]);
        assert_eq!(geometry.regions[1].parent, 0);

        let svg = export_stamp_svg(&VectorOutputInput::new(&geometry, w as i64, h as i64)).unwrap();
        assert_eq!(svg.matches("<path ").count(), 1);
        assert_eq!(svg.matches("M ").count(), 2);
        assert!(svg.contains("fill=\"#000000\""));
        assert!(svg.contains("fill-rule=\"evenodd\""));
    }

    #[test]
    fn nested_island_inside_hole_keeps_three_loops() {
        let w = 30usize;
        let h = 30usize;
        let mut mask = vec![false; w * h];
        for y in 2..28 {
            for x in 2..28 {
                let in_hole = (7..23).contains(&x) && (7..23).contains(&y);
                let in_island = (12..18).contains(&x) && (12..18).contains(&y);
                if !in_hole || in_island {
                    mask[y * w + x] = true;
                }
            }
        }
        let geometry = trace_binary_potrace(w, h, &mask, PotraceConfig::default()).unwrap();
        assert_eq!(geometry.regions.len(), 3);
        let svg = export_stamp_svg(&VectorOutputInput::new(&geometry, w as i64, h as i64)).unwrap();
        assert_eq!(svg.matches("M ").count(), 3);
    }

    #[test]
    fn blank_image_produces_valid_empty_stamp_svg() {
        let mask = vec![false; 100];
        let geometry = trace_binary_potrace(10, 10, &mask, PotraceConfig::default()).unwrap();
        let svg = export_stamp_svg(&VectorOutputInput::new(&geometry, 10, 10)).unwrap();
        assert_eq!(svg.matches("<path ").count(), 0);
        assert!(svg.contains("</svg>"));
    }

    #[test]
    fn smooth_max_step_keeps_large_corner_sharp_while_smoothing_tiny_step() {
        // L-shape with long 16px legs plus a tiny 1px notch on top edge.
        let w = 24usize;
        let h = 24usize;
        let mut mask = vec![false; w * h];
        for y in 4..20 {
            for x in 4..20 {
                mask[y * w + x] = true;
            }
        }
        // Carve 1px notch on top-left interior edge so a tiny step exists alongside large corners.
        mask[4 * w + 10] = false;

        let sharp_large = trace_binary_potrace(
            w,
            h,
            &mask,
            PotraceConfig {
                turdsize: 0,
                alphamax: 1.334,
                smooth_max_step: 3.0,
                opticurve: false,
                opttolerance: 0.0,
            },
        )
        .unwrap();
        let all_rounded = trace_binary_potrace(
            w,
            h,
            &mask,
            PotraceConfig {
                turdsize: 0,
                alphamax: 1.334,
                smooth_max_step: 0.0,
                opticurve: false,
                opttolerance: 0.0,
            },
        )
        .unwrap();
        // Large corners stay straight edges when `smooth_max_step = 3.0` instead of turning all into cubics.
        assert!(sharp_large.cubics.len() < all_rounded.cubics.len());
    }

    #[test]
    fn subpixel_edge_snap_aligns_boundary_between_pixels() {
        let w = 12usize;
        let h = 12usize;
        let mut lum = vec![255u8; w * h];
        for y in 3..9 {
            for x in 3..9 {
                lum[y * w + x] = if x == 3 || x == 8 || y == 3 || y == 8 { 140 } else { 0 };
            }
        }
        // With threshold = 160, the continuous boundary sits partway inside the outer 140..255 gray transition.
        let mask_low: Vec<bool> = lum.iter().map(|&v| v <= 160).collect();
        let snapped = trace_binary_potrace_guided(
            w,
            h,
            &mask_low,
            PotraceConfig { turdsize: 0, alphamax: 1.0, smooth_max_step: 0.0, opticurve: false, opttolerance: 0.0 },
            Some(LumaEdgeGuide { width: w, height: h, lum: &lum, threshold: 160 }),
        )
        .unwrap();
        let min_x = snapped.nodes.iter().map(|n| n.x).fold(f64::INFINITY, f64::min);
        assert!(min_x > 2.9 && min_x < 3.45, "expected subpixel snapped left edge, got {min_x}");
    }

    #[test]
    fn subpixel_snap_handles_gentle_gradient_and_pins_image_borders() {
        let w = 10usize;
        let h = 10usize;
        let mut lum = vec![255u8; w * h];
        // Black square touching left image border (x=0..4) with a gentle gradient at x=4 (145) -> x=5 (175).
        for y in 2..8 {
            for x in 0..4 {
                lum[y * w + x] = 0;
            }
            lum[y * w + 4] = 145;
            lum[y * w + 5] = 175;
        }
        let threshold = 160u8;
        let mask: Vec<bool> = lum.iter().map(|&v| v <= threshold).collect();
        let snapped = trace_binary_potrace_guided(
            w,
            h,
            &mask,
            PotraceConfig { turdsize: 0, alphamax: 0.0, smooth_max_step: 0.0, opticurve: false, opttolerance: 0.0 },
            Some(LumaEdgeGuide { width: w, height: h, lum: &lum, threshold }),
        )
        .unwrap();
        let min_x = snapped.nodes.iter().map(|n| n.x).fold(f64::INFINITY, f64::min);
        assert!(min_x.abs() < 1e-6, "border vertex at x=0 must stay pinned, got {min_x}");
        let max_x = snapped.nodes.iter().map(|n| n.x).fold(f64::NEG_INFINITY, f64::max);
        assert!(max_x > 4.7 && max_x <= 5.48, "expected gentle-gradient snap near x=5.0, got {max_x}");
    }

    #[test]
    fn optimize_curves_merges_smooth_circle_segments_with_wraparound() {
        let w = 64usize;
        let h = 64usize;
        let mut mask = vec![false; w * h];
        for y in 0..h {
            for x in 0..w {
                let dx = x as f64 + 0.5 - 32.0;
                let dy = y as f64 + 0.5 - 32.0;
                if dx * dx + dy * dy <= 22.0 * 22.0 {
                    mask[y * w + x] = true;
                }
            }
        }
        let unopt = trace_binary_potrace(
            w,
            h,
            &mask,
            PotraceConfig { turdsize: 0, alphamax: 1.0, smooth_max_step: 0.0, opticurve: false, opttolerance: 0.0 },
        )
        .unwrap();
        let opt = trace_binary_potrace(
            w,
            h,
            &mask,
            PotraceConfig { turdsize: 0, alphamax: 1.0, smooth_max_step: 0.0, opticurve: true, opttolerance: 0.25 },
        )
        .unwrap();
        assert!(
            opt.cubics.len() * 2 <= unopt.cubics.len(),
            "expected multi-segment Bezier merge on circle: opt={} vs unopt={}",
            opt.cubics.len(),
            unopt.cubics.len()
        );
        assert!(opt.cubics.len() >= 4, "circle must retain >= 4 smooth cubics");
    }

    #[test]
    fn smooth_max_step_preserves_5px_90deg_corner_above_4px_step() {
        let w = 20usize;
        let h = 20usize;
        let mut mask = vec![false; w * h];
        // L-shape with 5px arms (outer legs > 4px, inner step = 5px).
        for y in 4..14 {
            for x in 4..9 {
                mask[y * w + x] = true;
            }
        }
        for y in 9..14 {
            for x in 9..14 {
                mask[y * w + x] = true;
            }
        }
        let geo = trace_binary_potrace(
            w,
            h,
            &mask,
            PotraceConfig { turdsize: 0, alphamax: 1.0, smooth_max_step: 4.0, opticurve: false, opttolerance: 0.0 },
        )
        .unwrap();
        assert_eq!(geo.cubics.len(), 0, "all 90-degree corners with >=5px legs must stay crisp");
    }
}
