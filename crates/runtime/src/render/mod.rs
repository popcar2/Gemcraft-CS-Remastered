//! The software renderer: draws display objects, vector geometry, text and
//! bitmaps into premultiplied ARGB pixel buffers. It serves both the stage
//! (the window's frame) and BitmapData.draw.
//!
//! Every object is drawn straight into its target unless it needs a layer of
//! its own (filters, a blend mode, a mask); then it is drawn into a buffer
//! that covers its device bounds plus the filters' margins, filtered, masked
//! and composited.

pub mod fcache;
pub mod filters;
pub mod paint;
pub mod png;
pub mod pool;
pub mod raster;
pub mod shape;

use crate::flash::bitmapdata::{bmp_ptr, premul, symbol_bits};
use crate::flash::display::{concat_matrix, disp, local_bounds, player, try_disp, DKind};
use crate::flash::geom::{CxForm, Mat, Rect};
use crate::flash::text::font_metrics;
use crate::gc::Val;
use crate::object::Obj;
use crate::swfdata::{lib, Char};

use filters::Filter;
use paint::{blend, over, scale, Bits, Cx, Paint, B_LAYER, B_NORMAL};
use raster::{rasterize, stroke, tp, Cap, IRect, Join, Line, Path, Rule, Scratch, StrokeStyle};
use shape::{BmpRef, CapK, FillSpec, Geom, Item, JoinK, Seg};

// ------------------------------------------------------------------ timing (GCCS_RENDER_STATS)

pub mod stats {
    use std::cell::RefCell;
    thread_local! {
        pub static T: RefCell<[(f64, u32); 15]> = const { RefCell::new([(0.0, 0); 15]) };
    }
    pub const NAMES: [&str; 15] = ["geom", "bitmap-blit", "bitmap-xform", "text", "layer-content", "filters", "composite", "mask", "fill-solid", "fill-gradient", "fill-bitmap", "stroke", "prepare", "draw-render", "objects"];
    pub fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("GCCS_RENDER_STATS").is_some())
    }
    /// The time now, when stats are on (reading the clock is a system call
    /// on some machines).
    #[inline]
    pub fn start() -> Option<u64> {
        if on() {
            Some(crate::clock::ticks())
        } else {
            None
        }
    }
    pub fn add(i: usize, t: Option<u64>) {
        if let Some(t) = t {
            let ms = crate::clock::ticks_to_ms(crate::clock::ticks().wrapping_sub(t));
            T.with(|x| {
                let mut x = x.borrow_mut();
                x[i].0 += ms;
                x[i].1 += 1;
            });
        }
    }
    pub fn reset() {
        T.with(|x| *x.borrow_mut() = [(0.0, 0); 15]);
    }
    pub fn report(frames: u32) {
        if on() {
            T.with(|x| {
                for (i, (ms, n)) in x.borrow().iter().enumerate() {
                    eprintln!("  {:14} {:8.2} ms/frame  {:6} calls/frame", NAMES[i], ms / frames as f64, n / frames);
                }
            });
        }
    }
}

/// A pixel buffer to draw into, with the current clip.
pub struct Target<'a> {
    pub px: &'a mut [u32],
    /// width of the rows held in `px`
    pub w: i32,
    /// first column and row held in `px` (a part of a larger surface)
    pub ox: i32,
    pub oy: i32,
    pub clip: IRect,
}

impl<'a> Target<'a> {
    pub fn new(px: &'a mut [u32], w: i32, h: i32) -> Target<'a> {
        Target { px, w, ox: 0, oy: 0, clip: IRect::wh(w, h) }
    }

    /// A layer buffer holding the pixels of `r`, addressed in coordinates
    /// relative to `origin`. Keeping the origin independent of the clip
    /// keeps results identical however a frame is split into bands.
    pub fn part(px: &'a mut [u32], r: IRect, origin: (i32, i32)) -> Target<'a> {
        let (x0, y0) = (r.x0 - origin.0, r.y0 - origin.1);
        Target { px, w: r.w(), ox: x0, oy: y0, clip: IRect { x0, y0, x1: x0 + r.w(), y1: y0 + r.h() } }
    }

    #[inline]
    fn idx(&self, x: i32, y: i32) -> usize {
        ((y - self.oy) * self.w + x - self.ox) as usize
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// a display-list child: its own transform, visibility, filters...
    Normal,
    /// the object given to BitmapData.draw or used as a mask: drawn with the
    /// given matrix only
    Root,
}

pub struct Renderer {
    scratch: Scratch,
    path: Path,
    strokes: Vec<Line>,
    pts: Vec<(f32, f32)>,
    /// maps stage coordinates to the target (masks are placed with it)
    pub stage_to_target: Mat,
    /// resolution multiplier for filter sizes and non-scaling strokes
    pub scale: f64,
    /// drawing a mask: every paint is opaque white
    mask_mode: bool,
    /// the target is for display only: bitmaps may be drawn from their
    /// high-resolution copies
    pub hires: bool,
}

impl Renderer {
    pub fn new(stage_to_target: Mat, scale: f64) -> Renderer {
        Renderer {
            scratch: Scratch::default(),
            path: Path::new(),
            strokes: Vec::new(),
            pts: Vec::new(),
            stage_to_target,
            scale,
            mask_mode: false,
            hires: false,
        }
    }

    // -------------------------------------------------------------- geometry

    fn paint<'b>(&self, spec: &FillSpec, m: &Mat, cx: &Cx, color: Option<u32>, target: *const u32, keep: &'b mut Vec<u32>) -> Option<Paint<'b>> {
        if self.mask_mode {
            return Some(Paint::Solid(0xFFFF_FFFF));
        }
        if let Some(c) = color {
            let p = premul(cx.apply_straight(c));
            return if p == 0 { None } else { Some(Paint::Solid(p)) };
        }
        Some(match spec {
            FillSpec::Solid(c) => {
                let p = premul(cx.apply_straight(*c));
                if p == 0 {
                    return None;
                }
                Paint::Solid(p)
            }
            FillSpec::Gradient(g) => Paint::Gradient {
                lut: paint::gradient_lut(g, cx),
                inv: m.mul(&g.matrix).invert(),
                radial: g.radial,
                focal: g.focal,
                spread: g.spread,
            },
            FillSpec::Bitmap { src, matrix, repeat, smooth } => {
                let (px, w, h, k) = bitmap_pixels(src, self.hires)?;
                let px = if px.as_ptr() == target {
                    *keep = px.to_vec();
                    &keep[..]
                } else {
                    px
                };
                let inv = m.mul(matrix).mul(&Mat { a: 1.0 / k.0, d: 1.0 / k.1, ..Mat::IDENTITY }).invert();
                Paint::Bitmap { bits: Bits { px, w, h }, inv, repeat: *repeat, smooth: *smooth, cx: *cx }
            }
        })
    }

    /// Flatten a segment (after `m`) into `pts`, without its start point.
    fn flatten(seg: &Seg, m: &Mat, pts: &mut Vec<(f32, f32)>) {
        match *seg {
            Seg::Line { x1, y1, .. } => pts.push(tp(m, x1, y1)),
            Seg::Quad { x0, y0, cx, cy, x1, y1 } => {
                let (a, c, b) = (tp(m, x0, y0), tp(m, cx, cy), tp(m, x1, y1));
                let n = raster::quad_steps(a.0, a.1, c.0, c.1, b.0, b.1);
                for i in 1..n {
                    let t = i as f32 / n as f32;
                    let u = 1.0 - t;
                    pts.push((u * u * a.0 + 2.0 * u * t * c.0 + t * t * b.0, u * u * a.1 + 2.0 * u * t * c.1 + t * t * b.1));
                }
                pts.push(b);
            }
            Seg::Cubic { x0, y0, c1x, c1y, c2x, c2y, x1, y1 } => {
                let mut p = Path::new();
                let s = tp(m, x0, y0);
                p.move_to(s.0, s.1);
                let (c1, c2, e) = (tp(m, c1x, c1y), tp(m, c2x, c2y), tp(m, x1, y1));
                p.cubic_to(c1.0, c1.1, c2.0, c2.1, e.0, e.1);
                pts.extend(p.lines.iter().map(|l| (l.x1, l.y1)));
                if p.lines.is_empty() {
                    pts.push(e);
                }
            }
        }
    }

    /// Fill `lines` (in self.path or self.strokes) with a paint.
    fn fill_lines(&mut self, use_strokes: bool, rule: Rule, paint: &Paint, t: &mut Target, mode: u8) {
        let lines = if use_strokes { &self.strokes } else { &self.path.lines };
        let w = t.w as usize;
        let (ox, oy) = (t.ox, t.oy);
        let px = &mut *t.px;
        rasterize(lines, rule, t.clip, &mut self.scratch, |y, x0, cov| {
            let row = (y - oy) as usize * w + (x0 - ox) as usize;
            paint.span(&mut px[row..row + cov.len()], x0, y, cov, mode);
        });
    }

    /// Draw vector geometry. `color` replaces every fill (text glyphs).
    pub fn draw_geom(&mut self, g: &Geom, m: &Mat, cx: &Cx, color: Option<u32>, t: &mut Target, mode: u8) {
        // skip geometry outside the clip (bands of a frame see little of it)
        let b = m.transform_rect(&g.bounds);
        let pad = g.fixed_pad * self.scale + 2.0;
        let dev = IRect::cover(b.x0 - pad, b.y0 - pad, b.x1 + pad, b.y1 + pad);
        if dev.intersect(&t.clip).is_empty() {
            return;
        }
        let t0 = stats::start();
        self.draw_geom_inner(g, m, cx, color, t, mode);
        stats::add(0, t0);
    }

    fn draw_geom_inner(&mut self, g: &Geom, m: &Mat, cx: &Cx, color: Option<u32>, t: &mut Target, mode: u8) {
        let target = t.px.as_ptr();
        for item in &g.items {
            match item {
                Item::Fill { spec, rule, edges } => {
                    let mut keep = Vec::new();
                    let Some(paint) = self.paint(spec, m, cx, color, target, &mut keep) else { continue };
                    self.path.clear();
                    // edges wholly above or below the clip cannot change
                    // its coverage (bands of a frame skip most of a shape)
                    let (cy0, cy1) = (t.clip.y0 as f64 - 1.0, t.clip.y1 as f64 + 1.0);
                    for e in edges {
                        let (lo, hi) = e.y_range(m);
                        if hi < cy0 || lo > cy1 {
                            continue;
                        }
                        let (sx, sy) = e.start();
                        self.pts.clear();
                        self.pts.push(tp(m, sx, sy));
                        Self::flatten(e, m, &mut self.pts);
                        for w in self.pts.windows(2) {
                            if w[0].1 != w[1].1 {
                                self.path.lines.push(Line { x0: w[0].0, y0: w[0].1, x1: w[1].0, y1: w[1].1 });
                            }
                        }
                    }
                    let t0 = stats::start();
                    self.fill_lines(false, *rule, &paint, t, mode);
                    stats::add(match paint { Paint::Solid(_) => 8, Paint::Gradient { .. } => 9, _ => 10 }, t0);
                }
                Item::Stroke { spec, paths } => {
                    let mut keep = Vec::new();
                    let Some(paint) = self.paint(&spec.fill, m, cx, color, target, &mut keep) else { continue };
                    let (sx, sy) = (libm::hypot(m.a, m.b), libm::hypot(m.c, m.d));
                    let k = match (spec.scale_x, spec.scale_y) {
                        (true, true) => (sx + sy) / 2.0,
                        (true, false) => sx,
                        (false, true) => sy,
                        _ => self.scale,
                    };
                    let width = ((spec.width * k) as f32).max(1.0);
                    let cap = |c: CapK| match c {
                        CapK::Round => Cap::Round,
                        CapK::None => Cap::None,
                        CapK::Square => Cap::Square,
                    };
                    let st = StrokeStyle {
                        width,
                        start_cap: cap(spec.start_cap),
                        end_cap: cap(spec.end_cap),
                        join: match spec.join {
                            JoinK::Round => Join::Round,
                            JoinK::Bevel => Join::Bevel,
                            JoinK::Miter(l) => Join::Miter(l as f32),
                        },
                    };
                    self.strokes.clear();
                    // whole paths outside the clip, with room for wide
                    // joins and caps, are skipped
                    let reach = width as f64 * match st.join {
                        Join::Miter(l) => (l as f64).max(1.5),
                        _ => 1.5,
                    } + 2.0;
                    let (cy0, cy1) = (t.clip.y0 as f64 - reach, t.clip.y1 as f64 + reach);
                    for p in paths {
                        let Some(first) = p.first() else { continue };
                        let (lo, hi) = p.iter().fold((f64::MAX, f64::MIN), |(lo, hi), s| {
                            let (a, b) = s.y_range(m);
                            (lo.min(a), hi.max(b))
                        });
                        if hi < cy0 || lo > cy1 {
                            continue;
                        }
                        let (x, y) = first.start();
                        self.pts.clear();
                        self.pts.push(tp(m, x, y));
                        for s in p {
                            Self::flatten(s, m, &mut self.pts);
                        }
                        let a = self.pts[0];
                        let b = *self.pts.last().unwrap();
                        let closed = (a.0 - b.0).abs() < 1e-3 && (a.1 - b.1).abs() < 1e-3 && self.pts.len() > 2;
                        stroke(&self.pts, closed, &st, &mut self.strokes);
                    }
                    let t0 = stats::start();
                    self.fill_lines(true, Rule::NonZero, &paint, t, mode);
                    stats::add(11, t0);
                }
            }
        }
    }

    /// Fill a local rectangle (minus an inner one, for borders).
    fn fill_rect(&mut self, r: (f64, f64, f64, f64), hole: Option<(f64, f64, f64, f64)>, color: u32, m: &Mat, cx: &Cx, t: &mut Target) {
        let p = if self.mask_mode { 0xFFFF_FFFF } else { premul(cx.apply_straight(color)) };
        if p == 0 {
            return;
        }
        self.path.clear();
        for (x, y, w, h) in std::iter::once(r).chain(hole) {
            let a = tp(m, x, y);
            self.path.move_to(a.0, a.1);
            for (px, py) in [(x + w, y), (x + w, y + h), (x, y + h)] {
                let q = tp(m, px, py);
                self.path.line_to(q.0, q.1);
            }
            self.path.close();
        }
        self.fill_lines(false, Rule::EvenOdd, &Paint::Solid(p), t, B_NORMAL);
    }

    // -------------------------------------------------------------- leaves

    fn draw_bitmap(&mut self, data: Val, smoothing: bool, m: &Mat, cx: &Cx, t: &mut Target) {
        let Some(b) = bmp_ptr(data) else { return };
        let b = unsafe { &*b };
        let (w, h) = (b.w, b.h);
        if w == 0 || h == 0 || b.px_ref().len() < (w * h) as usize {
            return;
        }
        if self.mask_mode {
            self.fill_rect((0.0, 0.0, w as f64, h as f64), None, 0xFFFF_FFFF, m, cx, t);
            return;
        }
        if self.hires {
            mark_shown(b);
        }
        let (px, w, h, m) = match (&b.hi, self.hires) {
            (Some(hi), true) => (&hi.px[..], hi.w, hi.h, snap(m.mul(&Mat { a: 1.0 / hi.sx, d: 1.0 / hi.sy, ..Mat::IDENTITY }), hi.w, hi.h)),
            _ => (b.px_ref(), w, h, *m),
        };
        let m = &m;
        let keep;
        let px = if px.as_ptr() == t.px.as_ptr() {
            keep = px.to_vec();
            &keep[..]
        } else {
            px
        };
        let bits = Bits { px, w, h };
        let int = |v: f64| (v - v.round()).abs() < 1e-6;
        if m.a == 1.0 && m.d == 1.0 && m.b == 0.0 && m.c == 0.0 && int(m.tx) && int(m.ty) {
            let t0 = stats::start();
            blit(&bits, m.tx.round() as i32, m.ty.round() as i32, cx, t, B_NORMAL);
            stats::add(1, t0);
            return;
        }
        let t0 = stats::start();
        let paint = Paint::Bitmap { bits, inv: m.invert(), repeat: false, smooth: smoothing, cx: *cx };
        self.path.clear();
        let (fw, fh) = (w as f64, h as f64);
        let a = tp(m, 0.0, 0.0);
        self.path.move_to(a.0, a.1);
        for (x, y) in [(fw, 0.0), (fw, fh), (0.0, fh)] {
            let q = tp(m, x, y);
            self.path.line_to(q.0, q.1);
        }
        self.path.close();
        self.fill_lines(false, Rule::NonZero, &paint, t, B_NORMAL);
        stats::add(2, t0);
    }

    fn draw_static_text(&mut self, id: u16, m: &Mat, cx: &Cx, t: &mut Target) {
        let Some(Char::Text(text)) = lib().get(id) else { return };
        let tm = m.mul(&Mat::from_swf(&text.matrix));
        let (mut font, mut color, mut height) = (0u16, 0xFF00_0000u32, 0.0f64);
        let (mut x, mut y) = (0.0f64, 0.0f64);
        for rec in &text.records {
            if let Some(f) = rec.font_id {
                font = f;
            }
            if let Some(c) = &rec.color {
                color = ((c.a as u32) << 24) | ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32;
            }
            if let Some(v) = rec.x_offset {
                x = v.to_pixels();
            }
            if let Some(v) = rec.y_offset {
                y = v.to_pixels();
            }
            if let Some(h) = rec.height {
                height = h.get() as f64;
            }
            let Some(fm) = font_metrics(font) else { continue };
            let k = height / fm.em;
            for ge in &rec.glyphs {
                if let Some(g) = shape::glyph_of(font, ge.index) {
                    let gm = tm.mul(&Mat { a: k, b: 0.0, c: 0.0, d: k, tx: x, ty: y });
                    self.draw_geom(g, &gm, cx, Some(color), t, B_NORMAL);
                }
                x += ge.advance as f64 / 20.0;
            }
        }
    }

    fn draw_text_field(&mut self, td: &crate::flash::text::TextData, m: &Mat, cx: &Cx, t: &mut Target) {
        let r = (td.x0, td.y0, td.w, td.h);
        if td.background {
            self.fill_rect(r, None, 0xFF00_0000 | td.background_color, m, cx, t);
        }
        if td.border {
            self.fill_rect(r, Some((r.0 + 1.0, r.1 + 1.0, r.2 - 2.0, r.3 - 2.0)), 0xFF00_0000 | td.border_color, m, cx, t);
        }
        let b = m.transform_rect(&Rect::xywh(r.0, r.1, r.2, r.3));
        let saved = t.clip;
        t.clip = t.clip.intersect(&IRect::cover(b.x0, b.y0, b.x1, b.y1));
        if !t.clip.is_empty() {
            for g in td.glyphs() {
                if let Some(geom) = shape::glyph_of(g.font, g.index) {
                    let gm = m.mul(&Mat { a: g.scale, b: 0.0, c: 0.0, d: g.scale, tx: g.x, ty: g.y });
                    self.draw_geom(geom, &gm, cx, Some(g.color), t, B_NORMAL);
                }
            }
        }
        t.clip = saved;
    }

    // -------------------------------------------------------------- display objects

    /// Draw an object. For `Mode::Root`, `pm` and `pcx` are the object's full
    /// transform; otherwise they are its parent's.
    pub fn render_object(&mut self, o: *mut Obj, pm: &Mat, pcx: &CxForm, t: &mut Target, mode: Mode) {
        if stats::on() {
            stats::add(14, Some(crate::clock::ticks()));
        }
        let ob = unsafe { &*o };
        let d = disp(ob);
        let (mut m, cx) = match mode {
            Mode::Root => (*pm, *pcx),
            Mode::Normal => {
                if !d.visible || d.is_mask {
                    return;
                }
                (pm.mul(&d.matrix), pcx.mul(&d.cxform))
            }
        };
        if !self.mask_mode && cx.mul[3] <= 0.0 && cx.add[3] <= 0.0 && d.filters.is_empty() {
            return;
        }
        let saved = t.clip;
        if let Some((sx, sy, sw, sh)) = d.scroll_rect {
            let r = m.transform_rect(&Rect::xywh(0.0, 0.0, sw, sh));
            t.clip = t.clip.intersect(&IRect::cover(r.x0.round(), r.y0.round(), r.x1.round(), r.y1.round()));
            m = m.mul(&Mat { tx: -sx, ty: -sy, ..Mat::IDENTITY });
        }
        if !t.clip.is_empty() {
            let normal = mode == Mode::Normal && !self.mask_mode;
            let filters: Vec<Filter> = if normal {
                d.filters.iter().filter_map(|f| filters::from_val(*f)).map(|f| f.scaled(self.scale, self.scale)).collect()
            } else {
                Vec::new()
            };
            let blend_mode = if normal { d.blend } else { B_NORMAL };
            let has_mask = normal && !d.mask.is_null();
            let group_alpha = blend_mode == B_LAYER && cx.mul[3] < 1.0;
            if !filters.is_empty() || blend_mode > B_LAYER || has_mask || group_alpha {
                self.render_layered(o, &m, &cx, &filters, blend_mode, has_mask, t);
            } else {
                self.render_content(o, &m, &cx, t);
            }
        }
        t.clip = saved;
    }

    /// The object's own drawing and its children, straight into `t`.
    fn render_content(&mut self, o: *mut Obj, m: &Mat, cx: &CxForm, t: &mut Target) {
        let ob = unsafe { &*o };
        let d = disp(ob);
        let c = Cx::from(cx);
        if !d.opaque_bg.is_nullish() {
            let col = crate::conv::to_uint32(d.opaque_bg).unwrap_or(0);
            let b = local_bounds(ob);
            if !b.is_empty_bounds() {
                self.fill_rect((b.x0, b.y0, b.w(), b.h()), None, 0xFF00_0000 | col, m, &c, t);
            }
        }
        match &mut d.kind {
            DKind::Shape => {
                if let Some(g) = d.symbol.and_then(shape::shape) {
                    self.draw_geom(g, m, &c, None, t, B_NORMAL);
                }
            }
            DKind::Morph => {
                if let Some(g) = d.symbol.and_then(|id| shape::morph_at(id, d.ratio)) {
                    self.draw_geom(g, m, &c, None, t, B_NORMAL);
                }
            }
            DKind::StaticText => {
                if let Some(id) = d.symbol {
                    self.draw_static_text(id, m, &c, t);
                }
            }
            DKind::Bitmap { data, smoothing, .. } => {
                let (data, smoothing) = (*data, *smoothing);
                self.draw_bitmap(data, smoothing, m, &c, t);
            }
            DKind::Text(td) => {
                let td: *const crate::flash::text::TextData = &**td;
                self.draw_text_field(unsafe { &*td }, m, &c, t);
            }
            _ => {}
        }
        if !d.graphics.is_nullish() {
            if let Some(g) = d.graphics.as_obj().and_then(|g| g.native::<crate::flash::graphics::GraphicsData>()) {
                if !g.cmds.is_empty() {
                    match &g.geom {
                        Some((v, geom)) if *v == g.version => {
                            let geom = geom.clone();
                            self.draw_geom(&geom, m, &c, None, t, B_NORMAL);
                        }
                        _ => {
                            let geom = shape::from_commands(&g.cmds);
                            self.draw_geom(&geom, m, &c, None, t, B_NORMAL);
                        }
                    }
                }
            }
        }
        let children = d.children.clone();
        let mut i = 0;
        while i < children.len() {
            let ch = children[i];
            let cd = disp(unsafe { &*ch });
            if cd.clip_depth > 0 {
                let mut j = i + 1;
                while j < children.len() && disp(unsafe { &*children[j] }).depth <= cd.clip_depth as i32 {
                    j += 1;
                }
                self.render_clipped(ch, &children[i + 1..j], m, cx, t);
                i = j;
                continue;
            }
            self.render_object(ch, m, cx, t, Mode::Normal);
            i += 1;
        }
    }

    /// Render a mask object into a coverage buffer covering `r`.
    fn mask_buffer(&mut self, mask: *mut Obj, full: &Mat, r: IRect, origin: (i32, i32)) -> Vec<u32> {
        let (w, h) = (r.w(), r.h());
        let mut buf = vec![0u32; (w * h) as usize];
        let mut mt = Target::part(&mut buf, r, origin);
        let mm = Mat { tx: full.tx - origin.0 as f64, ty: full.ty - origin.1 as f64, ..*full };
        let was = self.mask_mode;
        self.mask_mode = true;
        self.render_object(mask, &mm, &CxForm::IDENTITY, &mut mt, Mode::Root);
        self.mask_mode = was;
        buf
    }

    /// Children `items` masked by the timeline mask layer `mask`.
    fn render_clipped(&mut self, mask: *mut Obj, items: &[*mut Obj], m: &Mat, cx: &CxForm, t: &mut Target) {
        if items.is_empty() {
            return;
        }
        let md = disp(unsafe { &*mask });
        let mm = m.mul(&md.matrix);
        let b = mm.transform_rect(&local_bounds(unsafe { &*mask }));
        let area = IRect::cover(b.x0, b.y0, b.x1, b.y1);
        let r = area.intersect(&t.clip);
        if r.is_empty() {
            return;
        }
        let origin = (area.x0, area.y0);
        let t0 = stats::start();
        let mbuf = self.mask_buffer(mask, &mm, r, origin);
        stats::add(7, t0);
        let (w, h) = (r.w(), r.h());
        let mut buf = vec![0u32; (w * h) as usize];
        {
            let mut lt = Target::part(&mut buf, r, origin);
            let lm = Mat { tx: m.tx - origin.0 as f64, ty: m.ty - origin.1 as f64, ..*m };
            for &it in items {
                self.render_object(it, &lm, cx, &mut lt, Mode::Normal);
            }
        }
        apply_mask(&mut buf, &mbuf);
        composite(&buf, r, &Cx::IDENTITY, B_NORMAL, t);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_layered(&mut self, o: *mut Obj, m: &Mat, cx: &CxForm, filters: &[Filter], mode: u8, has_mask: bool, t: &mut Target) {
        let ob = unsafe { &*o };
        let d = disp(ob);
        let (mut ml, mut mt, mut mr, mut mb) = (0.0, 0.0, 0.0, 0.0);
        for f in filters {
            let (l, tp_, r, b) = f.margins();
            ml += l;
            mt += tp_;
            mr += r;
            mb += b;
        }
        let (ml, mt, mr, mb) = (ml.ceil() as i32, mt.ceil() as i32, mr.ceil() as i32, mb.ceil() as i32);
        let dev = if d.scroll_rect.is_some() {
            t.clip
        } else {
            let b = m.transform_rect(&local_bounds(ob));
            IRect::cover(b.x0, b.y0, b.x1, b.y1)
        };
        if dev.is_empty() {
            return;
        }
        let area = IRect { x0: dev.x0 - ml, y0: dev.y0 - mt, x1: dev.x1 + mr, y1: dev.y1 + mb };
        let limit = IRect { x0: t.clip.x0 - mr, y0: t.clip.y0 - mb, x1: t.clip.x1 + ml, y1: t.clip.y1 + mt };
        let r = area.intersect(&limit);
        if r.is_empty() || (r.w() as i64) * (r.h() as i64) > 64 * 1024 * 1024 {
            return;
        }
        let (w, h) = (r.w(), r.h());
        let origin = (area.x0, area.y0);
        let mut buf = vec![0u32; (w * h) as usize];
        {
            let mut lt = Target::part(&mut buf, r, origin);
            let lm = Mat { tx: m.tx - origin.0 as f64, ty: m.ty - origin.1 as f64, ..*m };
            self.render_content(o, &lm, &CxForm::IDENTITY, &mut lt);
        }
        let t0 = stats::start();
        fcache::apply(filters, &mut buf, w as usize, h as usize);
        stats::add(5, t0);
        if has_mask {
            let t0 = stats::start();
            let full = self.stage_to_target.mul(&concat_matrix(unsafe { &*d.mask }));
            let mbuf = self.mask_buffer(d.mask, &full, r, origin);
            apply_mask(&mut buf, &mbuf);
            stats::add(7, t0);
        }
        let t0 = stats::start();
        composite(&buf, r, &Cx::from(cx), mode, t);
        stats::add(6, t0);
    }
}

/// Pixels of a fill's bitmap, and how many of them span one logical pixel
/// (more than one for a high-resolution copy, used when `hires`).
type Pixels = (&'static [u32], u32, u32, (f64, f64));

/// Note that a bitmap was shown at the output resolution.
fn mark_shown(b: &crate::flash::bitmapdata::BmpData) {
    use std::sync::atomic::Ordering::Relaxed;
    if !b.shown.load(Relaxed) && !b.shown.swap(true, Relaxed) && b.scratch {
        crate::flash::bitmapdata::SHOWN_SCRATCH.lock().unwrap().push(b as *const _ as usize);
    }
}

fn bitmap_pixels(src: &BmpRef, hires: bool) -> Option<Pixels> {
    match src {
        BmpRef::Symbol(id) => {
            let b = symbol_bits(*id)?;
            Some((&b.2[..], b.0, b.1, (1.0, 1.0)))
        }
        BmpRef::Data(v) => {
            let b = unsafe { &*bmp_ptr(*v)? };
            if hires {
                mark_shown(b);
            }
            if let (Some(hi), true) = (&b.hi, hires) {
                let px: &'static [u32] = unsafe { &*(&hi.px[..] as *const [u32]) };
                return Some((px, hi.w, hi.h, (hi.sx, hi.sy)));
            }
            let px: &'static [u32] = unsafe { &*(b.px_ref() as *const [u32]) };
            if px.len() < (b.w * b.h) as usize {
                return None;
            }
            Some((px, b.w, b.h, (1.0, 1.0)))
        }
    }
}

/// A scale within half a pixel of 1 across the whole bitmap becomes 1, so a
/// high-resolution copy shown at its own size is copied, not resampled.
fn snap(mut m: Mat, w: u32, h: u32) -> Mat {
    if m.b == 0.0 && m.c == 0.0 && (m.a - 1.0).abs() * (w as f64) < 0.5 && (m.d - 1.0).abs() * (h as f64) < 0.5 {
        m.a = 1.0;
        m.d = 1.0;
        let near = |v: f64| if (v - v.round()).abs() < 1e-3 { v.round() } else { v };
        m.tx = near(m.tx);
        m.ty = near(m.ty);
    }
    m
}

/// Multiply a layer by a mask's alpha.
fn apply_mask(buf: &mut [u32], mask: &[u32]) {
    for (p, m) in buf.iter_mut().zip(mask) {
        let a = m >> 24;
        *p = if a == 0 { 0 } else { scale(*p, a + (a >> 7)) };
    }
}

/// Composite a layer placed at `r` onto the target.
fn composite(buf: &[u32], r: IRect, cx: &Cx, mode: u8, t: &mut Target) {
    let c = r.intersect(&t.clip);
    if c.is_empty() {
        return;
    }
    let ident = cx.is_identity();
    let lw = r.w() as usize;
    let row = |y: i32, dst: &mut [u32]| {
        let src = &buf[(y - r.y0) as usize * lw + (c.x0 - r.x0) as usize..][..c.w() as usize];
        for (d, &s) in dst.iter_mut().zip(src) {
            let s = if ident { s } else { cx.apply(s) };
            if s == 0 && mode <= B_LAYER {
                continue;
            }
            *d = if mode <= B_LAYER { over(*d, s) } else { blend(mode, *d, s) };
        }
    };
    for_rows(c, t, &row);
}

/// Run `row` over the rows of `c` (inside `t`), on the render pool when
/// there are many pixels. Each row is handled once, by one thread.
fn for_rows(c: IRect, t: &mut Target, row: &(dyn Fn(i32, &mut [u32]) + Sync)) {
    if (c.w() as i64) * (c.h() as i64) >= BIG_DRAW {
        let (w, x0, y0) = (c.w() as usize, c.x0, c.y0);
        let out = pool::SharedMut(t.px.as_mut_ptr());
        let (tw, tox, toy) = (t.w, t.ox, t.oy);
        pool::par_for(c.h() as usize, (32768 / w).max(1), &|range| {
            for r in range {
                let y = y0 + r as i32;
                let i = ((y - toy) * tw + (x0 - tox)) as usize;
                // rows are disjoint
                row(y, unsafe { out.slice(i, w) });
            }
        });
        return;
    }
    for y in c.y0..c.y1 {
        let i = t.idx(c.x0, y);
        row(y, &mut t.px[i..][..c.w() as usize]);
    }
}

/// Copy a bitmap at an integer offset, through a color transform.
fn blit(b: &Bits, dx: i32, dy: i32, cx: &Cx, t: &mut Target, mode: u8) {
    let r = IRect { x0: dx, y0: dy, x1: dx + b.w as i32, y1: dy + b.h as i32 };
    let c = r.intersect(&t.clip);
    if c.is_empty() {
        return;
    }
    let ident = cx.is_identity();
    let row = |y: i32, dst: &mut [u32]| {
        let src = &b.px[((y - dy) as u32 * b.w) as usize + (c.x0 - dx) as usize..][..c.w() as usize];
        if ident && mode == B_NORMAL {
            for (d, &s) in dst.iter_mut().zip(src) {
                *d = over(*d, s);
            }
            return;
        }
        for (d, &s) in dst.iter_mut().zip(src) {
            let s = if ident { s } else { cx.apply(s) };
            *d = if mode == B_NORMAL { over(*d, s) } else { blend(mode, *d, s) };
        }
    };
    for_rows(c, t, &row);
}

// ------------------------------------------------------------------ entry points

// ------------------------------------------------------------------ preparation

/// Do everything that changes shared state before drawing: decode bitmaps,
/// lay out text, build Graphics geometry. Drawing itself then only reads the
/// display tree, so bands of a frame can be drawn on several threads.
pub fn prepare(o: *mut Obj) {
    static FONTS: std::sync::Once = std::sync::Once::new();
    FONTS.call_once(crate::flash::text::preload_fonts);
    prepare_tree(o, 0);
}

fn prepare_bitmap(v: Val) {
    if let Some(b) = bmp_ptr(v) {
        unsafe { (*b).data() };
    }
}

fn prepare_tree(o: *mut Obj, depth: u32) {
    if o.is_null() || depth > 256 {
        return;
    }
    let ob = unsafe { &mut *o };
    let Some(d) = try_disp(Val::obj(ob)) else { return };
    match &mut d.kind {
        DKind::Bitmap { data, .. } => prepare_bitmap(*data),
        DKind::Text(td) => td.layout(),
        _ => {}
    }
    if let Some(g) = d.graphics.as_obj().and_then(|g| g.native_mut::<crate::flash::graphics::GraphicsData>()) {
        if !g.cmds.is_empty() && g.geom.as_ref().is_none_or(|(v, _)| *v != g.version) {
            let geom = shape::from_commands(&g.cmds);
            for it in &geom.items {
                let f = match it {
                    Item::Fill { spec, .. } => spec,
                    Item::Stroke { spec, .. } => &spec.fill,
                };
                if let FillSpec::Bitmap { src: BmpRef::Data(v), .. } = f {
                    prepare_bitmap(*v);
                }
            }
            g.geom = Some((g.version, std::sync::Arc::new(geom)));
        } else if let Some((_, geom)) = &g.geom {
            // the bitmaps a fill uses may have been replaced or redrawn
            for it in &geom.items {
                if let Item::Fill { spec: FillSpec::Bitmap { src: BmpRef::Data(v), .. }, .. } = it {
                    prepare_bitmap(*v);
                }
            }
        }
    }
    if !d.mask.is_null() {
        prepare_tree(d.mask, depth + 1);
    }
    for &c in &d.children.clone() {
        prepare_tree(c, depth + 1);
    }
}

/// Does drawing `v` (a display object or BitmapData) gain from a higher
/// resolution: does it hold vector shapes, text, or bitmaps that have
/// high-resolution copies of their own?
pub fn gains_resolution(v: Val) -> bool {
    if let Some(b) = bmp_ptr(v) {
        return unsafe { (*b).hi.is_some() };
    }
    match v.as_obj() {
        Some(o) => tree_gains(o, 0),
        None => false,
    }
}

fn tree_gains(o: *mut Obj, depth: u32) -> bool {
    if o.is_null() || depth > 256 {
        return false;
    }
    let Some(d) = try_disp(Val::obj(unsafe { &mut *o })) else { return false };
    let own = match &d.kind {
        DKind::Shape | DKind::Morph | DKind::StaticText | DKind::Text(_) => true,
        DKind::Bitmap { data, .. } => gains_resolution(*data),
        _ => false,
    };
    let graphics = d
        .graphics
        .as_obj()
        .and_then(|g| g.native::<crate::flash::graphics::GraphicsData>())
        .is_some_and(|g| !g.cmds.is_empty());
    own || graphics || d.children.iter().any(|&c| disp(unsafe { &*c }).visible && tree_gains(c, depth + 1))
}

/// Raw pointers handed to band threads; the display tree is not touched by
/// anything else while they run.
struct Shared(*mut Obj);
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    fn get(&self) -> *mut Obj {
        self.0
    }
}

/// Draw the rows of `clip` in bands on the render pool. `draw` gets a fresh
/// renderer per thread and a target holding one band; results are the same
/// for any number of threads.
/// Draw `clip` of a surface in bands of rows on the render pool. `px` holds
/// rows `w` wide whose first pixel is at `origin`.
#[allow(clippy::too_many_arguments)]
fn in_bands(
    px: &mut [u32],
    w: i32,
    origin: (i32, i32),
    clip: IRect,
    threads: usize,
    make: &(dyn Fn() -> Renderer + Sync),
    draw: &(dyn Fn(&mut Renderer, &mut Target) + Sync),
) {
    if clip.is_empty() {
        return;
    }
    let h = clip.h();
    // more bands than threads balances uneven content
    let bands = (threads * 2).min(h.max(1) as usize).max(1);
    let rows = (h as usize).div_ceil(bands);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (ox, oy) = origin;
    let body = &mut px[((clip.y0 - oy) * w) as usize..((clip.y1 - oy) * w) as usize];
    let chunks: Vec<std::sync::Mutex<(i32, &mut [u32])>> =
        body.chunks_mut(rows * w as usize).enumerate().map(|(i, c)| std::sync::Mutex::new((clip.y0 + (i * rows) as i32, c))).collect();
    let work = || {
        let mut r = make();
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(c) = chunks.get(i) else { break };
            let mut g = c.lock().unwrap();
            let (y0, ref mut px) = *g;
            let y1 = y0 + (px.len() / w as usize) as i32;
            let mut t = Target { px, w, ox, oy: y0, clip: IRect { x0: ox, y0, x1: ox + w, y1 } };
            t.clip = t.clip.intersect(&clip);
            draw(&mut r, &mut t);
        }
    };
    if threads <= 1 {
        work();
    } else {
        pool::with_threads(threads).run(&work);
    }
}

/// Draw the stage scaled by (kx, ky) into a new w x h frame.
pub fn render_stage_with(k: (f64, f64), w: i32, h: i32, threads: usize) -> Vec<u32> {
    let p = player();
    prepare(p.stage);
    let bg = 0xFF00_0000 | (p.background & 0xFF_FFFF);
    let mut buf = vec![bg; (w * h) as usize];
    let m = Mat { a: k.0, b: 0.0, c: 0.0, d: k.1, tx: 0.0, ty: 0.0 };
    let stage = Shared(p.stage);
    // GCCS_RENDER_LOGICAL=1 ignores high-resolution copies (for checks)
    static LOGICAL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let hires = !*LOGICAL.get_or_init(|| std::env::var_os("GCCS_RENDER_LOGICAL").is_some());
    let make = || {
        let mut r = Renderer::new(m, k.0.min(k.1));
        r.hires = hires;
        r
    };
    in_bands(&mut buf, w, (0, 0), IRect::wh(w, h), threads, &make, &|r, t| r.render_object(stage.get(), &m, &CxForm::IDENTITY, t, Mode::Root));
    buf
}

/// Threads for drawing frames: GCCS_RENDER_THREADS, else the CPU count (max 16).
pub fn render_threads() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("GCCS_RENDER_THREADS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16))
            .max(1)
    })
}

// ------------------------------------------------------------------ output

/// How the stage reaches the screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScaleMode {
    /// vectors, text and the bitmaps the game draws into are rendered at the
    /// output resolution (the default)
    Native,
    /// Flash's own pixels: the stage is drawn at its logical size, then
    /// enlarged with nearest-neighbour sampling
    Exact,
}

struct Output {
    mode: ScaleMode,
    scale: f64,
}

static OUTPUT: std::sync::Mutex<Output> = std::sync::Mutex::new(Output { mode: ScaleMode::Native, scale: 1.0 });

/// Set the scale mode and the expected stage-to-output scale. The scale
/// decides the resolution of new high-resolution bitmap copies.
pub fn set_output(mode: ScaleMode, scale: f64) {
    *OUTPUT.lock().unwrap() = Output { mode, scale };
}

pub fn scale_mode() -> ScaleMode {
    OUTPUT.lock().unwrap().mode
}

/// Resolution multiplier S for BitmapData copies the game draws vectors
/// into: the output scale, at most 4; 1 (no copies) in exact mode or when
/// GCCS_BACKING_SCALE=1. GCCS_BACKING_SCALE=k forces k.
pub fn backing_scale() -> f64 {
    static FORCED: std::sync::OnceLock<Option<f64>> = std::sync::OnceLock::new();
    let o = OUTPUT.lock().unwrap();
    if o.mode == ScaleMode::Exact {
        return 1.0;
    }
    let s = FORCED.get_or_init(|| std::env::var("GCCS_BACKING_SCALE").ok().and_then(|v| v.parse().ok())).unwrap_or(o.scale);
    // below about 1.1x a copy would cost memory for no visible gain
    if s < 1.1 {
        1.0
    } else {
        s.min(4.0)
    }
}

/// Draw a frame for an out_w x out_h output: the stage fitted inside it
/// keeping its aspect ratio, centred, with black bars where it does not
/// fill the output.
pub fn render_frame(out_w: i32, out_h: i32) -> Vec<u32> {
    render_frame_with(out_w, out_h, render_threads())
}

/// Where the stage goes in an out_w x out_h output: (x, y, width, height).
pub fn frame_layout(out_w: i32, out_h: i32) -> (i32, i32, i32, i32) {
    let l = lib();
    let (sw, sh) = (l.stage_w, l.stage_h);
    let fit = (out_w as f64 / sw).min(out_h as f64 / sh);
    let (mut fw, mut fh) = (((sw * fit).round() as i32).clamp(1, out_w.max(1)), ((sh * fit).round() as i32).clamp(1, out_h.max(1)));
    // within a pixel of the output's shape: fill it exactly
    if out_w - fw <= 1 && out_h - fh <= 1 {
        (fw, fh) = (out_w, out_h);
    }
    ((out_w - fw) / 2, (out_h - fh) / 2, fw, fh)
}

pub fn render_frame_with(out_w: i32, out_h: i32, threads: usize) -> Vec<u32> {
    let l = lib();
    let (sw, sh) = (l.stage_w, l.stage_h);
    let (ox, oy, fw, fh) = frame_layout(out_w, out_h);
    let frame = match scale_mode() {
        ScaleMode::Native => render_stage_with((fw as f64 / sw, fh as f64 / sh), fw, fh, threads),
        ScaleMode::Exact => {
            let (lw, lh) = (sw.round() as i32, sh.round() as i32);
            let one = render_stage_with((1.0, 1.0), lw, lh, threads);
            scale_nearest(&one, lw, lh, fw, fh)
        }
    };
    if (fw, fh) == (out_w, out_h) {
        return frame;
    }
    let mut out = vec![0xFF00_0000u32; (out_w * out_h) as usize];
    for y in 0..fh {
        let d = ((y + oy) * out_w + ox) as usize;
        out[d..d + fw as usize].copy_from_slice(&frame[(y * fw) as usize..][..fw as usize]);
    }
    out
}

/// Enlarge (or shrink) a w x h image to dw x dh, nearest pixel.
pub fn scale_nearest(src: &[u32], w: i32, h: i32, dw: i32, dh: i32) -> Vec<u32> {
    if (w, h) == (dw, dh) {
        return src.to_vec();
    }
    let xs: Vec<usize> = (0..dw).map(|x| ((x as i64 * w as i64) / dw as i64) as usize).collect();
    let mut out = Vec::with_capacity((dw * dh) as usize);
    for y in 0..dh {
        let row = &src[((y as i64 * h as i64 / dh as i64) as usize) * w as usize..][..w as usize];
        out.extend(xs.iter().map(|&x| row[x]));
    }
    out
}

/// Threads for BitmapData.draw into large bitmaps (GCCS_DRAW_THREADS, else
/// the render threads).
/// Drawings into bitmaps covering at least this many pixels are split
/// among the render threads.
const BIG_DRAW: i64 = 1 << 14;

fn draw_threads() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("GCCS_DRAW_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or_else(render_threads).max(1))
}

/// BitmapData.draw: draw `source` (a display object or BitmapData) into
/// `dst` pixels. `scale` is the target's resolution multiplier (filter
/// sizes, hairlines); `hires` lets bitmaps be drawn from their
/// high-resolution copies (for display-only targets).
#[allow(clippy::too_many_arguments)]
pub fn draw_into(dst: &mut [u32], w: i32, h: i32, source: Val, matrix: &Mat, cx: &CxForm, mode: u8, clip: IRect, smoothing: bool, scale: f64, hires: bool) {
    let clip = clip.intersect(&IRect::wh(w, h));
    if clip.is_empty() {
        return;
    }
    let make = || {
        let mut r = Renderer::new(Mat::IDENTITY, scale);
        r.hires = hires;
        r
    };
    let mut r = make();
    if let Some(b) = bmp_ptr(source) {
        let b = unsafe { &mut *b };
        if b.w == 0 || b.h == 0 {
            return;
        }
        b.data();
        let mut t = Target::new(dst, w, h);
        t.clip = clip;
        let Some((px, bw, bh, k)) = bitmap_pixels(&BmpRef::Data(source), hires) else { return };
        let m = matrix.mul(&Mat { a: 1.0 / k.0, d: 1.0 / k.1, ..Mat::IDENTITY });
        let m = if k != (1.0, 1.0) { snap(m, bw, bh) } else { m };
        let keep;
        let px = if px.as_ptr() == t.px.as_ptr() {
            keep = px.to_vec();
            &keep[..]
        } else {
            px
        };
        let bits = Bits { px, w: bw, h: bh };
        let c = Cx::from(cx);
        let mode = if mode == B_LAYER { B_NORMAL } else { mode };
        let int = |v: f64| (v - v.round()).abs() < 1e-6;
        if m.a == 1.0 && m.d == 1.0 && m.b == 0.0 && m.c == 0.0 && int(m.tx) && int(m.ty) {
            blit(&bits, m.tx.round() as i32, m.ty.round() as i32, &c, &mut t, mode);
            return;
        }
        let paint = Paint::Bitmap { bits, inv: m.invert(), repeat: false, smooth: smoothing, cx: c };
        r.path.clear();
        let (fw, fh) = (bw as f64, bh as f64);
        let a = tp(&m, 0.0, 0.0);
        r.path.move_to(a.0, a.1);
        for (x, y) in [(fw, 0.0), (fw, fh), (0.0, fh)] {
            let q = tp(&m, x, y);
            r.path.line_to(q.0, q.1);
        }
        r.path.close();
        r.fill_lines(false, Rule::NonZero, &paint, &mut t, mode);
        return;
    }
    let Some(o) = source.as_obj() else { return };
    if try_disp(source).is_none() {
        return;
    }
    let t0 = stats::start();
    prepare(o);
    stats::add(12, t0);
    let to_target = matrix.mul(&concat_matrix(o).invert());
    let make = || {
        let mut r = make();
        r.stage_to_target = to_target;
        r
    };
    let src = Shared(o);
    let b = matrix.transform_rect(&local_bounds(&*o));
    if mode <= B_LAYER {
        // large drawings are drawn in bands on the render pool; the object's
        // bounds decide (filters inside may reach a little further, which
        // only matters for this choice)
        let area = IRect::cover(b.x0, b.y0, b.x1, b.y1).intersect(&clip);
        let big = !area.is_empty() && (area.w() as i64) * (area.h() as i64) >= BIG_DRAW;
        let threads = if big { draw_threads() } else { 1 };
        let t0 = stats::start();
        in_bands(dst, w, (0, 0), clip, threads, &make, &|r, t| r.render_object(src.get(), matrix, cx, t, Mode::Root));
        stats::add(13, t0);
    } else {
        // a blend mode applies within the object's bounds (plus a pixel of
        // anti-aliasing), as in Flash
        let area = IRect::cover(b.x0 - 1.0, b.y0 - 1.0, b.x1 + 1.0, b.y1 + 1.0).intersect(&clip);
        if area.is_empty() {
            return;
        }
        let mut buf = vec![0u32; (area.w() * area.h()) as usize];
        let big = (area.w() as i64) * (area.h() as i64) >= BIG_DRAW;
        let threads = if big { draw_threads() } else { 1 };
        let t0 = stats::start();
        in_bands(&mut buf, area.w(), (area.x0, area.y0), area, threads, &make, &|r, t| r.render_object(src.get(), matrix, cx, t, Mode::Root));
        stats::add(13, t0);
        let mut t = Target::new(dst, w, h);
        t.clip = clip;
        composite(&buf, area, &Cx::IDENTITY, mode, &mut t);
    }
}
