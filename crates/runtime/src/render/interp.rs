//! Frame interpolation. The game runs at its own frame rate; the window
//! draws at the screen's refresh rate. Before each game frame, every object
//! on the display list remembers its transform; a window frame then shows
//! each object between that transform and its current one, so motion is
//! smooth at any refresh rate. What is shown runs up to one game frame
//! behind the game.
//!
//! Only transforms (matrix, color transform, scroll rectangle) are blended.
//! Objects new since the last game frame, moved to another parent, or that
//! jumped (a big move, a flip, a sharp turn) are shown where they are.
//! Bitmap content and timeline frames change once per game frame.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

use crate::flash::display::{disp, Disp};
use crate::flash::geom::{CxForm, Mat};
use crate::object::Obj;

/// The current game frame's number (0: none remembered yet).
static TICK: AtomicU32 = AtomicU32::new(0);
/// Where between the remembered and the current transforms to draw (f64 bits).
static ALPHA: AtomicU64 = AtomicU64::new(0x3FF0_0000_0000_0000); // 1.0
/// The stage is drawn interpolated (only the window's frames).
static ON: AtomicBool = AtomicBool::new(false);
/// A drawing used a transform that differs between the two game frames.
static MOVED: AtomicBool = AtomicBool::new(false);

static SMOOTH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// --fps-mode: draw between game frames (smooth), or only them (30).
pub fn set_smooth(on: bool) {
    let _ = SMOOTH.set(on);
}

/// Unless --fps-mode says, GCCS_INTERP=0 turns interpolation off.
pub fn enabled() -> bool {
    *SMOOTH.get_or_init(|| std::env::var("GCCS_INTERP").map_or(true, |v| v != "0"))
}

/// Remember every displayed object's transform: call just before a game frame.
pub fn snapshot(stage: *mut Obj) {
    let tick = TICK.load(Relaxed).wrapping_add(1).max(1);
    TICK.store(tick, Relaxed);
    remember(stage, tick, 0);
}

fn remember(o: *mut Obj, tick: u32, depth: u32) {
    if o.is_null() || depth > 256 {
        return;
    }
    let d = disp(unsafe { &*o });
    if d.prev_tick == tick {
        return;
    }
    d.prev_tick = tick;
    d.prev_matrix = d.matrix;
    d.prev_cxform = d.cxform;
    d.prev_scroll = d.scroll_rect;
    d.prev_parent = d.parent;
    let mask = d.mask;
    // children may be added to or removed from while walking: copy
    let n = d.children.len();
    for i in 0..n {
        let c = disp(unsafe { &*o }).children.get(i).copied();
        if let Some(c) = c {
            remember(c, tick, depth + 1);
        }
    }
    remember(mask, tick, depth + 1);
}

/// Draw the stage at `alpha` (0: as before the last game frame, 1: as now),
/// or not interpolated (None). Clears the moved flag.
pub fn begin(alpha: Option<f64>) {
    MOVED.store(false, Relaxed);
    ON.store(alpha.is_some(), Relaxed);
    ALPHA.store(alpha.unwrap_or(1.0).clamp(0.0, 1.0).to_bits(), Relaxed);
}

pub fn end() {
    ON.store(false, Relaxed);
}

/// Whether the drawing since begin() would look different at another alpha.
pub fn moved() -> bool {
    MOVED.load(Relaxed)
}

/// The stage is being drawn interpolated.
pub fn on() -> bool {
    ON.load(Relaxed)
}

fn blendable(d: &Disp) -> Option<f64> {
    if d.prev_tick != TICK.load(Relaxed) || d.prev_parent != d.parent || d.prev_tick == 0 {
        return None;
    }
    let t = f64::from_bits(ALPHA.load(Relaxed));
    // at 1 the current transforms are drawn: nothing to blend
    (t < 1.0).then_some(t)
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

/// Farther than this (in the parent's units) in one game frame is a jump.
fn jump_distance() -> f64 {
    if !crate::swfdata::has_lib() {
        return 200.0;
    }
    let l = crate::swfdata::lib();
    l.stage_w.max(l.stage_h) * 0.25
}

/// Whether the object's remembered transforms belong to the last game
/// frame and the same parent (so blending them means something).
pub fn prev_valid(d: &Disp) -> bool {
    d.prev_tick != 0 && d.prev_tick == TICK.load(Relaxed) && d.prev_parent == d.parent
}

/// The object's matrix as drawn (`interp`: the stage is drawn interpolated).
pub fn matrix(d: &Disp, interp: bool) -> Mat {
    let c = d.matrix;
    if !interp || d.prev_matrix == c {
        return c;
    }
    let Some(t) = blendable(d) else { return c };
    let (m, moved) = blend_matrix(&d.prev_matrix, &c, t);
    if moved {
        MOVED.store(true, Relaxed);
    }
    m
}

/// `p` and `c` blended at `t` (0: p, 1: c), with jumps, flips and sharp
/// turns kept as `c`. Also whether the result depends on `t`.
pub fn blend_matrix(p: &Mat, c: &Mat, t: f64) -> (Mat, bool) {
    let (p, c) = (*p, *c);
    if p == c {
        return (c, false);
    }
    let far = jump_distance();
    if (c.tx - p.tx).abs() > far || (c.ty - p.ty).abs() > far {
        return (c, false);
    }
    let (pd, cd) = (p.a * p.d - p.b * p.c, c.a * c.d - c.b * c.c);
    if (pd < 0.0) != (cd < 0.0) {
        // a flip
        return (c, false);
    }
    let lin = p.a != c.a || p.b != c.b || p.c != c.c || p.d != c.d;
    if lin {
        // the x axis turned by more than 60 degrees: a new heading, not a turn
        let (dot, cross) = (p.a * c.a + p.b * c.b, p.a * c.b - p.b * c.a);
        if dot <= 0.0 || cross.abs() > dot * 3f64.sqrt() {
            return (c, false);
        }
    }
    if t >= 1.0 {
        return (c, true);
    }
    if lin {
        // turn by the angle between, scale by the lengths between, so a
        // spinning object keeps its size
        let (pa, ca) = (p.b.atan2(p.a), c.b.atan2(c.a));
        let mut da = ca - pa;
        if da > std::f64::consts::PI {
            da -= std::f64::consts::TAU;
        } else if da < -std::f64::consts::PI {
            da += std::f64::consts::TAU;
        }
        let (ps, cs) = (p.a.hypot(p.b), c.a.hypot(c.b));
        if ps > 1e-9 && cs > 1e-9 {
            let ang = pa + da * t;
            let s = lerp(ps, cs, t);
            // the y axis keeps its angle to the x axis and its length
            let (pya, cya) = (p.d.atan2(p.c) - pa, c.d.atan2(c.c) - ca);
            let mut dya = cya - pya;
            if dya > std::f64::consts::PI {
                dya -= std::f64::consts::TAU;
            } else if dya < -std::f64::consts::PI {
                dya += std::f64::consts::TAU;
            }
            let ya = ang + pya + dya * t;
            let ys = lerp(p.c.hypot(p.d), c.c.hypot(c.d), t);
            return (Mat { a: s * ang.cos(), b: s * ang.sin(), c: ys * ya.cos(), d: ys * ya.sin(), tx: lerp(p.tx, c.tx, t), ty: lerp(p.ty, c.ty, t) }, true);
        }
    }
    (Mat { a: lerp(p.a, c.a, t), b: lerp(p.b, c.b, t), c: lerp(p.c, c.c, t), d: lerp(p.d, c.d, t), tx: lerp(p.tx, c.tx, t), ty: lerp(p.ty, c.ty, t) }, true)
}

/// The object's color transform as drawn.
pub fn cxform(d: &Disp, interp: bool) -> CxForm {
    let c = d.cxform;
    if !interp || d.prev_cxform == c {
        return c;
    }
    let Some(t) = blendable(d) else { return c };
    MOVED.store(true, Relaxed);
    blend_cxform(&d.prev_cxform, &c, t)
}

/// Color transforms `p` and `c` blended at `t`.
pub fn blend_cxform(p: &CxForm, c: &CxForm, t: f64) -> CxForm {
    let mut r = *c;
    for i in 0..4 {
        r.mul[i] = lerp(p.mul[i], c.mul[i], t);
        r.add[i] = lerp(p.add[i], c.add[i], t);
    }
    r
}

/// The object's scroll rectangle as drawn: it slides, it does not resize.
pub fn scroll_rect(d: &Disp, interp: bool) -> Option<(f64, f64, f64, f64)> {
    let c = d.scroll_rect;
    if !interp || d.prev_scroll == c {
        return c;
    }
    let Some(t) = blendable(d) else { return c };
    let (r, moved) = blend_scroll(d.prev_scroll, c, t);
    if moved {
        MOVED.store(true, Relaxed);
    }
    r
}

/// Scroll rectangles `p` and `c` blended at `t`, and whether the result
/// depends on `t`.
pub fn blend_scroll(p: Option<(f64, f64, f64, f64)>, c: Option<(f64, f64, f64, f64)>, t: f64) -> (Option<(f64, f64, f64, f64)>, bool) {
    let (Some(p), Some(cr)) = (p, c) else { return (c, false) };
    let far = jump_distance();
    if p == cr || p.2 != cr.2 || p.3 != cr.3 || (cr.0 - p.0).abs() > far || (cr.1 - p.1).abs() > far {
        return (c, false);
    }
    (Some((lerp(p.0, cr.0, t), lerp(p.1, cr.1, t), cr.2, cr.3)), true)
}

/// Stage transform of `o` as drawn.
pub fn concat_matrix(o: &Obj, interp: bool) -> Mat {
    if !interp {
        return crate::flash::display::concat_matrix(o);
    }
    let mut m = Mat::IDENTITY;
    let mut p: *const Obj = o;
    let mut n = 0;
    while !p.is_null() && n < 256 {
        let d = disp(unsafe { &*p });
        m = matrix(d, true).mul(&m);
        p = d.parent;
        n += 1;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flash::display::DKind;

    fn at(prev: Mat, cur: Mat, t: f64) -> Mat {
        let mut d = Disp::new(DKind::Container);
        TICK.store(5, Relaxed);
        d.prev_tick = 5;
        d.prev_matrix = prev;
        d.matrix = cur;
        ALPHA.store(t.to_bits(), Relaxed);
        matrix(&d, true)
    }

    fn rot(a: f64, s: f64, tx: f64) -> Mat {
        Mat { a: s * a.cos(), b: s * a.sin(), c: -s * a.sin(), d: s * a.cos(), tx, ty: 0.0 }
    }

    fn close(a: Mat, b: Mat) -> bool {
        [(a.a, b.a), (a.b, b.b), (a.c, b.c), (a.d, b.d), (a.tx, b.tx), (a.ty, b.ty)].iter().all(|(x, y)| (x - y).abs() < 1e-9)
    }

    #[test]
    fn blends_moves_turns_and_keeps_jumps() {
        // a move
        assert!(close(at(rot(0.0, 1.0, 0.0), rot(0.0, 1.0, 10.0), 0.5), rot(0.0, 1.0, 5.0)));
        // a turn keeps the size
        assert!(close(at(rot(0.0, 2.0, 0.0), rot(0.5, 2.0, 0.0), 0.5), rot(0.25, 2.0, 0.0)));
        // across the -pi/pi seam
        assert!(close(at(rot(3.1, 1.0, 0.0), rot(-3.1, 1.0, 0.0), 0.5), rot(std::f64::consts::PI, 1.0, 0.0)));
        // a jump, a flip, a sharp turn: as now
        assert!(close(at(rot(0.0, 1.0, 0.0), rot(0.0, 1.0, 500.0), 0.5), rot(0.0, 1.0, 500.0)));
        let flipped = Mat { a: -1.0, ..Mat::IDENTITY };
        assert!(close(at(Mat::IDENTITY, flipped, 0.5), flipped));
        assert!(close(at(rot(0.0, 1.0, 0.0), rot(2.0, 1.0, 0.0), 0.5), rot(2.0, 1.0, 0.0)));
        // the ends
        assert!(close(at(rot(0.0, 1.0, 0.0), rot(0.5, 1.0, 9.0), 0.0), rot(0.0, 1.0, 0.0)));
        assert!(close(at(rot(0.0, 1.0, 0.0), rot(0.5, 1.0, 9.0), 1.0), rot(0.5, 1.0, 9.0)));
    }
}
