//! Still parts of the stage kept as a ready-made image.
//!
//! A frame is drawn in a fixed order: the display list, depth first. The
//! frame as it stands after drawing the first N things depends only on
//! those N things. Each frame, the display list is walked in drawing order
//! and a running fingerprint is taken at each point between children (a
//! "checkpoint"). The longest run of checkpoints that matches the last
//! frame's is the still part of the scene: the frame is saved at its end,
//! and the next frames start from that image and draw only what follows.
//!
//! Starting from the image gives the same pixels as drawing everything, so
//! nothing changes in the output (GCCS_STILL_VERIFY=1 checks it on every
//! frame; GCCS_NO_STILL=1 turns the cache off; GCCS_STILL_STATS=1 prints
//! where each frame starts and what it saves). The fingerprint covers
//! everything drawing reads: transforms as drawn (interpolated), color
//! transforms, filters, blend modes, masks, shapes, bitmaps (by version),
//! text (by version) and Graphics (by version).
//!
//! Objects drawn into a layer of their own (filters, blend modes, masks)
//! are one step each: a checkpoint never falls inside them.

use crate::flash::bitmapdata::bmp_ptr_lazy;
use crate::flash::display::{disp, DKind};
use crate::flash::geom::{CxForm, Mat};
use crate::gc::Val;
use crate::object::Obj;

use super::filters;
use super::interp;
use super::paint::B_LAYER;
use super::shape::{BmpRef, FillSpec, Item};

/// 128-bit running hash.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct H(u64, u64);

impl H {
    const K1: u64 = 0x9E37_79B9_7F4A_7C15;
    const K2: u64 = 0xC2B2_AE3D_27D4_EB4F;

    /// A hash of `vals` (what a whole frame depends on).
    pub fn of(vals: &[u64]) -> H {
        let mut h = H::new(vals.len() as u64);
        vals.iter().for_each(|&v| h.u(v));
        h
    }

    pub fn new(seed: u64) -> H {
        H(0x243F_6A88_85A3_08D3 ^ seed, 0x1319_8A2E_0370_7344 ^ seed.rotate_left(32))
    }

    #[inline]
    pub fn u(&mut self, v: u64) {
        self.0 = (self.0 ^ v).wrapping_mul(Self::K1).rotate_left(29);
        self.1 = (self.1 ^ v.rotate_left(17)).wrapping_mul(Self::K2).rotate_left(31);
    }

    pub fn key(&self) -> (u64, u64) {
        (self.0, self.1)
    }

    pub fn f(&mut self, v: f64) {
        self.u(v.to_bits());
    }

    pub fn mat(&mut self, m: &Mat) {
        for v in [m.a, m.b, m.c, m.d, m.tx, m.ty] {
            self.f(v);
        }
    }

    pub fn cx(&mut self, c: &CxForm) {
        for v in c.mul.iter().chain(&c.add) {
            self.f(*v);
        }
    }

    pub fn ptr<T>(&mut self, p: *const T) {
        self.u(p as usize as u64);
    }
}

impl std::fmt::Write for H {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        for c in s.as_bytes().chunks(8) {
            let mut b = [0u8; 8];
            b[..c.len()].copy_from_slice(c);
            self.u(u64::from_le_bytes(b) ^ ((c.len() as u64) << 59));
        }
        Ok(())
    }
}

/// Points between children, in drawing order, with the fingerprint of
/// everything drawn before each.
#[derive(Default)]
pub struct Chain {
    /// all paths, end to end
    paths: Vec<u32>,
    /// (start in `paths`, length, fingerprint)
    points: Vec<(u32, u32, H)>,
}

impl Chain {
    fn path(&self, i: usize) -> &[u32] {
        let (s, n, _) = self.points[i];
        &self.paths[s as usize..][..n as usize]
    }

    fn same(&self, i: usize, other: &Chain, j: usize) -> bool {
        self.points[i].2 == other.points[j].2 && self.path(i) == other.path(j)
    }

    fn clear(&mut self) {
        self.paths.clear();
        self.points.clear();
    }
}

/// How the renderer draws an object (the parts of Renderer the walk needs).
pub struct Walk<'a> {
    pub interp: bool,
    pub stage_to_target: Mat,
    pub chain: &'a mut Chain,
    path: Vec<u32>,
    h: H,
}

/// Would the renderer draw this object into a layer of its own?
pub fn layered(d: &crate::flash::display::Disp, cx: &CxForm, filters: bool) -> bool {
    filters || d.blend > B_LAYER || !d.mask.is_null() || (d.blend == B_LAYER && cx.mul[3] < 1.0)
}

impl Walk<'_> {
    fn point(&mut self, i: u32) {
        let s = self.chain.paths.len() as u32;
        self.chain.paths.extend_from_slice(&self.path);
        self.chain.paths.push(i);
        self.chain.points.push((s, self.path.len() as u32 + 1, self.h));
    }

    /// The object as render_object draws it: returns (matrix, color
    /// transform) when it draws anything; None after hashing its absence.
    fn transform(&mut self, o: *mut Obj, pm: &Mat, pcx: &CxForm, root: bool, h: &mut H) -> Option<(Mat, CxForm)> {
        let d = disp(unsafe { &*o });
        h.ptr(o);
        let (m, cx) = if root {
            (*pm, *pcx)
        } else {
            if !d.visible || d.is_mask {
                h.u(1);
                return None;
            }
            (pm.mul(&interp::matrix(d, self.interp)), pcx.mul(&interp::cxform(d, self.interp)))
        };
        if cx.mul[3] <= 0.0 && cx.add[3] <= 0.0 && d.filters.is_empty() {
            h.u(2);
            return None;
        }
        h.mat(&m);
        h.cx(&cx);
        Some((m, cx))
    }

    /// Fingerprint of everything drawing `o` (and what is inside it) reads.
    fn whole(&mut self, o: *mut Obj, pm: &Mat, pcx: &CxForm, root: bool, h: &mut H, depth: u32) {
        let Some((m, cx)) = self.transform(o, pm, pcx, root, h) else { return };
        if depth > 256 {
            return;
        }
        let d = disp(unsafe { &*o });
        let m = self.clip(d, m, h);
        if !root {
            // filters, blend mode and mask
            h.u(d.blend as u64);
            h.u(d.filters.len() as u64);
            for f in &d.filters {
                match filters::from_val(*f) {
                    Some(f) => {
                        let _ = std::fmt::Write::write_fmt(h, format_args!("{f:?}"));
                    }
                    None => h.u(3),
                }
            }
            if !d.mask.is_null() {
                let full = self.stage_to_target.mul(&interp::concat_matrix(unsafe { &*d.mask }, self.interp));
                h.u(4);
                self.whole(d.mask, &full, &CxForm::IDENTITY, true, h, depth + 1);
            }
        }
        own(o, h);
        h.u(d.children.len() as u64);
        for &c in &d.children {
            let cd = disp(unsafe { &*c });
            h.u(cd.clip_depth as u64);
            h.u(cd.depth as u32 as u64);
            if cd.clip_depth > 0 {
                // a timeline mask: drawn as a mask, with its own matrix
                h.ptr(c);
                h.mat(&m.mul(&interp::matrix(cd, self.interp)));
                self.whole(c, &m.mul(&interp::matrix(cd, self.interp)), &CxForm::IDENTITY, true, h, depth + 1);
                continue;
            }
            self.whole(c, &m, &cx, false, h, depth + 1);
        }
    }

    /// The scroll rectangle: hashes it and returns the matrix inside it.
    fn clip(&mut self, d: &crate::flash::display::Disp, m: Mat, h: &mut H) -> Mat {
        match interp::scroll_rect(d, self.interp) {
            Some((sx, sy, sw, sh)) => {
                for v in [sx, sy, sw, sh] {
                    h.f(v);
                }
                m.mul(&Mat { tx: -sx, ty: -sy, ..Mat::IDENTITY })
            }
            None => {
                h.u(5);
                m
            }
        }
    }

    /// Walk `o` in drawing order, adding checkpoints between the children
    /// of every object drawn straight into the frame.
    fn walk(&mut self, o: *mut Obj, pm: &Mat, pcx: &CxForm, root: bool, depth: u32) {
        let mut h = self.h;
        let Some((m, cx)) = self.transform(o, pm, pcx, root, &mut h) else {
            self.h = h;
            return;
        };
        let d = disp(unsafe { &*o });
        let has_filters = !root && d.filters.iter().any(|f| filters::from_val(*f).is_some());
        if depth > 200 || (!root && layered(d, &cx, has_filters)) {
            // one step: everything inside at once
            let mut w = self.h;
            self.whole(o, pm, pcx, root, &mut w, depth);
            self.h = w;
            return;
        }
        let m = self.clip(d, m, &mut h);
        own(o, &mut h);
        self.h = h;
        let children = &d.children;
        let mut i = 0;
        while i < children.len() {
            let c = children[i];
            let cd = disp(unsafe { &*c });
            self.point(i as u32);
            if cd.clip_depth > 0 {
                // a timeline mask and what it masks: one step
                let mut j = i + 1;
                while j < children.len() && disp(unsafe { &*children[j] }).depth <= cd.clip_depth as i32 {
                    j += 1;
                }
                let mut h = self.h;
                h.u(6);
                h.ptr(c);
                let mm = m.mul(&interp::matrix(cd, self.interp));
                h.mat(&mm);
                self.whole(c, &mm, &CxForm::IDENTITY, true, &mut h, depth + 1);
                for &it in &children[i + 1..j] {
                    self.whole(it, &m, &cx, false, &mut h, depth + 1);
                }
                self.h = h;
                i = j;
                continue;
            }
            self.path.push(i as u32);
            self.walk(c, &m, &cx, false, depth + 1);
            self.path.pop();
            i += 1;
        }
        // after the last child (a point of its own: a frame that is still
        // all the way through is a copy)
        self.point(children.len() as u32);
        self.h.u(7);
    }
}

/// What an object draws itself (not its children, transform or effects).
pub fn own(o: *mut Obj, h: &mut H) {
    let d = disp(unsafe { &*o });
    if d.opaque_bg.is_nullish() {
        h.u(8);
    } else {
        h.u(crate::conv::to_uint32(d.opaque_bg).unwrap_or(0) as u64 | 1 << 40);
    }
    match &d.kind {
        DKind::Shape | DKind::StaticText => {
            h.u(9);
            h.u(d.symbol.map_or(u64::MAX, |s| s as u64));
        }
        DKind::Morph => {
            h.u(10);
            h.u(d.symbol.map_or(u64::MAX, |s| s as u64));
            h.u(d.ratio as u64);
        }
        DKind::Bitmap { data, smoothing, .. } => {
            h.u(11);
            h.u(*smoothing as u64);
            bitmap(*data, h);
        }
        DKind::Text(td) => {
            h.u(12);
            h.u(td.version);
            for v in [td.x0, td.y0, td.w, td.h] {
                h.f(v);
            }
            h.u(td.background as u64 | (td.border as u64) << 1 | (td.background_color as u64) << 2 | (td.border_color as u64) << 32);
            h.u(td.scroll_v as u32 as u64);
            h.u(td.lines.len() as u64);
        }
        DKind::Container | DKind::Stage => h.u(13),
    }
    match d.graphics.as_obj().and_then(|g| g.native::<crate::flash::graphics::GraphicsData>()) {
        Some(g) => {
            h.ptr(g as *const _);
            h.u(g.version);
            h.u(g.cmds.len() as u64);
            if let Some((v, geom)) = &g.geom {
                h.u(*v);
                for it in &geom.items {
                    let f = match it {
                        Item::Fill { spec, .. } => spec,
                        Item::Stroke { spec, .. } => &spec.fill,
                    };
                    if let FillSpec::Bitmap { src: BmpRef::Data(v), .. } = f {
                        bitmap(*v, h);
                    }
                }
            }
        }
        None => h.u(14),
    }
}

pub fn bitmap(v: Val, h: &mut H) {
    h.u(v.0);
    match bmp_ptr_lazy(v) {
        Some(b) => {
            let b = unsafe { &*b };
            h.ptr(b as *const _);
            h.u(b.version);
            h.u((b.w as u64) << 32 | b.h as u64);
            h.u(b.transparent as u64 | (b.disposed as u64) << 1);
            h.ptr(b.px_ref().as_ptr());
            h.u(b.px_ref().len() as u64);
            match &b.hi {
                Some(hi) => {
                    h.ptr(hi.px.as_ptr());
                    h.u((hi.w as u64) << 32 | hi.h as u64);
                }
                None => h.u(15),
            }
            match b.content {
                Some(c) => c.iter().for_each(|&v| h.u(v as u32 as u64)),
                None => h.u(16),
            }
        }
        None => h.u(17),
    }
}

/// Build the chain of checkpoints for drawing the stage `o` with matrix `m`.
pub fn chain(o: *mut Obj, m: &Mat, interp: bool, seed: H, out: &mut Chain) {
    out.clear();
    let mut w = Walk { interp, stage_to_target: *m, chain: out, path: Vec::new(), h: seed };
    w.walk(o, m, &CxForm::IDENTITY, true, 0);
}

/// The frame as it stood at a checkpoint.
pub struct Snap {
    pub path: Vec<u32>,
    pub h: H,
    pub px: Vec<u32>,
}

struct State {
    prev: Chain,
    cur: Chain,
    snap: Option<Snap>,
    /// a buffer for the next snapshot
    spare: Vec<u32>,
}

static STATE: std::sync::Mutex<Option<State>> = std::sync::Mutex::new(None);

/// What to do for this frame.
pub struct FramePlan {
    /// start from this snapshot (its path and pixels)
    pub resume: Option<Snap>,
    /// save the frame at this checkpoint, into `capture_px`
    pub capture: Option<(Vec<u32>, H)>,
    pub capture_px: Vec<u32>,
}

/// GCCS_NO_STILL=1 draws every frame from scratch.
pub fn enabled() -> bool {
    !crate::log::env_flag!("GCCS_NO_STILL")
}

/// GCCS_STILL_VERIFY=1 draws each frame both ways and reports differences.
pub fn verify() -> bool {
    crate::log::env_flag!("GCCS_STILL_VERIFY")
}

/// Plan a frame of `n` pixels: fingerprint the stage, find the snapshot to
/// start from and the checkpoint to save.
pub fn plan(o: *mut Obj, m: &Mat, interp: bool, seed: H, n: usize) -> FramePlan {
    let mut g = STATE.lock().unwrap();
    let st = g.get_or_insert_with(|| State { prev: Chain::default(), cur: Chain::default(), snap: None, spare: Vec::new() });
    std::mem::swap(&mut st.prev, &mut st.cur);
    chain(o, m, interp, seed, &mut st.cur);
    let (cur, prev) = (&st.cur, &st.prev);
    // the checkpoints unchanged since the last frame
    let stable = (0..cur.points.len().min(prev.points.len())).take_while(|&i| cur.same(i, prev, i)).count();
    // where the snapshot is in this frame, if it still holds
    let hit = st.snap.as_ref().filter(|s| s.px.len() == n).and_then(|s| {
        (0..cur.points.len()).find(|&i| cur.points[i].2 == s.h && cur.path(i) == &s.path[..])
    });
    if crate::log::env_flag!("GCCS_STILL_STATS") {
        let at = |i: usize| format!("{:?}", cur.path(i));
        eprintln!(
            "[still] {} points, {} unchanged (last {}), snapshot at {}",
            cur.points.len(),
            stable,
            if stable > 0 { at(stable - 1) } else { "-".into() },
            hit.map_or("-".into(), |j| format!("{j} {}", at(j)))
        );
    }
    let mut out = FramePlan { resume: None, capture: None, capture_px: Vec::new() };
    if hit.is_some() {
        out.resume = st.snap.take();
    } else {
        st.snap = None;
    }
    // save the end of the still part when it lies past the snapshot (the
    // first checkpoint is before anything is drawn: nothing to save)
    if stable >= 2 && hit.is_none_or(|j| stable - 1 > j) {
        let i = stable - 1;
        out.capture = Some((cur.path(i).to_vec(), cur.points[i].2));
        let mut px = std::mem::take(&mut st.spare);
        px.resize(n, 0);
        out.capture_px = px;
    }
    out
}

/// After the frame: keep the saved snapshot (when every part of the frame
/// was saved) or the one started from.
pub fn finish(p: FramePlan, captured: bool) {
    let mut g = STATE.lock().unwrap();
    let Some(st) = g.as_mut() else { return };
    match (p.capture, captured) {
        (Some((path, h)), true) => {
            if let Some(old) = p.resume {
                st.spare = old.px;
            }
            st.snap = Some(Snap { path, h, px: p.capture_px });
        }
        _ => {
            if !p.capture_px.is_empty() {
                st.spare = p.capture_px;
            }
            st.snap = p.resume;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_sees_order_and_values() {
        let mut a = H::new(1);
        a.u(1);
        a.u(2);
        let mut b = H::new(1);
        b.u(2);
        b.u(1);
        assert_ne!(a, b);
        let mut c = H::new(1);
        c.f(0.0);
        let mut d = H::new(1);
        d.f(-0.0);
        assert_ne!(c, d);
    }
}
