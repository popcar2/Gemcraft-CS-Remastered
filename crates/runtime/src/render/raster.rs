//! Scanline rasterizer: anti-aliased coverage of paths, and the stroker that
//! turns lines into fillable outlines.
//!
//! Coverage is computed on 4 sub-scanlines per pixel row (as Flash's own
//! high-quality anti-aliasing does), with exact horizontal coverage along
//! each sub-scanline. Both even-odd and non-zero fill rules are supported.

use crate::flash::geom::Mat;

/// Device-space line segment.
#[derive(Clone, Copy, Debug)]
pub struct Line {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rule {
    EvenOdd,
    NonZero,
}

/// Integer pixel rectangle, [x0, x1) x [y0, y1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl IRect {
    pub const EMPTY: IRect = IRect { x0: 0, y0: 0, x1: 0, y1: 0 };

    pub fn wh(w: i32, h: i32) -> IRect {
        IRect { x0: 0, y0: 0, x1: w, y1: h }
    }
    pub fn is_empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }
    pub fn intersect(&self, o: &IRect) -> IRect {
        let r = IRect { x0: self.x0.max(o.x0), y0: self.y0.max(o.y0), x1: self.x1.min(o.x1), y1: self.y1.min(o.y1) };
        if r.is_empty() {
            IRect::EMPTY
        } else {
            r
        }
    }
    pub fn w(&self) -> i32 {
        (self.x1 - self.x0).max(0)
    }
    pub fn h(&self) -> i32 {
        (self.y1 - self.y0).max(0)
    }
    /// The pixels touched by a float rectangle.
    pub fn cover(x0: f64, y0: f64, x1: f64, y1: f64) -> IRect {
        if !(x0 <= x1 && y0 <= y1) || !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() {
            return IRect::EMPTY;
        }
        let c = |v: f64| v.clamp(-1.0e7, 1.0e7);
        IRect { x0: c(x0).floor() as i32, y0: c(y0).floor() as i32, x1: c(x1).ceil() as i32, y1: c(y1).ceil() as i32 }
    }
}

// ------------------------------------------------------------------ path building

/// Collects device-space line segments; curves are flattened as they are added.
pub struct Path {
    pub lines: Vec<Line>,
    start: (f32, f32),
    cur: (f32, f32),
    open: bool,
}

/// Flattening tolerance in device pixels.
const TOL: f32 = 0.2;

impl Default for Path {
    fn default() -> Self {
        Path::new()
    }
}

impl Path {
    pub fn new() -> Path {
        Path { lines: Vec::new(), start: (0.0, 0.0), cur: (0.0, 0.0), open: false }
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.open = false;
    }

    pub fn move_to(&mut self, x: f32, y: f32) {
        self.start = (x, y);
        self.cur = (x, y);
        self.open = true;
    }

    pub fn line_to(&mut self, x: f32, y: f32) {
        let (x0, y0) = self.cur;
        if y0 != y || x0 != x {
            self.lines.push(Line { x0, y0, x1: x, y1: y });
        }
        self.cur = (x, y);
    }


    pub fn cubic_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        let (x0, y0) = self.cur;
        let dd = |a: f32, b: f32, c: f32| (a - 2.0 * b + c).abs();
        let d = dd(x0, c1x, c2x).max(dd(y0, c1y, c2y)).max(dd(c1x, c2x, x)).max(dd(c1y, c2y, y));
        let n = (((d * 0.75 / TOL).sqrt()).ceil() as usize).clamp(1, 256);
        for i in 1..n {
            let t = i as f32 / n as f32;
            let u = 1.0 - t;
            let px = u * u * u * x0 + 3.0 * u * u * t * c1x + 3.0 * u * t * t * c2x + t * t * t * x;
            let py = u * u * u * y0 + 3.0 * u * u * t * c1y + 3.0 * u * t * t * c2y + t * t * t * y;
            self.line_to(px, py);
        }
        self.line_to(x, y);
    }

    /// Close the current figure back to its start point.
    pub fn close(&mut self) {
        if self.open {
            let (x, y) = self.start;
            self.line_to(x, y);
        }
    }

}

pub fn quad_steps(x0: f32, y0: f32, cx: f32, cy: f32, x: f32, y: f32) -> usize {
    let d = (x0 - 2.0 * cx + x).abs().max((y0 - 2.0 * cy + y).abs());
    (((d / (4.0 * TOL)).sqrt()).ceil() as usize).clamp(1, 256)
}

/// Transform a point to device space as f32.
#[inline]
pub fn tp(m: &Mat, x: f64, y: f64) -> (f32, f32) {
    let (a, b) = m.apply(x, y);
    (a as f32, b as f32)
}

// ------------------------------------------------------------------ coverage

const SUB: usize = 4;
const SUB_W: f32 = 1.0 / SUB as f32;

struct Edge {
    ytop: f32,
    ybot: f32,
    /// x at ytop
    x: f32,
    dxdy: f32,
    dir: i32,
}

/// Reusable scratch buffers for the rasterizer.
#[derive(Default)]
pub struct Scratch {
    edges: Vec<Edge>,
    active: Vec<usize>,
    xs: Vec<(f32, i32)>,
    cov: Vec<f32>,
    diff: Vec<f32>,
}

/// Compute coverage of `lines` inside `clip` and hand each row's covered run
/// to `span(y, x0, coverage)` (coverage values in 0..=1).
pub fn rasterize(
    lines: &[Line],
    rule: Rule,
    clip: IRect,
    s: &mut Scratch,
    mut span: impl FnMut(i32, i32, &[f32]),
) {
    if clip.is_empty() || lines.is_empty() {
        return;
    }
    s.edges.clear();
    let (mut bx0, mut by0, mut bx1, mut by1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for l in lines {
        if !(l.x0.is_finite() && l.y0.is_finite() && l.x1.is_finite() && l.y1.is_finite()) {
            continue;
        }
        bx0 = bx0.min(l.x0.min(l.x1));
        bx1 = bx1.max(l.x0.max(l.x1));
        if l.y0 == l.y1 {
            continue;
        }
        let (ytop, ybot, xt, xb, dir) =
            if l.y0 < l.y1 { (l.y0, l.y1, l.x0, l.x1, 1) } else { (l.y1, l.y0, l.x1, l.x0, -1) };
        by0 = by0.min(ytop);
        by1 = by1.max(ybot);
        let dxdy = (xb - xt) / (ybot - ytop);
        s.edges.push(Edge { ytop, ybot, x: xt, dxdy, dir });
    }
    if s.edges.is_empty() {
        return;
    }
    let ry0 = (by0.floor() as i32).max(clip.y0);
    let ry1 = (by1.ceil() as i32).min(clip.y1);
    let cx0 = (bx0.floor() as i32).max(clip.x0);
    let cx1 = (bx1.ceil() as i32 + 1).min(clip.x1);
    if ry0 >= ry1 || cx0 >= cx1 {
        return;
    }
    s.edges.sort_by(|a, b| a.ytop.partial_cmp(&b.ytop).unwrap_or(std::cmp::Ordering::Equal));
    let w = (cx1 - cx0) as usize;
    s.cov.clear();
    s.cov.resize(w + 1, 0.0);
    s.diff.clear();
    s.diff.resize(w + 2, 0.0);
    s.active.clear();
    let mut next = 0usize;
    let (fx0, fx1) = (cx0 as f32, cx1 as f32);
    for y in ry0..ry1 {
        let mut minx = usize::MAX;
        let mut maxx = 0usize;
        for k in 0..SUB {
            let sy = y as f32 + (k as f32 + 0.5) * SUB_W;
            while next < s.edges.len() && s.edges[next].ytop <= sy {
                s.active.push(next);
                next += 1;
            }
            let edges = &s.edges;
            s.active.retain(|&i| edges[i].ybot > sy);
            if s.active.is_empty() {
                continue;
            }
            s.xs.clear();
            for &i in &s.active {
                let e = &edges[i];
                if e.ytop <= sy {
                    s.xs.push((e.x + (sy - e.ytop) * e.dxdy, e.dir));
                }
            }
            s.xs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let mut wind = 0i32;
            let mut i = 0;
            while i < s.xs.len() {
                let (xa, d) = s.xs[i];
                let was_in = inside(rule, wind);
                wind += d;
                let now_in = inside(rule, wind);
                if !was_in && now_in {
                    // find where the run ends
                    let mut j = i + 1;
                    let mut wj = wind;
                    let mut xb = xa;
                    while j < s.xs.len() {
                        wj += s.xs[j].1;
                        if !inside(rule, wj) {
                            xb = s.xs[j].0;
                            break;
                        }
                        j += 1;
                    }
                    if j >= s.xs.len() {
                        break;
                    }
                    wind = wj;
                    i = j + 1;
                    // accumulate [xa, xb) clipped
                    let a = xa.max(fx0);
                    let b = xb.min(fx1);
                    if b > a {
                        let a = a - fx0;
                        let b = b - fx0;
                        let ia = a as usize;
                        let ib = (b as usize).min(w - 1);
                        minx = minx.min(ia);
                        maxx = maxx.max(ib);
                        if ia == ib {
                            s.cov[ia] += (b - a) * SUB_W;
                        } else {
                            s.cov[ia] += (ia as f32 + 1.0 - a) * SUB_W;
                            s.diff[ia + 1] += SUB_W;
                            s.diff[ib] -= SUB_W;
                            s.cov[ib] += (b - ib as f32) * SUB_W;
                        }
                    }
                    continue;
                }
                i += 1;
            }
        }
        if minx > maxx {
            if next >= s.edges.len() && s.active.is_empty() {
                break;
            }
            continue;
        }
        // resolve the running sums into final coverage for the row
        let mut run = 0.0f32;
        for (c, d) in s.cov[minx..=maxx].iter_mut().zip(&mut s.diff[minx..=maxx]) {
            run += *d;
            *d = 0.0;
            // min and max, not branches: sums land just over 1 at random
            *c = (*c + run).max(0.0).min(1.0);
        }
        s.diff[maxx + 1] = 0.0;
        span(y, cx0 + minx as i32, &s.cov[minx..=maxx]);
        s.cov[minx..=maxx].fill(0.0);
    }
}

#[inline]
fn inside(rule: Rule, w: i32) -> bool {
    match rule {
        Rule::EvenOdd => w & 1 != 0,
        Rule::NonZero => w != 0,
    }
}

// ------------------------------------------------------------------ stroking

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cap {
    Round,
    None,
    Square,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Join {
    Round,
    Bevel,
    Miter(f32),
}

pub struct StrokeStyle {
    /// device-space width
    pub width: f32,
    pub start_cap: Cap,
    pub end_cap: Cap,
    pub join: Join,
}

/// Outline a polyline into `out` as closed polygons, each oriented the same
/// way, so that filling `out` with the non-zero rule gives their union.
pub fn stroke(pts: &[(f32, f32)], closed: bool, st: &StrokeStyle, out: &mut Vec<Line>) {
    // drop repeated points
    let mut p: Vec<(f32, f32)> = Vec::with_capacity(pts.len());
    for &q in pts {
        if p.last().map_or(true, |l: &(f32, f32)| (l.0 - q.0).abs() > 1e-4 || (l.1 - q.1).abs() > 1e-4) {
            p.push(q);
        }
    }
    let hw = st.width * 0.5;
    if hw <= 0.0 {
        return;
    }
    if p.len() == 1 {
        // a dot: only caps draw it
        let (x, y) = p[0];
        match st.start_cap {
            Cap::Round => circle(x, y, hw, out),
            Cap::Square => poly(&[(x - hw, y - hw), (x + hw, y - hw), (x + hw, y + hw), (x - hw, y + hw)], out),
            Cap::None => {}
        }
        return;
    }
    if p.len() < 2 {
        return;
    }
    let closed = closed && p.len() > 2;
    if closed && p.first() == p.last() {
        p.pop();
    }
    let n = p.len();
    let segs = if closed { n } else { n - 1 };
    let dir = |i: usize| {
        let a = p[i % n];
        let b = p[(i + 1) % n];
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let l = (dx * dx + dy * dy).sqrt();
        (dx / l, dy / l)
    };
    for i in 0..segs {
        let a = p[i];
        let b = p[(i + 1) % n];
        let (dx, dy) = dir(i);
        let (nx, ny) = (-dy * hw, dx * hw);
        let (mut a, mut b) = (a, b);
        if !closed && st.start_cap == Cap::Square && i == 0 {
            a = (a.0 - dx * hw, a.1 - dy * hw);
        }
        if !closed && st.end_cap == Cap::Square && i == segs - 1 {
            b = (b.0 + dx * hw, b.1 + dy * hw);
        }
        poly(&[(a.0 + nx, a.1 + ny), (b.0 + nx, b.1 + ny), (b.0 - nx, b.1 - ny), (a.0 - nx, a.1 - ny)], out);
    }
    // joins
    let joins: Vec<usize> = if closed { (0..n).collect() } else { (1..n - 1).collect() };
    for j in joins {
        let (d0x, d0y) = dir((j + n - 1) % n);
        let (d1x, d1y) = dir(j);
        let c = p[j];
        let cross = d0x * d1y - d0y * d1x;
        let dot = d0x * d1x + d0y * d1y;
        if cross.abs() < 1e-6 && dot > 0.0 {
            continue;
        }
        // outer side: normals point away from the turn
        let s = if cross > 0.0 { -1.0 } else { 1.0 };
        let n0 = (-d0y * hw * s, d0x * hw * s);
        let n1 = (-d1y * hw * s, d1x * hw * s);
        let p0 = (c.0 + n0.0, c.1 + n0.1);
        let p1 = (c.0 + n1.0, c.1 + n1.1);
        let small = dot > 0.985; // under ~10 degrees: a bevel looks identical
        match st.join {
            Join::Round if !small => circle(c.0, c.1, hw, out),
            Join::Miter(limit) => {
                // miter length relative to half width: 1 / cos(theta / 2)
                let cos_half = ((1.0 + dot) * 0.5).max(0.0).sqrt();
                if cos_half > 1e-4 && 1.0 / cos_half <= limit.max(1.0) {
                    let mx = (n0.0 + n1.0) * 0.5;
                    let my = (n0.1 + n1.1) * 0.5;
                    let ml = (mx * mx + my * my).sqrt();
                    let k = hw / cos_half / ml.max(1e-6);
                    let m = (c.0 + mx * k, c.1 + my * k);
                    poly(&[c, p0, m, p1], out);
                } else {
                    poly(&[c, p0, p1], out);
                }
            }
            _ => poly(&[c, p0, p1], out),
        }
    }
    if !closed {
        if st.start_cap == Cap::Round {
            circle(p[0].0, p[0].1, hw, out);
        }
        if st.end_cap == Cap::Round {
            circle(p[n - 1].0, p[n - 1].1, hw, out);
        }
    }
}

/// Append a closed polygon, oriented with positive area.
fn poly(pts: &[(f32, f32)], out: &mut Vec<Line>) {
    let mut area = 0.0;
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        area += a.0 * b.1 - b.0 * a.1;
    }
    if area.abs() < 1e-9 {
        return;
    }
    let k = pts.len();
    for i in 0..k {
        let (a, b) = if area > 0.0 { (pts[i], pts[(i + 1) % k]) } else { (pts[(i + 1) % k], pts[i]) };
        out.push(Line { x0: a.0, y0: a.1, x1: b.0, y1: b.1 });
    }
}

fn circle(x: f32, y: f32, r: f32, out: &mut Vec<Line>) {
    let n = ((r * 8.0).sqrt().ceil() as usize * 4).clamp(8, 96);
    let mut pts = Vec::with_capacity(n);
    for i in 0..n {
        let a = i as f64 * std::f64::consts::TAU / n as f64;
        pts.push((x + r * libm::cos(a) as f32, y + r * libm::sin(a) as f32));
    }
    poly(&pts, out);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn total(lines: &[Line], rule: Rule) -> f32 {
        let mut s = Scratch::default();
        let mut sum = 0.0;
        rasterize(lines, rule, IRect::wh(64, 64), &mut s, |_, _, c| sum += c.iter().sum::<f32>());
        sum
    }

    fn rect(p: &mut Path, x: f32, y: f32, w: f32, h: f32) {
        p.move_to(x, y);
        p.line_to(x + w, y);
        p.line_to(x + w, y + h);
        p.line_to(x, y + h);
        p.close();
    }

    #[test]
    fn rectangle_area_is_exact() {
        let mut p = Path::new();
        rect(&mut p, 2.25, 3.5, 10.5, 7.0);
        assert!((total(&p.lines, Rule::EvenOdd) - 73.5).abs() < 0.01);
    }

    #[test]
    fn even_odd_cuts_a_hole_and_non_zero_does_not() {
        let mut p = Path::new();
        rect(&mut p, 0.0, 0.0, 10.0, 10.0);
        rect(&mut p, 2.0, 2.0, 4.0, 4.0);
        assert!((total(&p.lines, Rule::EvenOdd) - 84.0).abs() < 0.01);
        assert!((total(&p.lines, Rule::NonZero) - 100.0).abs() < 0.01);
    }

    #[test]
    fn stroke_of_a_square_outline() {
        let st = StrokeStyle { width: 2.0, start_cap: Cap::None, end_cap: Cap::None, join: Join::Miter(3.0) };
        let mut out = Vec::new();
        stroke(&[(10.0, 10.0), (30.0, 10.0), (30.0, 30.0), (10.0, 30.0)], true, &st, &mut out);
        // 22x22 outer minus 18x18 inner
        assert!((total(&out, Rule::NonZero) - (484.0 - 324.0)).abs() < 0.5);
    }

    #[test]
    fn clip_limits_coverage() {
        let mut p = Path::new();
        rect(&mut p, -10.0, -10.0, 100.0, 100.0);
        assert!((total(&p.lines, Rule::NonZero) - 64.0 * 64.0).abs() < 0.01);
    }
}
