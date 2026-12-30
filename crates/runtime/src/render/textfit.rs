//! Fitting small text to the pixels, as Flash's own text drawing does.
//!
//! Flash stands each line of text on a whole row of pixels, makes the small
//! letters a whole number of rows high and draws thin strokes heavier than
//! their exact coverage. Without it a letter's horizontal strokes, thinner
//! than a pixel at the original 1088x612, fall between two rows and come out
//! as two faint ones: parts of letters seem to be missing, and which ones
//! changes with every place the text is moved to.
//!
//! Only upright text is fitted. At high resolutions there is little to fit
//! and nothing is made heavier. GCCS_NO_TEXT_FIT=1 turns it off.

use super::raster::Line;
use crate::flash::geom::Mat;

fn on() -> bool {
    !crate::log::env_flag!("GCCS_NO_TEXT_FIT")
}

/// The whole pixel nearest to `v`. Halves go up, also when they are a hair
/// under (sums of the same places must not come out on different sides).
#[inline]
pub fn whole(v: f64) -> f64 {
    (v + 0.5 + 1e-6).floor()
}

fn upright(m: &Mat) -> bool {
    m.b == 0.0 && m.c == 0.0 && m.a > 0.0 && m.d > 0.0
}

/// Where a text drawn with `m` goes: moved to whole pixels if upright.
pub fn placed(m: &Mat) -> Mat {
    if !upright(m) || !on() {
        return *m;
    }
    Mat { tx: whole(m.tx), ty: whole(m.ty), ..*m }
}

/// The matrix of a glyph at (x, y) (baseline) of a text drawn with `m`.
/// `small`: height of the font's small letters at this size, in the units
/// of the text (0: unknown).
pub fn glyph(m: &Mat, scale: f64, x: f64, y: f64, small: f64) -> Mat {
    let g = m.mul(&Mat { a: scale, b: 0.0, c: 0.0, d: scale, tx: x, ty: y });
    if !upright(m) || !on() {
        return g;
    }
    let rows = small * m.d;
    let fit = if rows > 0.0 { whole(rows).max(1.0) / rows } else { 1.0 };
    // (letters smaller than any that can be read: left as they are)
    let fit = if rows < 2.0 { 1.0 } else { fit };
    Mat { d: g.d * fit, ty: whole(g.ty), ..g }
}

/// Glyph geometry units per em (font units / 20, fonts of 20480 an em).
const EM: f64 = 1024.0;
/// How far strokes of small text are widened to each side, in pixels
/// (fitted to screenshots of the original), up to which size (pixels per
/// em), and from which size on not at all.
const WEIGHT: f64 = 0.1;
const FULL_TO: f64 = 14.0;
const NONE_FROM: f64 = 28.0;

/// How far the outline of a glyph drawn with `m` is moved out.
pub fn weight(m: &Mat) -> f32 {
    let size = (m.a * m.d - m.b * m.c).abs().sqrt() * EM;
    let k = ((NONE_FROM - size) / (NONE_FROM - FULL_TO)).clamp(0.0, 1.0);
    if k <= 0.0 || !on() {
        return 0.0;
    }
    (WEIGHT * k) as f32
}

/// The closed contours of a flattened glyph.
#[derive(Default)]
pub struct Outline {
    pts: Vec<(f32, f32)>,
    /// where in `pts` each contour starts
    starts: Vec<usize>,
}

fn near(a: (f32, f32), b: (f32, f32)) -> bool {
    (a.0 - b.0).abs() < 1e-4 && (a.1 - b.1).abs() < 1e-4
}

impl Outline {
    pub fn clear(&mut self) {
        self.pts.clear();
        self.starts.clear();
    }

    /// The next edge: from `from` through `to`. It goes on with the contour
    /// or starts a new one.
    pub fn edge(&mut self, from: (f32, f32), to: &[(f32, f32)]) {
        if self.pts.last() != Some(&from) {
            self.starts.push(self.pts.len());
            self.pts.push(from);
        }
        self.pts.extend_from_slice(to);
    }

    /// Every contour with its edges moved `by` pixels out of the ink.
    pub fn grown(&self, by: f32, mut line: impl FnMut(Line)) {
        let contours = || (0..self.starts.len()).map(|i| &self.pts[self.starts[i]..self.starts.get(i + 1).copied().unwrap_or(self.pts.len())]);
        // outer contours turn one way, holes the other; the sum tells which
        let area: f32 = contours()
            .map(|c| {
                let o = c[0];
                c.windows(2).map(|w| (w[0].0 - o.0) * (w[1].1 - o.1) - (w[1].0 - o.0) * (w[0].1 - o.1)).sum::<f32>()
            })
            .sum();
        let by = if area < 0.0 { -by } else { by };
        let mut p: Vec<(f32, f32)> = Vec::new();
        for c in contours() {
            p.clear();
            for &q in c {
                if p.last().is_none_or(|&l| !near(l, q)) {
                    p.push(q);
                }
            }
            while p.len() > 1 && near(p[0], p[p.len() - 1]) {
                p.pop();
            }
            let n = p.len();
            if n < 3 {
                continue;
            }
            let normal = |i: usize| {
                let (a, b) = (p[i % n], p[(i + 1) % n]);
                let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                let l = (dx * dx + dy * dy).sqrt();
                (dy / l, -dx / l)
            };
            // a corner goes where its moved edges meet (not far, if sharp)
            let corner = |i: usize| {
                let (a, b) = (normal(i + n - 1), normal(i));
                let k = by / (1.0 + a.0 * b.0 + a.1 * b.1).max(0.5);
                (p[i % n].0 + (a.0 + b.0) * k, p[i % n].1 + (a.1 + b.1) * k)
            };
            let first = corner(0);
            let mut from = first;
            for i in 1..=n {
                let to = if i == n { first } else { corner(i) };
                line(Line { x0: from.0, y0: from.1, x1: to.0, y1: to.1 });
                from = to;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(l: &[Line]) -> f32 {
        l.iter().map(|l| l.x0 * l.y1 - l.x1 * l.y0).sum::<f32>() / 2.0
    }

    fn square(o: &mut Outline, a: f32, b: f32, back: bool) {
        let mut p = [(a, a), (b, a), (b, b), (a, b), (a, a)];
        if back {
            p.reverse();
        }
        for w in p.windows(2) {
            o.edge(w[0], &w[1..]);
        }
    }

    #[test]
    fn strokes_grow_and_holes_shrink() {
        for back in [false, true] {
            let mut o = Outline::default();
            square(&mut o, 0.0, 10.0, back);
            square(&mut o, 2.0, 8.0, !back);
            let mut l = Vec::new();
            o.grown(0.5, |x| l.push(x));
            assert_eq!(l.len(), 8);
            // 11 x 11 around a hole of 5 x 5
            assert!((area(&l).abs() - (121.0 - 25.0)).abs() < 1e-3);
        }
    }

    #[test]
    fn upright_text_stands_on_whole_pixels() {
        let m = Mat { a: 1.0, b: 0.0, c: 0.0, d: 1.0, tx: 3.4, ty: 7.5 };
        let p = placed(&m);
        assert_eq!((p.tx, p.ty), (3.0, 8.0));
        // 12 pixels per em, small letters 6.18 high: 6 rows
        let g = glyph(&p, 12.0 / EM, 2.0, 9.7, 6.18);
        assert_eq!(g.ty, 18.0);
        assert!((g.d * EM * 6.18 / 12.0 - 6.0).abs() < 1e-9);
        assert_eq!(g.a, 12.0 / EM);
        // turned text is left alone
        let t = Mat { b: 0.1, ..m };
        assert_eq!(placed(&t).tx, 3.4);
    }

    #[test]
    fn large_text_keeps_its_weight() {
        let at = |s: f64| weight(&Mat { a: s / EM, b: 0.0, c: 0.0, d: s / EM, tx: 0.0, ty: 0.0 });
        assert_eq!(at(12.0), 0.1);
        assert!(at(20.0) > 0.0 && at(20.0) < 0.1);
        assert_eq!(at(28.0), 0.0);
    }
}
