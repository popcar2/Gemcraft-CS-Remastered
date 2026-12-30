//! The GPU renderer. The game thread describes each game frame as a
//! `Scene` (build.rs): the display list as a tree of nodes holding each
//! object's transform before and after the frame, its own drawing as a
//! texture (vector shapes and text become flattened outlines that the GPU
//! fills, with multisampling, into a texture kept while they do not
//! change), bitmaps as textures, and
//! the bitmaps the game builds from sprites each frame (monsters) as the
//! list of sprites with where each was a frame earlier. The window's
//! thread draws the newest scene with OpenGL at every refresh (gl.rs), each
//! transform and sprite blended to the moment the refresh will be shown;
//! layers, filters, masks and blend modes all run on the GPU.
//!
//! GCCS_GPU_RENDER=0 keeps the software renderer for the window.

pub mod build;
pub mod gl;
mod glextra;
pub use glextra::symbol;

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed};

use crate::flash::geom::{CxForm, Mat, Rect};
use super::filters::Filter;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static MAX_TEX: AtomicI32 = AtomicI32::new(8192);

/// The window draws with the GPU renderer (bitmaps then keep sprite logs).
pub fn active() -> bool {
    ACTIVE.load(Relaxed)
}

pub fn set_active(on: bool, max_texture: i32) {
    MAX_TEX.store(max_texture.max(1024), Relaxed);
    ACTIVE.store(on, Relaxed);
}

/// The largest texture side the GPU takes.
pub fn max_texture() -> i32 {
    MAX_TEX.load(Relaxed)
}

/// GCCS_GPU_RENDER=0 turns the GPU renderer off.
pub fn wanted() -> bool {
    std::env::var("GCCS_GPU_RENDER").map_or(true, |v| v != "0")
}

pub type TexId = u64;

/// Texture changes, in order.
pub enum TexOp {
    /// create or replace: premultiplied 0xAARRGGBB pixels
    Upload { id: TexId, w: u32, h: u32, px: Vec<u32> },
    /// new pixels for parts (x, y, w, h) of a texture sent earlier
    Patch { id: TexId, parts: Vec<(u32, u32, u32, u32, Vec<u32>)> },
    Free(TexId),
    /// create texture `id` (`w` x `h`, covering device pixels from `origin`)
    /// by filling `paths` on the GPU
    Vector { id: TexId, origin: (i32, i32), w: u32, h: u32, paths: Vec<GPath> },
}

/// A path to fill (device pixels), with its paint.
pub struct GPath {
    pub lines: Vec<crate::render::raster::Line>,
    pub rule: crate::render::raster::Rule,
    pub paint: GPaint,
    pub clip: crate::render::raster::IRect,
}

pub enum GPaint {
    /// premultiplied 0xAARRGGBB
    Solid(u32),
    /// `inv`: device to gradient space; `lut`: premultiplied colors
    Gradient { lut: Box<[u32; 256]>, inv: Mat, radial: bool, focal: f64, spread: u8 },
    /// `inv`: device to texels of texture `tex` (`tw` x `th`)
    /// `lanczos`: sampled with the Lanczos filter (render::lanczos);
    /// `shrink`: averaged over what each pixel covers (render::shrink)
    Bitmap { tex: TexId, tw: u32, th: u32, inv: Mat, repeat: bool, smooth: bool, lanczos: bool, shrink: bool },
}

/// One game frame, ready to draw at any moment between it and the one before.
pub struct Scene {
    /// when the game frame was due (seconds, date::now) and the time between frames
    pub at: f64,
    pub step: f64,
    /// stage size (logical) and background (0xFFRRGGBB)
    pub stage: (f64, f64),
    pub bg: u32,
    pub tex: Vec<TexOp>,
    pub root: Node,
    /// anything in it moves between the two game frames
    pub moving: bool,
    /// bumped per scene
    pub serial: u64,
}

/// A transform before (p*) and after the game frame; None: not blended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tf {
    pub m: Mat,
    pub pm: Option<Mat>,
    pub cx: CxForm,
    pub pcx: Option<CxForm>,
    pub scroll: Option<(f64, f64, f64, f64)>,
    pub pscroll: Option<(f64, f64, f64, f64)>,
}

impl Tf {
    pub fn fixed(m: Mat) -> Tf {
        Tf { m, pm: None, cx: CxForm::IDENTITY, pcx: None, scroll: None, pscroll: None }
    }

    pub fn moving(&self) -> bool {
        self.pm.is_some_and(|p| p != self.m) || self.pcx.is_some_and(|p| p != self.cx) || (self.pscroll.is_some() && self.pscroll != self.scroll)
    }

    pub fn matrix(&self, t: f64) -> Mat {
        match self.pm {
            Some(p) if t < 1.0 => super::interp::blend_matrix(&p, &self.m, t).0,
            _ => self.m,
        }
    }

    pub fn cxform(&self, t: f64) -> CxForm {
        match self.pcx {
            Some(p) if t < 1.0 && p != self.cx => super::interp::blend_cxform(&p, &self.cx, t),
            _ => self.cx,
        }
    }

    pub fn scroll_rect(&self, t: f64) -> Option<(f64, f64, f64, f64)> {
        if t < 1.0 && self.pscroll.is_some() {
            super::interp::blend_scroll(self.pscroll, self.scroll, t).0
        } else {
            self.scroll
        }
    }
}

pub struct Node {
    /// the object's own transform (for the stage: stage to output)
    pub tf: Tf,
    pub layer: Option<Box<Layer>>,
    pub items: Vec<Item>,
    /// fingerprint of everything drawn inside (not of `tf`)
    pub hash: u64,
    /// something inside moves between the game frames
    pub moving: bool,
}

/// An object drawn into a layer of its own.
pub struct Layer {
    pub filters: Vec<Filter>,
    pub blend: u8,
    /// a mask object (placed from the stage: its tf is its full transform
    /// in stage units)
    pub mask: Option<Box<Node>>,
    /// device bounds of everything drawn in it, as built, and the
    /// object's device matrix then (bounds move with the object)
    pub reach: Rect,
    pub full: Mat,
}

pub enum Item {
    /// an object's own drawing, rasterized at device rectangle `rect`
    /// (x, y, w, h) with device matrix inverse `inv`
    Leaf { tex: TexId, rect: (i32, i32, i32, i32), inv: Mat },
    /// a bitmap: texture `tw` x `th` texels, `k` texels per logical pixel
    /// `lanczos`: sampled with the Lanczos filter where shown enlarged
    /// `shrink`: averaged where shown smaller; `snap`: its corner is kept
    /// on whole pixels (PixelSnapping.ALWAYS)
    Bitmap { tex: TexId, tw: u32, th: u32, k: (f64, f64), smooth: bool, lanczos: bool, shrink: bool, snap: bool },
    /// a bitmap made of sprites (BitmapData sprite log)
    Sprites(Box<Sprites>),
    /// a solid premultiplied color over a local rectangle
    Solid { color: u32, rect: Rect },
    Child(Node),
    /// a timeline mask (tf relative to the parent) over the items after it;
    /// `bounds`: the mask's local bounds
    Clipped { mask: Box<Node>, bounds: Rect, items: Vec<Node> },
}

pub struct Sprites {
    /// the drawing's identity (BitmapData sprite log epoch)
    pub epoch: u64,
    /// logical size, texels per logical pixel of the image drawn, the
    /// color it starts from (premultiplied)
    pub w: u32,
    pub h: u32,
    pub k: (f64, f64),
    pub fill: u32,
    pub smooth: bool,
    pub ops: SpriteOps,
}

/// A drawing's sprite ops, which may still be being made on the sprite
/// thread (reading them waits for it).
pub struct SpriteOps {
    /// how many there are
    pub n: usize,
    /// made on the sprite thread
    pub away: bool,
    pub v: std::sync::Arc<std::sync::OnceLock<Vec<SpriteOp>>>,
}

impl SpriteOps {
    pub fn len(&self) -> usize {
        self.n
    }
}

impl std::ops::Deref for SpriteOps {
    type Target = Vec<SpriteOp>;
    fn deref(&self) -> &Vec<SpriteOp> {
        self.v.wait()
    }
}

#[derive(Clone, Copy)]
pub struct SrcTex {
    pub tex: TexId,
    pub tw: u32,
    pub th: u32,
    pub k: (f64, f64),
}

#[derive(Clone, Copy)]
pub enum SpriteOp {
    /// the source's logical (sx, sy, w, h) placed at `dst`, a frame
    /// earlier at `pdst`
    /// (`turn`: a pre-turned frame, turned further about its pivot)
    Copy { src: SrcTex, sx: i32, sy: i32, w: i32, h: i32, dst: (f64, f64), pdst: (f64, f64), blend: bool, alpha: Option<(SrcTex, i32, i32)>, turn: Option<SpriteTurn> },
    Fill { x0: i32, y0: i32, x1: i32, y1: i32, c: u32 },
}

/// A sprite turned by `angle` (radians, Flash's sense) about `pivot`
/// (relative to its corner), `pangle` a frame earlier.
#[derive(Clone, Copy, PartialEq)]
pub struct SpriteTurn {
    pub pivot: (f64, f64),
    pub angle: f64,
    pub pangle: f64,
}

impl SpriteOp {
    pub fn moving(&self) -> bool {
        matches!(self, SpriteOp::Copy { dst, pdst, turn, .. } if dst != pdst || turn.is_some_and(|t| t.angle != t.pangle))
    }
}
/// A fingerprint of what a scene draws and where, the same from run to run
/// (textures are numbered as they come up). GCCS_SCENE_LOG compares builds.
pub fn scene_print(s: &Scene) -> (u64, usize) {
    struct P {
        h: u64,
        sprites: usize,
        tex: rustc_hash::FxHashMap<TexId, u64>,
    }
    impl P {
        fn u(&mut self, v: u64) {
            self.h = (self.h.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        fn f(&mut self, v: f64) {
            self.u(v.to_bits());
        }
        fn t(&mut self, t: TexId) {
            let n = self.tex.len() as u64;
            let n = *self.tex.entry(t).or_insert(n);
            self.u(n);
        }
        fn node(&mut self, n: &Node) {
            let m = n.tf.m;
            for v in [m.a, m.b, m.c, m.d, m.tx, m.ty] {
                self.f(v);
            }
            self.u(n.items.len() as u64);
            for i in &n.items {
                match i {
                    Item::Leaf { tex, rect, .. } => {
                        self.t(*tex);
                        self.u((rect.0 as u32 as u64) << 32 | rect.1 as u32 as u64);
                    }
                    Item::Bitmap { tex, .. } => self.t(*tex),
                    Item::Solid { color, .. } => self.u(*color as u64),
                    Item::Child(c) => self.node(c),
                    Item::Clipped { mask, items, .. } => {
                        self.node(mask);
                        items.iter().for_each(|c| self.node(c));
                    }
                    Item::Sprites(sp) => {
                        self.sprites += sp.ops.len();
                        for op in sp.ops.iter() {
                            match op {
                                SpriteOp::Copy { src, sx, sy, w, h, dst, pdst, blend, alpha, turn } => {
                                    self.t(src.tex);
                                    for v in [*sx, *sy, *w, *h, *blend as i32] {
                                        self.u(v as u32 as u64);
                                    }
                                    for v in [dst.0, dst.1, pdst.0, pdst.1] {
                                        self.f(v);
                                    }
                                    if let Some((a, ax, ay)) = alpha {
                                        self.t(a.tex);
                                        self.u((*ax as u32 as u64) << 32 | *ay as u32 as u64);
                                    }
                                    if let Some(t) = turn {
                                        for v in [t.pivot.0, t.pivot.1, t.angle, t.pangle] {
                                            self.f(v);
                                        }
                                    }
                                }
                                SpriteOp::Fill { x0, y0, x1, y1, c } => {
                                    for v in [*x0, *y0, *x1, *y1, *c as i32] {
                                        self.u(v as u32 as u64);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let mut p = P { h: 0, sprites: 0, tex: Default::default() };
    p.node(&s.root);
    (p.h, p.sprites)
}

