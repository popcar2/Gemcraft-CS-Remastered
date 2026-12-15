//! flash.display.Graphics: records drawing commands for the rasterizer and
//! keeps their bounds.

use super::geom::{self, Mat, Rect};
use super::*;
use crate::gc::Marker;
use crate::native_any;

#[derive(Clone)]
pub enum Fill {
    Solid(u32),
    /// type (0 linear, 1 radial), colors ARGB, ratios, matrix, spread, interpolation, focal point
    Gradient { radial: bool, stops: Vec<(u8, u32)>, matrix: Mat, spread: u8, linear_rgb: bool, focal: f64 },
    Bitmap { data: Val, matrix: Mat, repeat: bool, smooth: bool },
}

#[derive(Clone)]
pub struct Stroke {
    pub width: f64,
    pub color: u32,
    pub pixel_hinting: bool,
    pub scale_mode: u8,
    pub caps: u8,
    pub joints: u8,
    pub miter: f64,
    pub fill: Option<Fill>,
}

#[derive(Clone)]
pub enum Cmd {
    Move(f64, f64),
    Line(f64, f64),
    Curve(f64, f64, f64, f64),
    Cubic(f64, f64, f64, f64, f64, f64),
    BeginFill(Fill),
    EndFill,
    LineStyle(Option<Stroke>),
}

pub struct GraphicsData {
    pub owner: Val,
    pub cmds: Vec<Cmd>,
    pub bounds: Rect,
    pub pen: (f64, f64),
    stroke_half: f64,
    pub version: u64,
    /// geometry built for the renderer, and the version it was built from
    pub geom: Option<(u64, std::sync::Arc<crate::render::shape::Geom>)>,
}

impl NativeData for GraphicsData {
    fn trace(&self, m: &mut Marker) {
        m.val(self.owner);
        for c in &self.cmds {
            let f = match c {
                Cmd::BeginFill(f) => Some(f),
                Cmd::LineStyle(Some(s)) => s.fill.as_ref(),
                _ => None,
            };
            if let Some(Fill::Bitmap { data, .. }) = f {
                m.val(*data);
            }
        }
    }
    native_any!();
}

impl GraphicsData {
    fn push(&mut self, c: Cmd) {
        match &c {
            Cmd::Move(x, y) => self.pen = (*x, *y),
            Cmd::Line(x, y) => {
                self.grow(self.pen.0, self.pen.1);
                self.grow(*x, *y);
                self.pen = (*x, *y);
            }
            Cmd::Curve(cx, cy, x, y) => {
                self.grow(self.pen.0, self.pen.1);
                self.grow(*cx, *cy);
                self.grow(*x, *y);
                self.pen = (*x, *y);
            }
            Cmd::Cubic(a, b, c2, d, x, y) => {
                self.grow(self.pen.0, self.pen.1);
                self.grow(*a, *b);
                self.grow(*c2, *d);
                self.grow(*x, *y);
                self.pen = (*x, *y);
            }
            Cmd::LineStyle(s) => self.stroke_half = s.as_ref().map(|s| s.width.max(1.0) / 2.0).unwrap_or(0.0),
            _ => {}
        }
        self.cmds.push(c);
        self.version = crate::render::next_version();
    }

    fn grow(&mut self, x: f64, y: f64) {
        let h = self.stroke_half;
        self.bounds.include(x - h, y - h);
        self.bounds.include(x + h, y + h);
    }
}

fn gd(t: Val) -> RF<&'static mut GraphicsData> {
    let o = this_obj(t)?;
    let g = o
        .native_mut::<GraphicsData>()
        .ok_or_else(|| throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not a Graphics."))?;
    Ok(unsafe { &mut *(g as *mut GraphicsData) })
}

pub fn new_graphics(owner: Val) -> Val {
    let g = GraphicsData { owner, cmds: Vec::new(), bounds: Rect::EMPTY, pen: (0.0, 0.0), stroke_half: 0.0, version: crate::render::next_version(), geom: None };
    Val::obj(vm().alloc(cls().graphics, ObjKind::Native(Box::new(g))))
}

pub fn bounds(g: Val) -> Rect {
    g.as_obj().and_then(|o| o.native::<GraphicsData>()).map(|g| g.bounds).unwrap_or(Rect::EMPTY)
}

fn argb(color: u32, alpha: f64) -> u32 {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    (a << 24) | (color & 0xFF_FFFF)
}

fn num_list(v: Val) -> RF<Vec<f64>> {
    let items: Vec<Val> = match v.as_obj().map(|o| &o.kind) {
        Some(ObjKind::Array(x)) => x.clone(),
        Some(ObjKind::Vector(x)) => x.items.clone(),
        _ => Vec::new(),
    };
    items.into_iter().map(conv::to_number).collect()
}

fn gradient(a: &[Val], base: usize) -> RF<Fill> {
    let radial = arg_string(a, base)? == "radial";
    let colors = num_list(arg(a, base + 1))?;
    let alphas = num_list(arg(a, base + 2))?;
    let ratios = num_list(arg(a, base + 3))?;
    let matrix = geom::matrix_of(arg(a, base + 4))?.unwrap_or(Mat { a: 100.0 / 1638.4, b: 0.0, c: 0.0, d: 100.0 / 1638.4, tx: 50.0, ty: 50.0 });
    let spread = match arg_string(a, base + 5).unwrap_or_default().as_str() {
        "reflect" => 1,
        "repeat" => 2,
        _ => 0,
    };
    let linear_rgb = arg_string(a, base + 6).unwrap_or_default() == "linearRGB";
    let focal = arg_num(a, base + 7, 0.0)?;
    let n = colors.len().min(alphas.len()).min(ratios.len()).min(15);
    let stops = (0..n).map(|i| (ratios[i].clamp(0.0, 255.0) as u8, argb(colors[i] as i64 as u32, alphas[i]))).collect();
    Ok(Fill::Gradient { radial, stops, matrix, spread, linear_rgb, focal })
}

fn cmd(t: Val, c: Cmd) -> R {
    gd(t)?.push(c);
    Ok(Val::UNDEF)
}

fn ellipse(g: &mut GraphicsData, x: f64, y: f64, w: f64, h: f64) {
    // eight quadratic segments, as Flash draws circles
    let (rx, ry) = (w / 2.0, h / 2.0);
    let (cx, cy) = (x + rx, y + ry);
    g.push(Cmd::Move(cx + rx, cy));
    for i in 0..8 {
        let a0 = i as f64 * std::f64::consts::FRAC_PI_4;
        let a1 = a0 + std::f64::consts::FRAC_PI_4;
        let am = (a0 + a1) / 2.0;
        let r = 1.0 / libm::cos(std::f64::consts::PI / 8.0);
        g.push(Cmd::Curve(
            cx + rx * r * libm::cos(am),
            cy + ry * r * libm::sin(am),
            cx + rx * libm::cos(a1),
            cy + ry * libm::sin(a1),
        ));
    }
}

fn round_rect(g: &mut GraphicsData, x: f64, y: f64, w: f64, h: f64, ew: f64, eh: f64) {
    let rx = (ew / 2.0).min(w / 2.0).max(0.0);
    let ry = (eh / 2.0).min(h / 2.0).max(0.0);
    if rx == 0.0 || ry == 0.0 {
        g.push(Cmd::Move(x, y));
        g.push(Cmd::Line(x + w, y));
        g.push(Cmd::Line(x + w, y + h));
        g.push(Cmd::Line(x, y + h));
        g.push(Cmd::Line(x, y));
        return;
    }
    g.push(Cmd::Move(x + rx, y));
    g.push(Cmd::Line(x + w - rx, y));
    g.push(Cmd::Curve(x + w, y, x + w, y + ry));
    g.push(Cmd::Line(x + w, y + h - ry));
    g.push(Cmd::Curve(x + w, y + h, x + w - rx, y + h));
    g.push(Cmd::Line(x + rx, y + h));
    g.push(Cmd::Curve(x, y + h, x, y + h - ry));
    g.push(Cmd::Line(x, y + ry));
    g.push(Cmd::Curve(x, y, x + rx, y));
}

pub fn install(c: &mut Classes) {
    let g = define_class("flash.display", "Graphics", vm().core.object);
    c.graphics = g;
    method(g, "clear", |t, _| {
        let g = gd(t)?;
        g.cmds.clear();
        g.bounds = Rect::EMPTY;
        g.pen = (0.0, 0.0);
        g.stroke_half = 0.0;
        g.version = crate::render::next_version();
        Ok(Val::UNDEF)
    });
    method(g, "beginFill", |t, a| {
        let color = conv::to_uint32(arg(a, 0))?;
        let alpha = arg_num(a, 1, 1.0)?;
        cmd(t, Cmd::BeginFill(Fill::Solid(argb(color, alpha))))
    });
    method(g, "beginGradientFill", |t, a| {
        let f = gradient(a, 0)?;
        cmd(t, Cmd::BeginFill(f))
    });
    method(g, "beginBitmapFill", |t, a| {
        let data = arg(a, 0);
        if data.is_nullish() {
            return Err(null_arg("bitmap"));
        }
        let matrix = geom::matrix_of(arg(a, 1))?.unwrap_or(Mat::IDENTITY);
        let repeat = arg_bool(a, 2, true);
        let smooth = arg_bool(a, 3, false);
        cmd(t, Cmd::BeginFill(Fill::Bitmap { data, matrix, repeat, smooth }))
    });
    method(g, "endFill", |t, _| cmd(t, Cmd::EndFill));
    method(g, "lineStyle", |t, a| {
        let w = arg_num(a, 0, f64::NAN)?;
        if w.is_nan() || arg(a, 0).is_undef() {
            return cmd(t, Cmd::LineStyle(None));
        }
        let color = conv::to_uint32(arg(a, 1))?;
        let alpha = arg_num(a, 2, 1.0)?;
        let scale_mode = match arg_string(a, 4).unwrap_or_default().as_str() {
            "none" => 1,
            "vertical" => 2,
            "horizontal" => 3,
            _ => 0,
        };
        let caps = match arg_string(a, 5).unwrap_or_default().as_str() {
            "none" => 1,
            "square" => 2,
            _ => 0,
        };
        let joints = match arg_string(a, 6).unwrap_or_default().as_str() {
            "bevel" => 1,
            "miter" => 2,
            _ => 0,
        };
        let s = Stroke {
            width: w.clamp(0.0, 255.0),
            color: argb(color, alpha),
            pixel_hinting: arg_bool(a, 3, false),
            scale_mode,
            caps,
            joints,
            miter: arg_num(a, 7, 3.0)?,
            fill: None,
        };
        cmd(t, Cmd::LineStyle(Some(s)))
    });
    method(g, "lineGradientStyle", |t, a| {
        let f = gradient(a, 0)?;
        let g = gd(t)?;
        let last = g.cmds.iter().rev().find_map(|c| match c {
            Cmd::LineStyle(s) => Some(s.clone()),
            _ => None,
        });
        if let Some(Some(mut s)) = last {
            s.fill = Some(f);
            g.push(Cmd::LineStyle(Some(s)));
        }
        Ok(Val::UNDEF)
    });
    method(g, "lineBitmapStyle", |t, a| {
        let data = arg(a, 0);
        let matrix = geom::matrix_of(arg(a, 1))?.unwrap_or(Mat::IDENTITY);
        let f = Fill::Bitmap { data, matrix, repeat: arg_bool(a, 2, true), smooth: arg_bool(a, 3, false) };
        let g = gd(t)?;
        let last = g.cmds.iter().rev().find_map(|c| match c {
            Cmd::LineStyle(s) => Some(s.clone()),
            _ => None,
        });
        if let Some(Some(mut s)) = last {
            s.fill = Some(f);
            g.push(Cmd::LineStyle(Some(s)));
        }
        Ok(Val::UNDEF)
    });
    method(g, "moveTo", |t, a| cmd(t, Cmd::Move(arg_num(a, 0, 0.0)?, arg_num(a, 1, 0.0)?)));
    method(g, "lineTo", |t, a| cmd(t, Cmd::Line(arg_num(a, 0, 0.0)?, arg_num(a, 1, 0.0)?)));
    method(g, "curveTo", |t, a| {
        let v: Vec<f64> = (0..4).map(|i| arg_num(a, i, 0.0)).collect::<RF<_>>()?;
        cmd(t, Cmd::Curve(v[0], v[1], v[2], v[3]))
    });
    method(g, "cubicCurveTo", |t, a| {
        let v: Vec<f64> = (0..6).map(|i| arg_num(a, i, 0.0)).collect::<RF<_>>()?;
        cmd(t, Cmd::Cubic(v[0], v[1], v[2], v[3], v[4], v[5]))
    });
    method(g, "drawRect", |t, a| {
        let v: Vec<f64> = (0..4).map(|i| arg_num(a, i, 0.0)).collect::<RF<_>>()?;
        let g = gd(t)?;
        let (x, y, w, h) = (v[0], v[1], v[2], v[3]);
        g.push(Cmd::Move(x, y));
        g.push(Cmd::Line(x + w, y));
        g.push(Cmd::Line(x + w, y + h));
        g.push(Cmd::Line(x, y + h));
        g.push(Cmd::Line(x, y));
        Ok(Val::UNDEF)
    });
    method(g, "drawRoundRect", |t, a| {
        let v: Vec<f64> = (0..5).map(|i| arg_num(a, i, 0.0)).collect::<RF<_>>()?;
        let eh = if a.len() > 5 && !arg(a, 5).is_nullish() { arg_num(a, 5, v[4])? } else { v[4] };
        let eh = if eh.is_nan() { v[4] } else { eh };
        round_rect(gd(t)?, v[0], v[1], v[2], v[3], v[4], eh);
        Ok(Val::UNDEF)
    });
    method(g, "drawCircle", |t, a| {
        let (x, y, r) = (arg_num(a, 0, 0.0)?, arg_num(a, 1, 0.0)?, arg_num(a, 2, 0.0)?);
        ellipse(gd(t)?, x - r, y - r, r * 2.0, r * 2.0);
        Ok(Val::UNDEF)
    });
    method(g, "drawEllipse", |t, a| {
        let v: Vec<f64> = (0..4).map(|i| arg_num(a, i, 0.0)).collect::<RF<_>>()?;
        ellipse(gd(t)?, v[0], v[1], v[2], v[3]);
        Ok(Val::UNDEF)
    });
    method(g, "drawTriangles", |_, _| {
        not_implemented("Graphics.drawTriangles");
        Ok(Val::UNDEF)
    });
    method(g, "drawPath", |_, _| {
        not_implemented("Graphics.drawPath");
        Ok(Val::UNDEF)
    });
    method(g, "copyFrom", |t, a| {
        let src = gd(arg(a, 0))?;
        let (cmds, b, pen, sh) = (src.cmds.clone(), src.bounds, src.pen, src.stroke_half);
        let g = gd(t)?;
        g.cmds = cmds;
        g.bounds = b;
        g.pen = pen;
        g.stroke_half = sh;
        g.version = crate::render::next_version();
        Ok(Val::UNDEF)
    });
}
