//! Vector geometry in local (pixel) coordinates: SWF shapes, morph shapes,
//! font glyphs and Graphics drawings, each turned into an ordered list of
//! fills and strokes. Library geometry is built once and cached.

use std::sync::{LazyLock, Mutex};

use rustc_hash::FxHashMap;
use swf::{FillStyle, LineCapStyle, LineJoinStyle, ShapeRecord};

use super::paint::Gradient;
use super::raster::Rule;
use crate::flash::geom::Mat;
use crate::flash::graphics::{self, Cmd};
use crate::gc::Val;
use crate::swfdata::{lib, Char};

/// One edge in local coordinates, with its start point.
#[derive(Clone, Copy, Debug)]
pub enum Seg {
    Line { x0: f64, y0: f64, x1: f64, y1: f64 },
    Quad { x0: f64, y0: f64, cx: f64, cy: f64, x1: f64, y1: f64 },
    Cubic { x0: f64, y0: f64, c1x: f64, c1y: f64, c2x: f64, c2y: f64, x1: f64, y1: f64 },
}

impl Seg {
    pub fn start(&self) -> (f64, f64) {
        match *self {
            Seg::Line { x0, y0, .. } | Seg::Quad { x0, y0, .. } | Seg::Cubic { x0, y0, .. } => (x0, y0),
        }
    }

    /// The range of y the segment covers after `m` (from its control
    /// points, which enclose the curve).
    #[inline]
    pub fn y_range(&self, m: &Mat) -> (f64, f64) {
        let y = |x: f64, y: f64| m.b * x + m.d * y + m.ty;
        let (a, b, c, d) = match *self {
            Seg::Line { x0, y0, x1, y1 } => {
                let (a, b) = (y(x0, y0), y(x1, y1));
                (a, b, a, b)
            }
            Seg::Quad { x0, y0, cx, cy, x1, y1 } => {
                let c = y(cx, cy);
                (y(x0, y0), c, c, y(x1, y1))
            }
            Seg::Cubic { x0, y0, c1x, c1y, c2x, c2y, x1, y1 } => (y(x0, y0), y(c1x, c1y), y(c2x, c2y), y(x1, y1)),
        };
        (a.min(b).min(c).min(d), a.max(b).max(c).max(d))
    }
}

#[derive(Clone, Debug)]
pub enum BmpRef {
    Symbol(u16),
    Data(Val),
}

#[derive(Clone, Debug)]
pub enum FillSpec {
    Solid(u32),
    Gradient(Gradient),
    /// matrix: bitmap pixels to local pixels
    Bitmap { src: BmpRef, matrix: Mat, repeat: bool, smooth: bool },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CapK {
    Round,
    None,
    Square,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum JoinK {
    Round,
    Bevel,
    Miter(f64),
}

#[derive(Clone, Debug)]
pub struct LineSpec {
    pub width: f64,
    pub fill: FillSpec,
    pub start_cap: CapK,
    pub end_cap: CapK,
    pub join: JoinK,
    pub scale_x: bool,
    pub scale_y: bool,
}

#[derive(Clone, Debug)]
pub enum Item {
    Fill { spec: FillSpec, rule: Rule, edges: Vec<Seg> },
    /// each path is a run of connected edges
    Stroke { spec: LineSpec, paths: Vec<Vec<Seg>> },
}

#[derive(Clone, Debug, Default)]
pub struct Geom {
    pub items: Vec<Item>,
    /// local bounds of all edges and control points, grown by scaling strokes
    pub bounds: crate::flash::geom::Rect,
    /// half width of the widest stroke that does not scale (device pixels at scale 1)
    pub fixed_pad: f64,
    /// unique to this geometry, which does not change once it is made
    pub serial: u64,
}

impl Geom {
    /// Compute the bounds once the items are complete.
    fn finish(mut self) -> Geom {
        use crate::flash::geom::Rect;
        let mut b = Rect::EMPTY;
        let mut fixed: f64 = 0.0;
        let grow = |b: &mut Rect, segs: &[Seg], pad: f64| {
            for sg in segs {
                let pts: &[(f64, f64)] = &match *sg {
                    Seg::Line { x0, y0, x1, y1 } => [(x0, y0), (x1, y1), (x1, y1), (x1, y1)],
                    Seg::Quad { x0, y0, cx, cy, x1, y1 } => [(x0, y0), (cx, cy), (x1, y1), (x1, y1)],
                    Seg::Cubic { x0, y0, c1x, c1y, c2x, c2y, x1, y1 } => [(x0, y0), (c1x, c1y), (c2x, c2y), (x1, y1)],
                };
                for &(x, y) in pts {
                    b.include(x - pad, y - pad);
                    b.include(x + pad, y + pad);
                }
            }
        };
        for it in &self.items {
            match it {
                Item::Fill { edges, .. } => grow(&mut b, edges, 0.0),
                Item::Stroke { spec, paths } => {
                    let miter = match spec.join {
                        JoinK::Miter(l) => l.max(1.0),
                        _ => 1.0,
                    };
                    let half = spec.width.max(1.0) / 2.0 * miter * std::f64::consts::SQRT_2;
                    if spec.scale_x && spec.scale_y {
                        for p in paths {
                            grow(&mut b, p, half);
                        }
                    } else {
                        fixed = fixed.max(half);
                        for p in paths {
                            grow(&mut b, p, 0.0);
                        }
                    }
                }
            }
        }
        self.bounds = b;
        self.fixed_pad = fixed;
        self.serial = super::next_version();
        self
    }
}

// ------------------------------------------------------------------ SWF records

fn argb(c: &swf::Color) -> u32 {
    ((c.a as u32) << 24) | ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32
}

fn grad_of(g: &swf::Gradient, radial: bool, focal: f64) -> Gradient {
    Gradient {
        radial,
        stops: g.records.iter().map(|r| (r.ratio, argb(&r.color))).collect(),
        matrix: Mat::from_swf(&g.matrix),
        spread: g.spread as u8,
        linear_rgb: g.interpolation == swf::GradientInterpolation::LinearRgb,
        focal,
    }
}

pub fn fill_spec(f: &FillStyle) -> Option<FillSpec> {
    Some(match f {
        FillStyle::Color(c) => FillSpec::Solid(argb(c)),
        FillStyle::LinearGradient(g) => FillSpec::Gradient(grad_of(g, false, 0.0)),
        FillStyle::RadialGradient(g) => FillSpec::Gradient(grad_of(g, true, 0.0)),
        FillStyle::FocalGradient { gradient, focal_point } => {
            FillSpec::Gradient(grad_of(gradient, true, focal_point.to_f64()))
        }
        FillStyle::Bitmap { id, matrix, is_smoothed, is_repeating } => {
            if *id == 0xFFFF || !matches!(lib().get(*id), Some(Char::Bitmap(_))) {
                return None;
            }
            // bitmap pixels map to twips: scale the linear part to pixels
            let mut m = Mat::from_swf(matrix);
            m.a /= 20.0;
            m.b /= 20.0;
            m.c /= 20.0;
            m.d /= 20.0;
            FillSpec::Bitmap { src: BmpRef::Symbol(*id), matrix: m, repeat: *is_repeating, smooth: *is_smoothed }
        }
    })
}

fn cap(c: LineCapStyle) -> CapK {
    match c {
        LineCapStyle::Round => CapK::Round,
        LineCapStyle::None => CapK::None,
        LineCapStyle::Square => CapK::Square,
    }
}

pub fn line_spec(l: &swf::LineStyle) -> LineSpec {
    LineSpec {
        width: l.width().to_pixels(),
        fill: fill_spec(l.fill_style()).unwrap_or(FillSpec::Solid(0)),
        start_cap: cap(l.start_cap()),
        end_cap: cap(l.end_cap()),
        join: match l.join_style() {
            LineJoinStyle::Round => JoinK::Round,
            LineJoinStyle::Bevel => JoinK::Bevel,
            LineJoinStyle::Miter(m) => JoinK::Miter(m.to_f64()),
        },
        scale_x: l.allow_scale_x(),
        scale_y: l.allow_scale_y(),
    }
}

/// A shape-record event with absolute positions.
pub enum Ev<'a> {
    Change { move_to: Option<(f64, f64)>, fill0: Option<u32>, fill1: Option<u32>, line: Option<u32>, styles: Option<&'a swf::ShapeStyles> },
    Edge { ctrl: Option<(f64, f64)>, to: (f64, f64) },
}

/// Events of a record list, positions in pixels.
pub fn events(records: &[ShapeRecord]) -> Vec<Ev<'_>> {
    let (mut x, mut y) = (0i32, 0i32);
    let px = |v: i32| v as f64 / 20.0;
    let mut out = Vec::with_capacity(records.len());
    for r in records {
        match r {
            ShapeRecord::StyleChange(s) => {
                let mv = s.move_to.map(|p| {
                    x = p.x.get();
                    y = p.y.get();
                    (px(x), px(y))
                });
                out.push(Ev::Change {
                    move_to: mv,
                    fill0: s.fill_style_0,
                    fill1: s.fill_style_1,
                    line: s.line_style,
                    styles: s.new_styles.as_ref(),
                });
            }
            ShapeRecord::StraightEdge { delta } => {
                x += delta.dx.get();
                y += delta.dy.get();
                out.push(Ev::Edge { ctrl: None, to: (px(x), px(y)) });
            }
            ShapeRecord::CurvedEdge { control_delta, anchor_delta } => {
                let (cx, cy) = (x + control_delta.dx.get(), y + control_delta.dy.get());
                x = cx + anchor_delta.dx.get();
                y = cy + anchor_delta.dy.get();
                out.push(Ev::Edge { ctrl: Some((px(cx), px(cy))), to: (px(x), px(y)) });
            }
        }
    }
    out
}

/// Turns shape events into fills and strokes, per style group.
struct Builder {
    fills: Vec<Option<FillSpec>>,
    lines: Vec<LineSpec>,
    fill_edges: Vec<Vec<Seg>>,
    line_paths: Vec<Vec<Vec<Seg>>>,
    open: bool,
    out: Geom,
}

impl Builder {
    fn new(fills: Vec<Option<FillSpec>>, lines: Vec<LineSpec>) -> Builder {
        let nf = fills.len();
        let nl = lines.len();
        Builder {
            fills,
            lines,
            fill_edges: vec![Vec::new(); nf],
            line_paths: vec![Vec::new(); nl],
            open: false,
            out: Geom::default(),
        }
    }

    fn flush(&mut self) {
        for (i, e) in self.fill_edges.iter_mut().enumerate() {
            if !e.is_empty() {
                if let Some(spec) = self.fills[i].clone() {
                    self.out.items.push(Item::Fill { spec, rule: Rule::EvenOdd, edges: std::mem::take(e) });
                }
                e.clear();
            }
        }
        for (i, p) in self.line_paths.iter_mut().enumerate() {
            p.retain(|x| !x.is_empty());
            if !p.is_empty() {
                self.out.items.push(Item::Stroke { spec: self.lines[i].clone(), paths: std::mem::take(p) });
            }
        }
        self.open = false;
    }

    fn run(mut self, evs: &[Ev], glyph: bool) -> Geom {
        let (mut x, mut y) = (0.0, 0.0);
        let (mut f0, mut f1, mut ln) = (0usize, 0usize, 0usize);
        if glyph {
            f1 = 1;
        }
        for e in evs {
            match e {
                Ev::Change { move_to, fill0, fill1, line, styles } => {
                    if let Some(s) = styles {
                        self.flush();
                        let fills = s.fill_styles.iter().map(fill_spec).collect::<Vec<_>>();
                        let lines = s.line_styles.iter().map(line_spec).collect::<Vec<_>>();
                        self = Builder::new(fills, lines).with_out(std::mem::take(&mut self.out));
                        (f0, f1, ln) = (0, 0, 0);
                    }
                    if let Some(v) = fill0 {
                        f0 = *v as usize;
                    }
                    if let Some(v) = fill1 {
                        f1 = *v as usize;
                    }
                    if let Some(v) = line {
                        ln = *v as usize;
                        self.open = false;
                    }
                    if let Some(p) = move_to {
                        (x, y) = *p;
                        self.open = false;
                    }
                }
                Ev::Edge { ctrl, to } => {
                    let seg = match ctrl {
                        None => Seg::Line { x0: x, y0: y, x1: to.0, y1: to.1 },
                        Some((cx, cy)) => Seg::Quad { x0: x, y0: y, cx: *cx, cy: *cy, x1: to.0, y1: to.1 },
                    };
                    (x, y) = *to;
                    if glyph {
                        if !self.fill_edges.is_empty() {
                            self.fill_edges[0].push(seg);
                        }
                        continue;
                    }
                    if f0 != f1 {
                        for f in [f0, f1] {
                            if f > 0 && f <= self.fill_edges.len() {
                                self.fill_edges[f - 1].push(seg);
                            }
                        }
                    }
                    if ln > 0 && ln <= self.line_paths.len() {
                        let paths = &mut self.line_paths[ln - 1];
                        if !self.open || paths.is_empty() {
                            paths.push(Vec::new());
                            self.open = true;
                        }
                        paths.last_mut().unwrap().push(seg);
                    }
                }
            }
        }
        self.flush();
        self.out.finish()
    }

    fn with_out(mut self, out: Geom) -> Builder {
        self.out = out;
        self
    }
}

pub fn from_records(styles: &swf::ShapeStyles, records: &[ShapeRecord]) -> Geom {
    let fills = styles.fill_styles.iter().map(fill_spec).collect();
    let lines = styles.line_styles.iter().map(line_spec).collect();
    Builder::new(fills, lines).run(&events(records), false)
}

/// A glyph outline: every edge belongs to the one fill.
pub fn glyph(records: &[ShapeRecord]) -> Geom {
    Builder::new(vec![Some(FillSpec::Solid(0xFF00_0000))], Vec::new()).run(&events(records), true)
}

// ------------------------------------------------------------------ morph shapes

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn lerp_color(a: u32, b: u32, t: f64) -> u32 {
    let mut o = 0;
    for s in [24u32, 16, 8, 0] {
        let v = lerp(((a >> s) & 0xFF) as f64, ((b >> s) & 0xFF) as f64, t).round() as u32;
        o |= v.min(255) << s;
    }
    o
}

fn lerp_mat(a: &Mat, b: &Mat, t: f64) -> Mat {
    Mat {
        a: lerp(a.a, b.a, t),
        b: lerp(a.b, b.b, t),
        c: lerp(a.c, b.c, t),
        d: lerp(a.d, b.d, t),
        tx: lerp(a.tx, b.tx, t),
        ty: lerp(a.ty, b.ty, t),
    }
}

fn lerp_fill(a: Option<FillSpec>, b: Option<FillSpec>, t: f64) -> Option<FillSpec> {
    Some(match (a?, b) {
        (FillSpec::Solid(x), Some(FillSpec::Solid(y))) => FillSpec::Solid(lerp_color(x, y, t)),
        (FillSpec::Gradient(mut g), Some(FillSpec::Gradient(h))) => {
            for (s, e) in g.stops.iter_mut().zip(&h.stops) {
                s.0 = lerp(s.0 as f64, e.0 as f64, t).round() as u8;
                s.1 = lerp_color(s.1, e.1, t);
            }
            g.matrix = lerp_mat(&g.matrix, &h.matrix, t);
            g.focal = lerp(g.focal, h.focal, t);
            FillSpec::Gradient(g)
        }
        (FillSpec::Bitmap { src, matrix, repeat, smooth }, Some(FillSpec::Bitmap { matrix: m2, .. })) => {
            FillSpec::Bitmap { src, matrix: lerp_mat(&matrix, &m2, t), repeat, smooth }
        }
        (x, _) => x,
    })
}

/// Morph shape geometry at a ratio (0..=65535).
pub fn morph(m: &swf::DefineMorphShape, ratio: u16) -> Geom {
    let t = ratio as f64 / 65535.0;
    let fills: Vec<Option<FillSpec>> = m
        .start
        .fill_styles
        .iter()
        .zip(&m.end.fill_styles)
        .map(|(a, b)| lerp_fill(fill_spec(a), fill_spec(b), t))
        .collect();
    let lines: Vec<LineSpec> = m
        .start
        .line_styles
        .iter()
        .zip(&m.end.line_styles)
        .map(|(a, b)| {
            let (mut la, lb) = (line_spec(a), line_spec(b));
            la.width = lerp(la.width, lb.width, t);
            la.fill = lerp_fill(Some(la.fill.clone()), Some(lb.fill), t).unwrap_or(FillSpec::Solid(0));
            la
        })
        .collect();
    let se = events(&m.start.shape);
    let ee = events(&m.end.shape);
    // pair start events with end edges and moves, in order
    let mut out: Vec<Ev> = Vec::with_capacity(se.len());
    let mut j = 0;
    let (mut sx, mut sy) = (0.0, 0.0);
    let (mut ex, mut ey) = (0.0, 0.0);
    for e in &se {
        match e {
            Ev::Change { move_to, fill0, fill1, line, .. } => {
                let mut mv = None;
                if let Some(p) = move_to {
                    (sx, sy) = *p;
                    // the matching end move, if the end shape has one here
                    if let Some(Ev::Change { move_to: Some(q), .. }) = ee.get(j) {
                        (ex, ey) = *q;
                        j += 1;
                    }
                    mv = Some((lerp(sx, ex, t), lerp(sy, ey, t)));
                }
                out.push(Ev::Change { move_to: mv, fill0: *fill0, fill1: *fill1, line: *line, styles: None });
            }
            Ev::Edge { ctrl, to } => {
                // skip end style changes until its next edge
                while let Some(Ev::Change { move_to, .. }) = ee.get(j) {
                    if let Some(q) = move_to {
                        (ex, ey) = *q;
                    }
                    j += 1;
                }
                let (ec, eto) = match ee.get(j) {
                    Some(Ev::Edge { ctrl, to }) => (*ctrl, *to),
                    _ => (None, (ex, ey)),
                };
                j += 1;
                let sc = ctrl.unwrap_or(((sx + to.0) / 2.0, (sy + to.1) / 2.0));
                let ecc = ec.unwrap_or(((ex + eto.0) / 2.0, (ey + eto.1) / 2.0));
                let c = if ctrl.is_none() && ec.is_none() { None } else { Some((lerp(sc.0, ecc.0, t), lerp(sc.1, ecc.1, t))) };
                out.push(Ev::Edge { ctrl: c, to: (lerp(to.0, eto.0, t), lerp(to.1, eto.1, t)) });
                (sx, sy) = *to;
                (ex, ey) = eto;
            }
        }
    }
    Builder::new(fills, lines).run(&out, false)
}

// ------------------------------------------------------------------ caches

type Cache<K> = LazyLock<Mutex<FxHashMap<K, &'static Geom>>>;
static SHAPES: Cache<u16> = LazyLock::new(Default::default);
static MORPHS: Cache<(u16, u16)> = LazyLock::new(Default::default);
static GLYPHS: Cache<(u16, u32)> = LazyLock::new(Default::default);

/// Look up or build (once, kept for the whole run) a cached geometry.
fn cached<K: std::hash::Hash + Eq + Copy>(c: &Cache<K>, k: K, build: impl FnOnce() -> Option<Geom>) -> Option<&'static Geom> {
    if let Some(g) = c.lock().unwrap().get(&k).copied() {
        return Some(g);
    }
    let g: &'static Geom = Box::leak(Box::new(build()?));
    Some(*c.lock().unwrap().entry(k).or_insert(g))
}

/// Geometry of a library shape.
pub fn shape(id: u16) -> Option<&'static Geom> {
    cached(&SHAPES, id, || match lib().get(id) {
        Some(Char::Shape(s)) => Some(from_records(&s.styles, &s.shape)),
        _ => None,
    })
}

/// Geometry of a morph shape at a ratio.
pub fn morph_at(id: u16, ratio: u16) -> Option<&'static Geom> {
    {
        // morphs animate through many ratios; bound the cache (entries leak,
        // but a morph's ratios repeat, so this rarely triggers)
        let mut c = MORPHS.lock().unwrap();
        if c.len() > 65536 {
            c.clear();
        }
    }
    cached(&MORPHS, (id, ratio), || match lib().get(id) {
        Some(Char::Morph(m)) => Some(morph(m, ratio)),
        _ => None,
    })
}

/// Outline of glyph `index` of font `font`.
pub fn glyph_of(font: u16, index: u32) -> Option<&'static Geom> {
    cached(&GLYPHS, (font, index), || match lib().get(font) {
        Some(Char::Font(f)) => f.glyphs.get(index as usize).map(|g| glyph(&g.shape_records)),
        _ => None,
    })
}

// ------------------------------------------------------------------ Graphics

fn gfx_fill(f: &graphics::Fill) -> FillSpec {
    match f {
        graphics::Fill::Solid(c) => FillSpec::Solid(*c),
        graphics::Fill::Gradient { radial, stops, matrix, spread, linear_rgb, focal } => FillSpec::Gradient(Gradient {
            radial: *radial,
            stops: stops.clone(),
            matrix: *matrix,
            spread: *spread,
            linear_rgb: *linear_rgb,
            focal: *focal,
        }),
        graphics::Fill::Bitmap { data, matrix, repeat, smooth } => {
            FillSpec::Bitmap { src: BmpRef::Data(*data), matrix: *matrix, repeat: *repeat, smooth: *smooth }
        }
    }
}

fn gfx_line(s: &graphics::Stroke) -> LineSpec {
    let c = match s.caps {
        1 => CapK::None,
        2 => CapK::Square,
        _ => CapK::Round,
    };
    LineSpec {
        width: s.width,
        fill: s.fill.as_ref().map(gfx_fill).unwrap_or(FillSpec::Solid(s.color)),
        start_cap: c,
        end_cap: c,
        join: match s.joints {
            1 => JoinK::Bevel,
            2 => JoinK::Miter(s.miter),
            _ => JoinK::Round,
        },
        scale_x: s.scale_mode == 0 || s.scale_mode == 3,
        scale_y: s.scale_mode == 0 || s.scale_mode == 2,
    }
}

struct GLine {
    spec: LineSpec,
    paths: Vec<Vec<Seg>>,
}

/// Geometry of a Graphics drawing, in the order Flash draws it: each fill
/// is followed by the lines drawn while it was open.
pub fn from_commands(cmds: &[Cmd]) -> Geom {
    let mut out = Geom::default();
    let mut fill: Option<(FillSpec, Vec<Seg>)> = None;
    let mut line: Option<GLine> = None;
    let mut pending: Vec<GLine> = Vec::new();
    let mut cur = (0.0f64, 0.0f64);
    let mut start = (0.0f64, 0.0f64);

    fn push_line(out: &mut Geom, l: GLine) {
        let paths: Vec<Vec<Seg>> = l.paths.into_iter().filter(|p| !p.is_empty()).collect();
        if !paths.is_empty() {
            out.items.push(Item::Stroke { spec: l.spec, paths });
        }
    }
    fn add(fill: &mut Option<(FillSpec, Vec<Seg>)>, line: &mut Option<GLine>, s: Seg) {
        if let Some((_, e)) = fill {
            e.push(s);
        }
        if let Some(l) = line {
            if l.paths.is_empty() {
                l.paths.push(Vec::new());
            }
            l.paths.last_mut().unwrap().push(s);
        }
    }
    let close = |fill: &mut Option<(FillSpec, Vec<Seg>)>, line: &mut Option<GLine>, cur: &mut (f64, f64), start: (f64, f64)| {
        if fill.is_some() && *cur != start {
            add(fill, line, Seg::Line { x0: cur.0, y0: cur.1, x1: start.0, y1: start.1 });
            *cur = start;
        }
    };

    for c in cmds {
        match c {
            Cmd::Move(x, y) => {
                close(&mut fill, &mut line, &mut cur, start);
                cur = (*x, *y);
                start = cur;
                if let Some(l) = &mut line {
                    l.paths.push(Vec::new());
                }
            }
            Cmd::Line(x, y) => {
                add(&mut fill, &mut line, Seg::Line { x0: cur.0, y0: cur.1, x1: *x, y1: *y });
                cur = (*x, *y);
            }
            Cmd::Curve(cx, cy, x, y) => {
                add(&mut fill, &mut line, Seg::Quad { x0: cur.0, y0: cur.1, cx: *cx, cy: *cy, x1: *x, y1: *y });
                cur = (*x, *y);
            }
            Cmd::Cubic(a, b, c2, d, x, y) => {
                add(
                    &mut fill,
                    &mut line,
                    Seg::Cubic { x0: cur.0, y0: cur.1, c1x: *a, c1y: *b, c2x: *c2, c2y: *d, x1: *x, y1: *y },
                );
                cur = (*x, *y);
            }
            Cmd::BeginFill(_) | Cmd::EndFill => {
                close(&mut fill, &mut line, &mut cur, start);
                if let Some((spec, edges)) = fill.take() {
                    if !edges.is_empty() {
                        out.items.push(Item::Fill { spec, rule: Rule::EvenOdd, edges });
                    }
                }
                for l in pending.drain(..) {
                    push_line(&mut out, l);
                }
                if let Some(l) = line.take() {
                    let spec = l.spec.clone();
                    push_line(&mut out, l);
                    line = Some(GLine { spec, paths: vec![Vec::new()] });
                }
                if let Cmd::BeginFill(f) = c {
                    fill = Some((gfx_fill(f), Vec::new()));
                }
                start = cur;
            }
            Cmd::LineStyle(s) => {
                if let Some(l) = line.take() {
                    if fill.is_some() {
                        pending.push(l);
                    } else {
                        push_line(&mut out, l);
                    }
                }
                line = s.as_ref().map(|s| GLine { spec: gfx_line(s), paths: vec![Vec::new()] });
            }
        }
    }
    close(&mut fill, &mut line, &mut cur, start);
    if let Some((spec, edges)) = fill {
        if !edges.is_empty() {
            out.items.push(Item::Fill { spec, rule: Rule::EvenOdd, edges });
        }
    }
    for l in pending {
        push_line(&mut out, l);
    }
    if let Some(l) = line {
        push_line(&mut out, l);
    }
    out.finish()
}

// ------------------------------------------------------------------ hit testing

/// Points along a segment (start excluded), in local coordinates.
fn seg_points(s: &Seg, out: &mut Vec<(f64, f64)>) {
    const N: usize = 8;
    match *s {
        Seg::Line { x1, y1, .. } => out.push((x1, y1)),
        Seg::Quad { x0, y0, cx, cy, x1, y1 } => {
            for i in 1..=N {
                let t = i as f64 / N as f64;
                let u = 1.0 - t;
                out.push((u * u * x0 + 2.0 * u * t * cx + t * t * x1, u * u * y0 + 2.0 * u * t * cy + t * t * y1));
            }
        }
        Seg::Cubic { x0, y0, c1x, c1y, c2x, c2y, x1, y1 } => {
            for i in 1..=N {
                let t = i as f64 / N as f64;
                let u = 1.0 - t;
                let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
                out.push((a * x0 + b * c1x + c * c2x + d * x1, a * y0 + b * c1y + c * c2y + d * y1));
            }
        }
    }
}

fn dist_to_segment(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let l2 = dx * dx + dy * dy;
    let t = if l2 == 0.0 { 0.0 } else { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / l2).clamp(0.0, 1.0) };
    libm::hypot(p.0 - (a.0 + t * dx), p.1 - (a.1 + t * dy))
}

/// Whether a local point is inside the geometry's fills or on its strokes.
pub fn hit(g: &Geom, x: f64, y: f64) -> bool {
    let b = &g.bounds;
    let pad = g.fixed_pad + 1.0;
    if b.is_empty_bounds() || x < b.x0 - pad || x > b.x1 + pad || y < b.y0 - pad || y > b.y1 + pad {
        return false;
    }
    let mut pts = Vec::new();
    for it in &g.items {
        match it {
            Item::Fill { rule, edges, .. } => {
                let mut wind = 0i32;
                for e in edges {
                    pts.clear();
                    pts.push(e.start());
                    seg_points(e, &mut pts);
                    for w in pts.windows(2) {
                        let ((x0, y0), (x1, y1)) = (w[0], w[1]);
                        if (y0 <= y) != (y1 <= y) {
                            let xc = x0 + (y - y0) * (x1 - x0) / (y1 - y0);
                            if xc > x {
                                wind += if y1 > y0 { 1 } else { -1 };
                            }
                        }
                    }
                }
                let inside = match rule {
                    Rule::EvenOdd => wind & 1 != 0,
                    Rule::NonZero => wind != 0,
                };
                if inside {
                    return true;
                }
            }
            Item::Stroke { spec, paths } => {
                let half = (spec.width / 2.0).max(0.5);
                for p in paths {
                    let Some(f) = p.first() else { continue };
                    pts.clear();
                    pts.push(f.start());
                    for s in p {
                        seg_points(s, &mut pts);
                    }
                    if pts.windows(2).any(|w| dist_to_segment((x, y), w[0], w[1]) <= half) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flash::graphics::{Cmd, Fill};

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Vec<Cmd> {
        vec![Cmd::Move(x, y), Cmd::Line(x + w, y), Cmd::Line(x + w, y + h), Cmd::Line(x, y + h), Cmd::Line(x, y)]
    }

    #[test]
    fn graphics_fill_hit_and_hole() {
        let mut cmds = vec![Cmd::BeginFill(Fill::Solid(0xFF00_0000))];
        cmds.extend(rect(0.0, 0.0, 10.0, 10.0));
        cmds.extend(rect(3.0, 3.0, 4.0, 4.0));
        cmds.push(Cmd::EndFill);
        let g = from_commands(&cmds);
        assert!(hit(&g, 1.0, 1.0));
        assert!(!hit(&g, 5.0, 5.0), "even-odd hole");
        assert!(!hit(&g, 11.0, 5.0));
        assert_eq!((g.bounds.x0, g.bounds.x1), (0.0, 10.0));
    }

    #[test]
    fn unclosed_fill_is_closed() {
        let cmds = vec![Cmd::BeginFill(Fill::Solid(0xFF00_0000)), Cmd::Line(10.0, 0.0), Cmd::Line(10.0, 10.0), Cmd::EndFill];
        let g = from_commands(&cmds);
        assert!(hit(&g, 8.0, 2.0));
        assert!(!hit(&g, 2.0, 8.0));
    }
}
