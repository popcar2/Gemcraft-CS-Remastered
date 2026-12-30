//! Drawing scenes with OpenGL 3.3 (on the window's thread).
//!
//! Every surface is a texture in device pixels with rows top to bottom
//! (texel row y is device row y), so uploaded bitmaps and drawn layers
//! read the same way; only the final copy to the window flips.

use rustc_hash::FxHashMap as HashMap;

use miniquad::gl::*;

use super::{GPaint, GPath, Item, Layer, Node, Scene, SpriteOp, Sprites, TexId, TexOp};
use crate::flash::geom::{CxForm, Mat, Rect};
use crate::render::filters::Filter;
use crate::render::paint::B_LAYER;
use crate::render::raster::IRect;

const GL_BGRA: u32 = 0x80E1;
const GL_UNSIGNED_INT_8_8_8_8_REV_: u32 = 0x8367;
const GL_DEPTH24_STENCIL8_: u32 = 0x88F0;
const GL_DEPTH_STENCIL_ATTACHMENT_: u32 = 0x821A;
const GL_MAX_SAMPLES_: u32 = 0x8D57;

/// Vector drawings are filled in tiles of this many pixels square.
const VEC_TILE: i32 = 1024;

/// GLSL: the Lanczos filter (as render::lanczos) over `at(ivec2)`, at
/// texel position `q` (texel centers at .5); premultiplied, clamped.
macro_rules! lanczos_glsl {
    () => {
        r#"
float lz(float x) {
    x = abs(x);
    if (x < 1e-4) return 1.0;
    if (x >= 3.0) return 0.0;
    float p = 3.14159265 * x;
    return 3.0 * sin(p) * sin(p / 3.0) / (p * p);
}
vec4 lanczos(vec2 q) {
    vec2 c = q - 0.5;
    vec2 fl = floor(c);
    vec2 f = c - fl;
    ivec2 b = ivec2(fl) - 2;
    float wx[6];
    float wy[6];
    float sx = 0.0;
    float sy = 0.0;
    for (int t = 0; t < 6; t++) {
        wx[t] = lz(f.x + 2.0 - float(t));
        wy[t] = lz(f.y + 2.0 - float(t));
        sx += wx[t];
        sy += wy[t];
    }
    vec4 s = vec4(0.0);
    for (int y = 0; y < 6; y++) {
        vec4 r = vec4(0.0);
        for (int x = 0; x < 6; x++) r += wx[x] * at(b + ivec2(x, y));
        s += wy[y] * r;
    }
    s /= sx * sy;
    float a = clamp(s.a, 0.0, 1.0);
    return vec4(clamp(s.rgb, 0.0, a), a);
}
"#
    };
}

/// GLSL: the mean of `at(ivec2)` over a rectangle `f` texels in size
/// around texel position `q`, each texel by how much of it is inside
/// (as render::shrink).
macro_rules! shrink_glsl {
    () => {
        r#"
vec4 shrink(vec2 q, vec2 f) {
    f = clamp(f, 1.0, 12.0);
    vec2 a = q - 0.5 * f;
    vec2 b = a + f;
    ivec2 i = ivec2(floor(a));
    ivec2 j = ivec2(ceil(b));
    vec4 s = vec4(0.0);
    for (int y = i.y; y < j.y; y++) {
        vec4 r = vec4(0.0);
        for (int x = i.x; x < j.x; x++) {
            r += (min(b.x, float(x) + 1.0) - max(a.x, float(x))) * at(ivec2(x, y));
        }
        s += (min(b.y, float(y) + 1.0) - max(a.y, float(y))) * r;
    }
    return s / (f.x * f.y);
}
"#
    };
}

// vector paths: positions in device pixels only
const VS_VEC: &str = r#"#version 330
layout(location = 0) in vec2 pos;
uniform vec4 view;
void main() {
    gl_Position = vec4((pos - view.xy) / view.zw * 2.0 - 1.0, 0.0, 1.0);
}
"#;

// the stencil pass writes no color
const FS_NONE: &str = r#"#version 330
out vec4 o;
void main() { o = vec4(0.0); }
"#;

// the cover pass: a path's paint at each pixel center (as render::paint)
const FS_VEC: &str = concat!(r#"#version 330
uniform vec4 view;
uniform int kind;
uniform vec4 color;
uniform vec3 ix;
uniform vec3 iy;
uniform int radial;
uniform float focal;
uniform int spread;
uniform sampler2D lut;
uniform int lut_row;
uniform sampler2D bmp;
uniform ivec2 bsize;
uniform int repeat;
uniform int smooth_;
out vec4 o;
ivec2 wrap(ivec2 p) {
    if (repeat == 1) return ivec2(mod(vec2(p), vec2(bsize)));
    return clamp(p, ivec2(0), bsize - 1);
}
vec4 at(ivec2 p) { return texelFetch(bmp, wrap(p), 0); }
"#, lanczos_glsl!(), shrink_glsl!(), r#"
float grad_t(vec2 g) {
    if (radial == 0) return (g.x + 819.2) / 1638.4;
    vec2 q = g / 819.2;
    if (focal == 0.0) return length(q);
    float f = clamp(focal, -0.98, 0.98);
    vec2 d = vec2(q.x - f, q.y);
    float a = dot(d, d);
    if (a < 1e-12) return 0.0;
    float b = 2.0 * f * d.x;
    float c = f * f - 1.0;
    float s = (-b + sqrt(max(b * b - 4.0 * a * c, 0.0))) / (2.0 * a);
    return s <= 0.0 ? 1.0 : 1.0 / s;
}
void main() {
    vec2 p = gl_FragCoord.xy + view.xy;
    if (kind == 0) { o = color; return; }
    vec2 q = vec2(dot(ix, vec3(p, 1.0)), dot(iy, vec3(p, 1.0)));
    if (kind == 1) {
        float t = grad_t(q);
        if (spread == 1) { float m = mod(t, 2.0); t = m > 1.0 ? 2.0 - m : m; }
        else if (spread == 2) t = fract(t);
        else t = clamp(t, 0.0, 1.0);
        o = texelFetch(lut, ivec2(min(int(t * 255.0 + 0.5), 255), lut_row), 0);
        return;
    }
    if (smooth_ == 0) { o = at(ivec2(floor(q))); return; }
    if (smooth_ == 2) { o = lanczos(q); return; }
    if (smooth_ == 3) { o = shrink(q, vec2(abs(ix.x) + abs(ix.y), abs(iy.x) + abs(iy.y))); return; }
    vec2 b = q - 0.5;
    ivec2 i = ivec2(floor(b));
    vec2 f = b - floor(b);
    o = mix(mix(at(i), at(i + ivec2(1, 0)), f.x), mix(at(i + ivec2(0, 1)), at(i + ivec2(1, 1)), f.x), f.y);
}
"#);
const GL_CLAMP_TO_BORDER_: u32 = 0x812D;

const VS: &str = r#"#version 330
layout(location = 0) in vec2 pos;
layout(location = 1) in vec2 uv;
layout(location = 2) in vec2 uv2;
uniform vec4 view;
out vec2 v_uv;
out vec2 v_uv2;
void main() {
    vec2 p = (pos - view.xy) / view.zw * 2.0 - 1.0;
    gl_Position = vec4(p, 0.0, 1.0);
    v_uv = uv;
    v_uv2 = uv2;
}
"#;

// mode 0: texture, 1: solid color, 2: texture through the Lanczos filter,
// 3: texture shown smaller, averaged; `lim`: its used size (2 and 3);
// `masked`: times atex's alpha at uv2
const FS_DRAW: &str = concat!(r#"#version 330
uniform sampler2D tex;
uniform sampler2D atex;
uniform int mode;
uniform ivec2 lim;
uniform int masked;
uniform vec4 color;
uniform int has_cx;
uniform vec4 cmul;
uniform vec4 cadd;
in vec2 v_uv;
in vec2 v_uv2;
out vec4 o;
vec4 at(ivec2 p) { return texelFetch(tex, clamp(p, ivec2(0), lim - 1), 0); }
"#, lanczos_glsl!(), shrink_glsl!(), r#"
void main() {
    vec2 q = v_uv * vec2(textureSize(tex, 0));
    vec2 f = fwidth(q);
    vec4 c = mode == 1 ? color : mode == 2 ? lanczos(q) : mode == 3 ? shrink(q, f) : texture(tex, v_uv);
    if (masked == 1) {
        c *= texture(atex, v_uv2).a;
    }
    if (has_cx == 1) {
        vec4 s = c.a > 0.0 ? vec4(c.rgb / c.a, c.a) : vec4(0.0);
        s = clamp(s * cmul + cadd, 0.0, 1.0);
        c = vec4(s.rgb * s.a, s.a);
    }
    o = c;
}
"#);

// sprites of a sprite log: each vertex names its texture (ts) and its
// alpha source (ta, -1: none) among the textures bound for the batch, so
// sprites from many sheets go in one draw and keep their order
const VS_SPRITE: &str = r#"#version 330
layout(location = 0) in vec2 pos;
layout(location = 1) in vec2 uv;
layout(location = 2) in vec2 uv2;
layout(location = 3) in vec2 slots;
uniform vec4 view;
out vec2 v_uv;
out vec2 v_uv2;
flat out int v_ts;
flat out int v_ta;
void main() {
    vec2 p = (pos - view.xy) / view.zw * 2.0 - 1.0;
    gl_Position = vec4(p, 0.0, 1.0);
    v_uv = uv;
    v_uv2 = uv2;
    v_ts = int(slots.x);
    v_ta = int(slots.y);
}
"#;

const FS_SPRITE: &str = r#"#version 330
uniform sampler2D tx[16];
in vec2 v_uv;
in vec2 v_uv2;
flat in int v_ts;
flat in int v_ta;
out vec4 o;
vec4 smp(int i, vec2 uv) {
    if (i == 0) return textureLod(tx[0], uv, 0.0);
    if (i == 1) return textureLod(tx[1], uv, 0.0);
    if (i == 2) return textureLod(tx[2], uv, 0.0);
    if (i == 3) return textureLod(tx[3], uv, 0.0);
    if (i == 4) return textureLod(tx[4], uv, 0.0);
    if (i == 5) return textureLod(tx[5], uv, 0.0);
    if (i == 6) return textureLod(tx[6], uv, 0.0);
    if (i == 7) return textureLod(tx[7], uv, 0.0);
    if (i == 8) return textureLod(tx[8], uv, 0.0);
    if (i == 9) return textureLod(tx[9], uv, 0.0);
    if (i == 10) return textureLod(tx[10], uv, 0.0);
    if (i == 11) return textureLod(tx[11], uv, 0.0);
    if (i == 12) return textureLod(tx[12], uv, 0.0);
    if (i == 13) return textureLod(tx[13], uv, 0.0);
    if (i == 14) return textureLod(tx[14], uv, 0.0);
    return textureLod(tx[15], uv, 0.0);
}
void main() {
    // a fill: its color (premultiplied) rides in the coordinates
    if (v_ts < 0) { o = vec4(v_uv, v_uv2); return; }
    vec4 c = smp(v_ts, v_uv);
    if (v_ta >= 0) {
        c *= smp(v_ta, v_uv2).a;
    }
    o = c;
}
"#;

/// Textures one sprite draw can use (FS_SPRITE's tx; OpenGL 3.3 gives a
/// fragment shader at least 16).
const SPRITE_SLOTS: usize = 16;

/// Sprites waiting to be drawn in one go: their quads with texture slots,
/// the textures bound to the slots (and whether sampled bilinearly), and
/// the blending they share.
#[derive(Default)]
struct SpriteBatch {
    quads: Vec<(Quad, f32, f32)>,
    slots: Vec<(GLuint, bool)>,
    blend: Option<bool>,
}

impl SpriteBatch {
    /// The slot of texture `t` sampled so, adding it if there is room;
    /// None when the batch must be drawn first.
    fn slot(&mut self, t: GLuint, linear: bool, room: usize) -> Option<usize> {
        match self.slots.iter().position(|s| s.0 == t) {
            // a texture filters one way per draw
            Some(i) => (self.slots[i].1 == linear).then_some(i),
            None if self.slots.len() + room <= SPRITE_SLOTS => {
                self.slots.push((t, linear));
                Some(self.slots.len() - 1)
            }
            None => None,
        }
    }
}

// a layer composited with a blend mode that reads the backdrop (dtex,
// sampled at the same place)
const FS_BLEND: &str = r#"#version 330
uniform sampler2D tex;
uniform sampler2D dtex;
uniform sampler2D atex;
uniform int masked;
uniform int blend;
uniform int has_cx;
uniform vec4 cmul;
uniform vec4 cadd;
in vec2 v_uv;
in vec2 v_uv2;
out vec4 o;
void main() {
    vec4 s = texture(tex, v_uv);
    if (masked == 1) {
        s *= texture(atex, v_uv2).a;
    }
    if (has_cx == 1) {
        vec4 u = s.a > 0.0 ? vec4(s.rgb / s.a, s.a) : vec4(0.0);
        u = clamp(u * cmul + cadd, 0.0, 1.0);
        s = vec4(u.rgb * u.a, u.a);
    }
    vec4 d = texture(dtex, v_uv2);
    if (blend == 7) { o = min(s + d, 1.0); return; }
    if (blend == 10) { o = d * s.a; return; }
    if (blend == 11) { o = d * (1.0 - s.a); return; }
    if (s.a <= 0.0) { o = d; return; }
    float sa = s.a, da = d.a;
    vec3 sc = s.rgb, dc = d.rgb, both;
    if (blend == 2) both = sc * dc;
    else if (blend == 3) both = sc * da + dc * sa - sc * dc;
    else if (blend == 4) both = max(sc * da, dc * sa);
    else if (blend == 5) both = min(sc * da, dc * sa);
    else if (blend == 6) both = abs(sc * da - dc * sa);
    else if (blend == 8) both = max(dc * sa - sc * da, 0.0);
    else if (blend == 9) both = (da - dc) * sa;
    else if (blend == 12 || blend == 13) {
        vec3 lo = 2.0 * sc * dc;
        vec3 hi = sa * da - 2.0 * (da - dc) * (sa - sc);
        vec3 k = blend == 12 ? step(da, 2.0 * dc) : step(sa, 2.0 * sc);
        // step(edge, x) is 1 when x >= edge; the low branch holds at equality
        vec3 eq = blend == 12 ? vec3(equal(2.0 * dc, vec3(da))) : vec3(equal(2.0 * sc, vec3(sa)));
        k = k * (1.0 - eq);
        both = mix(lo, hi, k);
    } else both = sc * da;
    vec3 c = blend == 9 ? both + dc * (1.0 - sa) : both + sc * (1.0 - da) + dc * (1.0 - sa);
    float a = blend == 9 ? da : sa + da - sa * da;
    o = vec4(clamp(c, 0.0, 1.0), a);
}
"#;

// one box pass of the blur (as filters::box_pass), every channel
const FS_BOX: &str = r#"#version 330
uniform sampler2D tex;
uniform ivec2 dir;
uniform float size;
uniform int premul_out;
uniform ivec2 lim;
out vec4 o;
vec4 at(ivec2 p) {
    if (p.x < 0 || p.y < 0 || p.x >= lim.x || p.y >= lim.y) return vec4(0.0);
    return texelFetch(tex, p, 0);
}
void main() {
    ivec2 p = ivec2(gl_FragCoord.xy);
    float radius = (size - 1.0) / 2.0;
    int ri = int(floor(radius));
    float frac = radius - float(ri);
    vec4 sum = vec4(0.0);
    for (int i = -ri; i <= ri; i++) sum += at(p + dir * i);
    vec4 outer = at(p - dir * (ri + 1)) + at(p + dir * (ri + 1));
    vec4 v = floor((floor(sum * 255.0 + 0.5) + frac * floor(outer * 255.0 + 0.5)) / size + 1e-4);
    v = clamp(v, 0.0, 255.0) / 255.0;
    if (premul_out == 1) v.rgb = min(v.rgb, vec3(v.a));
    o = v;
}
"#;

// drop shadow and glow (as filters::apply): src, blurred alpha in btex
const FS_SHADOW: &str = r#"#version 330
uniform sampler2D tex;
uniform sampler2D btex;
uniform ivec2 off;
uniform vec4 col;
uniform float ca;
uniform float st;
uniform int inner;
uniform int knockout;
uniform int comp;
uniform ivec2 lim;
out vec4 o;
float blurred(ivec2 p) {
    if (p.x < 0 || p.y < 0 || p.x >= lim.x || p.y >= lim.y) return 0.0;
    return texelFetch(btex, p, 0).a;
}
void main() {
    ivec2 p = ivec2(gl_FragCoord.xy);
    vec4 dest = texelFetch(tex, p, 0);
    float b = blurred(p - off);
    vec4 r;
    if (inner == 1) {
        float al = ca * clamp((1.0 - b) * st, 0.0, 1.0);
        r = (knockout == 1 || comp == 0) ? col * al * dest.a : col * al * dest.a + dest * (1.0 - al);
    } else {
        float al = ca * clamp(b * st, 0.0, 1.0);
        r = knockout == 1 ? col * al * (1.0 - dest.a) : (comp == 1 ? col * al * (1.0 - dest.a) + dest : col * al);
    }
    r = clamp(r, 0.0, 1.0);
    r.rgb = min(r.rgb, vec3(r.a));
    o = r;
}
"#;

const FS_BEVEL: &str = r#"#version 330
uniform sampler2D tex;
uniform sampler2D btex;
uniform ivec2 off;
uniform vec4 hc;
uniform vec4 sc;
uniform float st;
uniform int kind;
uniform int knockout;
uniform ivec2 lim;
out vec4 o;
float blurred(ivec2 p) {
    if (p.x < 0 || p.y < 0 || p.x >= lim.x || p.y >= lim.y) return 0.0;
    return texelFetch(btex, p, 0).a;
}
void main() {
    ivec2 p = ivec2(gl_FragCoord.xy);
    vec4 dest = texelFetch(tex, p, 0);
    float left = blurred(p + off);
    float right = blurred(p - off);
    float hl = clamp((left - right) * st, 0.0, 1.0);
    float sd = clamp((right - left) * st, 0.0, 1.0);
    vec4 glow = vec4(hc.rgb * hc.a * hl + sc.rgb * sc.a * sd, hc.a * hl + sc.a * sd);
    bool outer = kind == 0 || kind == 2;
    bool innr = kind == 1 || kind == 2;
    vec4 r;
    if (innr && outer) r = knockout == 1 ? glow : dest - dest * glow.a + glow;
    else if (innr) r = knockout == 1 ? glow * dest.a : glow * dest.a + dest * (1.0 - glow.a);
    else r = knockout == 1 ? glow - glow * dest.a : dest + glow - glow * dest.a;
    r = clamp(r, 0.0, 1.0);
    r.rgb = min(r.rgb, vec3(r.a));
    o = r;
}
"#;

const FS_CMATRIX: &str = r#"#version 330
uniform sampler2D tex;
uniform mat4 m;
uniform vec4 add;
out vec4 o;
void main() {
    vec4 c = texelFetch(tex, ivec2(gl_FragCoord.xy), 0);
    vec4 u = c.a > 0.0 ? vec4(floor(c.rgb / c.a * 255.0 + 0.5), floor(c.a * 255.0 + 0.5)) : vec4(0.0);
    vec4 r = floor(clamp(m * u + add, 0.0, 255.0) + 0.5) / 255.0;
    o = vec4(r.rgb * r.a, r.a);
}
"#;

struct Prog {
    id: GLuint,
    locs: HashMap<&'static str, GLint>,
}

impl Prog {
    fn loc(&mut self, name: &'static str) -> GLint {
        let id = self.id;
        *self.locs.entry(name).or_insert_with(|| {
            let c = std::ffi::CString::new(name).unwrap();
            unsafe { glGetUniformLocation(id, c.as_ptr() as *const _) }
        })
    }
}

#[derive(Clone, Copy)]
struct Tex {
    id: GLuint,
    /// its size (0 x 0: made elsewhere)
    w: u32,
    h: u32,
}

/// A texture that can be drawn into.
#[derive(Clone, Copy)]
struct Rt {
    fbo: GLuint,
    tex: GLuint,
    w: i32,
    h: i32,
    /// the texture's own size (sizes are rounded up so surfaces are reused)
    tw: i32,
    th: i32,
}

impl Rt {
    /// Texture coordinates of the used part.
    fn uv(&self) -> [(f32, f32); 4] {
        let (u, v) = (self.w as f32 / self.tw as f32, self.h as f32 / self.th as f32);
        [(0.0, 0.0), (u, 0.0), (u, v), (0.0, v)]
    }
}

/// Surface sizes are rounded up to this many pixels.
const RT_STEP: i32 = 128;

/// How a quad's texture is sampled: as it is bound, or through a filter
/// (with the size of the part of the texture that is used).
#[derive(Clone, Copy, PartialEq)]
enum Sampling {
    Texture,
    Lanczos(u32, u32),
    Shrink(u32, u32),
}

/// Spare surfaces kept for reuse (bytes): a busy battle draws some fifty
/// layers per render, each with surfaces for its filter passes.
const SPARE_BYTES: i64 = 256 << 20;

/// Vertices in the ring single quads are sent through.
const QUAD_RING: i32 = 6 * 8192;

/// Where drawing goes: a surface covering device pixels (ox, oy, w, h),
/// clipped to `clip` (device pixels).
#[derive(Clone, Copy)]
struct Tgt {
    fbo: GLuint,
    ox: i32,
    oy: i32,
    w: i32,
    h: i32,
    clip: IRect,
}

#[derive(Clone, Copy, PartialEq)]
enum Blend {
    Over,
    Replace,
}

/// A quad to draw.
struct Quad {
    pos: [(f64, f64); 4],
    uv: [(f32, f32); 4],
    uv2: [(f32, f32); 4],
}

struct CachedLayer {
    rt: Rt,
    used: u64,
    /// the device rectangle it covered and the translation of the
    /// object's matrix then (a sliding layer is moved by the difference)
    r: IRect,
    at: (f64, f64),
}

/// The multisampled surface vector drawings are filled in.
struct Ms {
    fbo: GLuint,
}

/// What fills vector drawings.
struct Vec_ {
    stencil: Prog,
    cover: Prog,
    vao: GLuint,
    vbo: GLuint,
    ms: Option<Ms>,
    samples: i32,
    /// the surface a finished tile is resolved into (VEC_TILE square,
    /// made with the multisampled one), then copied to its texture
    resolve: GLuint,
    resolve_tex: GLuint,
    /// without glCopyTexSubImage2D: textures are attached to this one
    attach: GLuint,
    /// gradient colors, a row (256 texels) per gradient of a batch
    lut: GLuint,
    lut_rows: i32,
}

pub struct Gpu {
    vao: GLuint,
    vbo: GLuint,
    draw: Prog,
    sprite: Prog,
    /// the sprite draws of one surface, sent together: their vertices and
    /// (first quad, quads, texture slots, blending)
    sprite_verts: Vec<f32>,
    sprite_draws: Vec<(usize, usize, Vec<(GLuint, bool)>, bool)>,
    /// single quads go through this ring of vertices (attributes set up
    /// once); `quad_at` is the next free vertex
    quad_vao: GLuint,
    quad_vbo: GLuint,
    quad_at: i32,
    blend: Prog,
    boxp: Prog,
    shadow: Prog,
    bevel: Prog,
    cmat: Prog,
    vec: Vec_,
    /// vector tiles filled, their pixels and groups (GCCS_HITCHES)
    pub vec_stats: (u64, u64, u64),
    /// seconds in texture creation, vertices, filling, bitmap uploads;
    /// uploads and their pixels (GCCS_HITCHES)
    pub vec_times: [f64; 4],
    pub up_stats: (u64, u64),
    /// patches go through these textures (each with a framebuffer), used
    /// in turn: the parts are written to one the GPU is done with and
    /// copied into place by the GPU (written straight into a texture recent
    /// drawings read, the driver waited for them: 10-17 ms per patch)
    staging: Vec<Option<Rt>>,
    staging_at: usize,
    textures: HashMap<TexId, Tex>,
    free_rts: Vec<Rt>,
    screen: Option<Rt>,
    layers: HashMap<(u64, [u64; 6], [i32; 4]), CachedLayer>,
    /// still sprite drawings: (epoch, operations) -> surface
    sprite_cache: HashMap<(u64, usize), CachedLayer>,
    frame: u64,
    scene: Option<Box<Scene>>,
    next: Option<Box<Scene>>,
    /// how long after a game frame is due its scene arrives (seconds,
    /// a decaying maximum)
    delay: f64,
    /// GCCS_GPU_STATS: the moment last shown (game time, seconds), and how
    /// far it went on per drawing this second (seconds)
    shown_at: f64,
    steps: Vec<f64>,
    /// what the screen holds: scene serial, alpha, size
    shown: Option<(u64, u64, (i32, i32))>,
    max_tex: i32,
    stage_m: Mat,
    /// GCCS_GPU_STATS: (since, renders, ms)
    stats: Option<(f64, u32, f64)>,
    last_alpha: f64,
    /// counters for GCCS_GPU_STATS: surfaces made, draws, layers drawn,
    /// layers reused, filter passes
    n: [u32; 5],
    /// GCCS_GPU_STATS: CPU ticks in sprite surfaces, filter passes, single
    /// quads, new surfaces and clears, layers drawn (overlapping)
    prof: [u64; 5],
    /// inside nodes whose transform moves between the game frames
    sliding: u32,
    /// GCCS_GPU_TIME: timer queries of filter passes (query, kind) waiting
    /// to be read; GPU seconds per kind (box, shadow, bevel, matrix,
    /// whole render), Mtaps of blurring
    timing: bool,
    queries: Vec<(GLuint, u8)>,
    free_queries: Vec<GLuint>,
    gpu_secs: [f64; 5],
    taps: f64,
}

fn compile(vs: &str, fs: &str) -> Result<Prog, String> {
    unsafe fn shader(kind: GLenum, src: &str) -> Result<GLuint, String> {
        let s = glCreateShader(kind);
        let c = std::ffi::CString::new(src).unwrap();
        let p = c.as_ptr() as *const GLchar;
        glShaderSource(s, 1, &p, std::ptr::null());
        glCompileShader(s);
        let mut ok = 0;
        glGetShaderiv(s, GL_COMPILE_STATUS, &mut ok);
        if ok == 0 {
            let mut buf = vec![0u8; 4096];
            let mut n = 0;
            glGetShaderInfoLog(s, buf.len() as i32, &mut n, buf.as_mut_ptr() as *mut _);
            return Err(String::from_utf8_lossy(&buf[..n.max(0) as usize]).into_owned());
        }
        Ok(s)
    }
    unsafe {
        let v = shader(GL_VERTEX_SHADER, vs)?;
        let f = shader(GL_FRAGMENT_SHADER, fs)?;
        let p = glCreateProgram();
        glAttachShader(p, v);
        glAttachShader(p, f);
        glLinkProgram(p);
        let mut ok = 0;
        glGetProgramiv(p, GL_LINK_STATUS, &mut ok);
        glDeleteShader(v);
        glDeleteShader(f);
        if ok == 0 {
            let mut buf = vec![0u8; 4096];
            let mut n = 0;
            glGetProgramInfoLog(p, buf.len() as i32, &mut n, buf.as_mut_ptr() as *mut _);
            return Err(String::from_utf8_lossy(&buf[..n.max(0) as usize]).into_owned());
        }
        Ok(Prog { id: p, locs: HashMap::default() })
    }
}

fn gl_version() -> (u32, u32) {
    unsafe {
        let s = glGetString(GL_VERSION);
        if s.is_null() {
            return (0, 0);
        }
        let s = std::ffi::CStr::from_ptr(s as *const _).to_string_lossy();
        // "4.6.0 NVIDIA ..." or "OpenGL ES 3.2 ..."
        let num = s.split_whitespace().find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit())).unwrap_or("0.0");
        let mut it = num.split('.');
        (it.next().and_then(|v| v.parse().ok()).unwrap_or(0), it.next().and_then(|v| v.parse().ok()).unwrap_or(0))
    }
}

fn cx_uniforms(p: &mut Prog, cx: &CxForm) {
    unsafe {
        let ident = cx.is_identity();
        glUniform1i(p.loc("has_cx"), (!ident) as i32);
        if !ident {
            glUniform4f(p.loc("cmul"), cx.mul[0] as f32, cx.mul[1] as f32, cx.mul[2] as f32, cx.mul[3] as f32);
            glUniform4f(p.loc("cadd"), (cx.add[0] / 255.0) as f32, (cx.add[1] / 255.0) as f32, (cx.add[2] / 255.0) as f32, (cx.add[3] / 255.0) as f32);
        }
    }
}

/// Premultiplied 0xAARRGGBB as normalized floats (r, g, b, a).
fn rgba(c: u32) -> [f32; 4] {
    let f = |s: u32| ((c >> s) & 0xFF) as f32 / 255.0;
    [f(16), f(8), f(0), f(24)]
}

/// A matrix that maps texels onto pixels one to one (axis aligned, scale
/// within half a pixel of 1 over `w` x `h`): it becomes a whole-pixel move.
fn snapped(m: &Mat, w: f64, h: f64) -> Option<Mat> {
    if m.b == 0.0 && m.c == 0.0 && (m.a - 1.0).abs() * w < 0.5 && (m.d - 1.0).abs() * h < 0.5 {
        return Some(Mat { a: 1.0, b: 0.0, c: 0.0, d: 1.0, tx: m.tx.round(), ty: m.ty.round() });
    }
    None
}

fn corners(m: &Mat, x0: f64, y0: f64, x1: f64, y1: f64) -> [(f64, f64); 4] {
    [m.apply(x0, y0), m.apply(x1, y0), m.apply(x1, y1), m.apply(x0, y1)]
}

const UV: [(f32, f32); 4] = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];

impl Gpu {
    /// Set up on the window's GL context; Err when the GPU cannot run it.
    pub fn new() -> Result<Gpu, String> {
        let (maj, min) = gl_version();
        if (maj, min) < (3, 3) {
            return Err(format!("OpenGL {maj}.{min} (3.3 needed)"));
        }
        let draw = compile(VS, FS_DRAW)?;
        let mut sprite = compile(VS_SPRITE, FS_SPRITE)?;
        // slot i samples texture unit i, for good
        unsafe {
            glUseProgram(sprite.id);
            for i in 0..SPRITE_SLOTS {
                let n: &'static str = Box::leak(format!("tx[{i}]").into_boxed_str());
                glUniform1i(sprite.loc(n), i as i32);
            }
            glUseProgram(0);
        }
        let blend = compile(VS, FS_BLEND)?;
        let boxp = compile(VS, FS_BOX)?;
        let shadow = compile(VS, FS_SHADOW)?;
        let bevel = compile(VS, FS_BEVEL)?;
        let cmat = compile(VS, FS_CMATRIX)?;
        let (mut vao, mut vbo, mut max_tex) = (0, 0, 0);
        let (mut quad_vao, mut quad_vbo) = (0, 0);
        unsafe {
            glGenVertexArrays(1, &mut quad_vao);
            glGenBuffers(1, &mut quad_vbo);
            glBindVertexArray(quad_vao);
            glBindBuffer(GL_ARRAY_BUFFER, quad_vbo);
            for (i, off) in [(0u32, 0usize), (1, 2), (2, 4)] {
                glEnableVertexAttribArray(i);
                glVertexAttribPointer(i, 2, GL_FLOAT, GL_FALSE as u8, 24, (off * 4) as *const _);
            }
            glBindVertexArray(0);
        }
        let vec = unsafe {
            glGenVertexArrays(1, &mut vao);
            glGenBuffers(1, &mut vbo);
            glGetIntegerv(GL_MAX_TEXTURE_SIZE, &mut max_tex);
            let (mut vvao, mut vvbo, mut resolve, mut lut, mut samples) = (0, 0, 0, 0, 0);
            glGenVertexArrays(1, &mut vvao);
            glGenBuffers(1, &mut vvbo);
            glBindVertexArray(vvao);
            glBindBuffer(GL_ARRAY_BUFFER, vvbo);
            glEnableVertexAttribArray(0);
            glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE as u8, 8, std::ptr::null());
            glBindVertexArray(0);
            glGenFramebuffers(1, &mut resolve);
            let mut attach = 0;
            glGenFramebuffers(1, &mut attach);
            glGenTextures(1, &mut lut);
            glBindTexture(GL_TEXTURE_2D, lut);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
            glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8 as i32, 256, 64, 0, GL_RGBA, GL_UNSIGNED_BYTE, std::ptr::null());
            glGetIntegerv(GL_MAX_SAMPLES_, &mut samples);
            while glGetError() != 0 {}
            // GCCS_GPU_SAMPLES: samples per pixel for vector edges (16)
            let want = std::env::var("GCCS_GPU_SAMPLES").ok().and_then(|v| v.parse().ok()).unwrap_or(16);
            Vec_ {
                stencil: compile(VS_VEC, FS_NONE)?,
                cover: compile(VS_VEC, FS_VEC)?,
                vao: vvao,
                vbo: vvbo,
                ms: None,
                samples: samples.clamp(1, want.max(1)),
                resolve,
                resolve_tex: 0,
                attach,
                lut,
                lut_rows: 64,
            }
        };
        Ok(Gpu {
            vao,
            vbo,
            draw,
            blend,
            boxp,
            shadow,
            bevel,
            cmat,
            sprite,
            sprite_verts: Vec::new(),
            sprite_draws: Vec::new(),
            quad_vao,
            quad_vbo,
            quad_at: QUAD_RING,
            vec,
            vec_stats: (0, 0, 0),
            vec_times: [0.0; 4],
            up_stats: (0, 0),
            staging: Vec::new(),
            staging_at: 0,
            textures: HashMap::default(),
            free_rts: Vec::new(),
            screen: None,
            layers: HashMap::default(),
            sprite_cache: HashMap::default(),
            frame: 0,
            scene: None,
            next: None,
            delay: 0.004,
            shown_at: 0.0,
            steps: Vec::new(),
            shown: None,
            max_tex: max_tex.clamp(1024, 16384),
            stage_m: Mat::IDENTITY,
            stats: std::env::var_os("GCCS_GPU_STATS").map(|_| (miniquad::date::now(), 0, 0.0)),
            last_alpha: 0.0,
            n: [0; 5],
            prof: [0; 5],
            sliding: 0,
            timing: std::env::var_os("GCCS_GPU_TIME").is_some(),
            queries: Vec::new(),
            free_queries: Vec::new(),
            gpu_secs: [0.0; 5],
            taps: 0.0,
        })
    }

    pub fn max_texture(&self) -> i32 {
        self.max_tex
    }

    // -------------------------------------------------------------- scenes

    /// A new scene from the game: its textures now, the scene once its
    /// time comes.
    pub fn receive(&mut self, mut s: Box<Scene>, now: f64) {
        // vector drawings are filled together (a batch), in order with
        // the textures they paint from and the ones freed
        let mut batch: Vec<VJob> = Vec::new();
        let mut uses: std::collections::HashSet<TexId> = std::collections::HashSet::new();
        let mut grads = 0usize;
        for op in s.tex.drain(..) {
            let touches = match &op {
                TexOp::Upload { id, .. } | TexOp::Patch { id, .. } | TexOp::Free(id) => uses.contains(id),
                TexOp::Vector { id, paths, .. } => uses.contains(id) || grads + paths.len() > MAX_LUT_ROWS,
            };
            if touches && !batch.is_empty() {
                self.fill_vectors(&batch);
                batch.clear();
                uses.clear();
                grads = 0;
            }
            match op {
                TexOp::Vector { id, origin, w, h, paths } => {
                    uses.insert(id);
                    for p in &paths {
                        match &p.paint {
                            GPaint::Bitmap { tex, .. } => {
                                uses.insert(*tex);
                            }
                            GPaint::Gradient { .. } => grads += 1,
                            GPaint::Solid(_) => {}
                        }
                    }
                    batch.push(VJob { id, origin, w: w as i32, h: h as i32, paths });
                }
                op => self.tex_op(op),
            }
        }
        if !batch.is_empty() {
            self.fill_vectors(&batch);
        }
        // a frame much slower than the frame rate (loading) cannot be shown
        // smoothly anyway: it does not count. Up to half a game frame more
        // is waited for, so one heavy game frame now and then (a
        // collection, a crowded wave) does not stop the motion.
        let late = (now - s.at).clamp(0.0, (s.step * 1.5).min(0.075));
        self.delay = if late > self.delay { late } else { self.delay + (late - self.delay) * 0.05 };
        if self.scene.is_none() {
            self.scene = Some(s);
        } else {
            // one still waiting for its time gives way to its successor: it
            // is shown until that one is due (at low frame rates each
            // drawing brings a scene, and the shown one would never change)
            if let Some(n) = self.next.take() {
                self.scene = Some(n);
            }
            self.next = Some(s);
        }
    }

    fn tex_op(&mut self, op: TexOp) {
        {
            match op {
                TexOp::Upload { id, w, h, px } => {
                    let t0 = miniquad::date::now();
                    self.upload(id, w, h, &px);
                    let dt = miniquad::date::now() - t0;
                    if dt > 0.001 && crate::log::env_flag!("GCCS_TRACE_UPLOADS") {
                        eprintln!("[gl upload] {w}x{h} {:.1} ms", dt * 1000.0);
                    }
                    self.vec_times[3] += dt;
                    self.up_stats.0 += 1;
                    self.up_stats.1 += (w * h) as u64;
                }
                TexOp::Patch { id, parts } => {
                    let Some(&t) = self.textures.get(&id) else { return };
                    let t0 = miniquad::date::now();
                    for (_, _, w, h, _) in &parts {
                        self.up_stats.1 += (w * h) as u64;
                    }
                    if !self.patch_staged(&t, &parts) {
                        unsafe {
                            glBindTexture(GL_TEXTURE_2D, t.id);
                            glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
                            for (x, y, w, h, px) in &parts {
                                debug_assert!(x + w <= t.w && y + h <= t.h && px.len() == (w * h) as usize);
                                glTexSubImage2D(GL_TEXTURE_2D, 0, *x as i32, *y as i32, *w as i32, *h as i32, GL_BGRA, GL_UNSIGNED_INT_8_8_8_8_REV_, px.as_ptr() as *const _);
                            }
                        }
                    }
                    let dt = miniquad::date::now() - t0;
                    if dt > 0.001 && crate::log::env_flag!("GCCS_TRACE_UPLOADS") {
                        eprintln!("[gl patch] {}x{} texture, {} parts {:.1} ms", t.w, t.h, parts.len(), dt * 1000.0);
                    }
                    self.vec_times[3] += dt;
                    self.up_stats.0 += 1;
                }
                TexOp::Vector { id, origin, w, h, paths } => self.fill_vectors(&[VJob { id, origin, w: w as i32, h: h as i32, paths }]),
                TexOp::Free(id) => {
                    if let Some(t) = self.textures.remove(&id) {
                        unsafe { glDeleteTextures(1, &t.id) };
                    }
                }
            }
        }
    }

    /// Where between its two game frames the scene shown at `at` stands.
    fn alpha_at(&mut self, at: f64) -> f64 {
        let margin = self.delay + 0.002;
        if let Some(n) = &self.next {
            if (at - margin - n.at) / n.step.max(1e-3) >= 0.0 {
                self.scene = self.next.take();
            }
        }
        let Some(s) = &self.scene else { return 1.0 };
        ((at - margin - s.at) / s.step.max(1e-3)).clamp(0.0, 1.0)
    }

    /// The serial of the scene shown.
    pub fn scene_serial(&self) -> u64 {
        self.scene.as_ref().map_or(0, |s| s.serial)
    }

    /// The scene shown is drawn at its own game frame (alpha 1).
    pub fn settled(&self) -> bool {
        self.last_alpha >= 1.0 || self.scene.as_ref().is_some_and(|s| !s.moving)
    }

    fn upload(&mut self, id: TexId, w: u32, h: u32, px: &[u32]) {
        unsafe {
            let (tid, same) = match self.textures.get(&id) {
                Some(t) => (t.id, (t.w, t.h) == (w, h)),
                None => (
                    {
                    let mut t = 0;
                    glGenTextures(1, &mut t);
                    glBindTexture(GL_TEXTURE_2D, t);
                    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_BORDER_ as i32);
                    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_BORDER_ as i32);
                    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
                    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
                    t
                    },
                    false,
                ),
            };
            glBindTexture(GL_TEXTURE_2D, tid);
            glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
            // 0xAARRGGBB words: BGRA bytes, the drivers' own layout
            if !same {
                glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8 as i32, w as i32, h as i32, 0, GL_BGRA, GL_UNSIGNED_INT_8_8_8_8_REV_, std::ptr::null());
            }
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, w as i32, h as i32, GL_BGRA, GL_UNSIGNED_INT_8_8_8_8_REV_, px.as_ptr() as *const _);
            self.textures.insert(id, Tex { id: tid, w, h });
        }
    }

    /// Patch texture `t` through a staging texture (parts stacked in it
    /// top to bottom), copied into place by the GPU. False: not done (no
    /// glCopyTexSubImage2D, or the parts do not fit one).
    fn patch_staged(&mut self, t: &Tex, parts: &[(u32, u32, u32, u32, Vec<u32>)]) -> bool {
        /// staging textures used in turn
        const RING: usize = 4;
        let Some(copy) = super::glextra::copy_tex_sub_image_2d() else { return false };
        if crate::log::env_flag!("GCCS_DIRECT_PATCH") {
            return false;
        }
        let w = parts.iter().map(|p| p.2).max().unwrap_or(0) as i32;
        let h = parts.iter().map(|p| p.3).sum::<u32>() as i32;
        if w == 0 || h == 0 || h > self.max_tex || w > self.max_tex {
            return false;
        }
        if self.staging.len() < RING {
            self.staging.resize(RING, None);
        }
        let i = self.staging_at % RING;
        self.staging_at += 1;
        if let Some(r) = self.staging[i].filter(|r| r.tw < w || r.th < h) {
            unsafe {
                glDeleteFramebuffers(1, &r.fbo);
                glDeleteTextures(1, &r.tex);
            }
            self.staging[i] = None;
        }
        // made a little large, so that it is seldom made again
        let r = match self.staging[i] {
            Some(r) => r,
            None => {
                let r = self.rt_(w.max(256), h.max(256));
                self.staging[i] = Some(r);
                r
            }
        };
        unsafe {
            glBindTexture(GL_TEXTURE_2D, r.tex);
            glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
            let mut sy = 0;
            for (_, _, pw, ph, px) in parts {
                glTexSubImage2D(GL_TEXTURE_2D, 0, 0, sy, *pw as i32, *ph as i32, GL_BGRA, GL_UNSIGNED_INT_8_8_8_8_REV_, px.as_ptr() as *const _);
                sy += *ph as i32;
            }
            glBindFramebuffer(GL_READ_FRAMEBUFFER, r.fbo);
            glBindTexture(GL_TEXTURE_2D, t.id);
            let mut sy = 0;
            for (x, y, pw, ph, _) in parts {
                debug_assert!(x + pw <= t.w && y + ph <= t.h);
                copy(GL_TEXTURE_2D, 0, *x as i32, *y as i32, 0, sy, *pw as i32, *ph as i32);
                sy += *ph as i32;
            }
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
        }
        true
    }

    /// Upload a texture of the window's own (the drawn cursor).
    pub fn set_texture(&mut self, id: TexId, w: u32, h: u32, px: &[u32]) {
        self.upload(id, w, h, px);
    }

    // -------------------------------------------------------------- surfaces

    fn rt(&mut self, w: i32, h: i32) -> Rt {
        let t0 = crate::clock::ticks();
        let r = self.rt_(w, h);
        self.prof[3] += crate::clock::ticks() - t0;
        r
    }

    fn rt_(&mut self, w: i32, h: i32) -> Rt {
        let (w, h) = (w.max(1), h.max(1));
        let (tw, th) = (((w + RT_STEP - 1) / RT_STEP) * RT_STEP, ((h + RT_STEP - 1) / RT_STEP) * RT_STEP);
        // the smallest spare surface it fits in (layers of a sliding
        // screen change size every frame), if not much larger
        let area = |r: &Rt| r.tw as i64 * r.th as i64;
        let need = tw as i64 * th as i64;
        let best = self.free_rts.iter().enumerate().filter(|(_, r)| r.tw >= tw && r.th >= th && area(r) <= need * 2).min_by_key(|(_, r)| area(r)).map(|(i, _)| i);
        if let Some(i) = best {
            let mut r = self.free_rts.remove(i);
            (r.w, r.h) = (w, h);
            return r;
        }
        self.n[0] += 1;
        unsafe {
            let (mut fbo, mut tex) = (0, 0);
            glGenTextures(1, &mut tex);
            glBindTexture(GL_TEXTURE_2D, tex);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_BORDER_ as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_BORDER_ as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
            glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8 as i32, tw, th, 0, GL_RGBA, GL_UNSIGNED_BYTE, std::ptr::null());
            glGenFramebuffers(1, &mut fbo);
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0);
            Rt { fbo, tex, w, h, tw, th }
        }
    }

    fn release(&mut self, r: Rt) {
        self.free_rts.push(r);
        // keep spare surfaces of recent sizes, the oldest going first
        let bytes = |v: &[Rt]| v.iter().map(|r| r.tw as i64 * r.th as i64 * 4).sum::<i64>();
        while self.free_rts.len() > 1 && (bytes(&self.free_rts) > SPARE_BYTES || self.free_rts.len() > 512) {
            let old = self.free_rts.remove(0);
            self.delete_rt(old);
        }
    }

    fn delete_rt(&mut self, r: Rt) {
        unsafe {
            glDeleteFramebuffers(1, &r.fbo);
            glDeleteTextures(1, &r.tex);
        }
    }

    fn clear(&mut self, r: &Rt, c: [f32; 4]) {
        let t0 = crate::clock::ticks();
        unsafe {
            glBindFramebuffer(GL_FRAMEBUFFER, r.fbo);
            glDisable(GL_SCISSOR_TEST);
            glClearColor(c[0], c[1], c[2], c[3]);
            glClear(GL_COLOR_BUFFER_BIT);
        }
        self.prof[3] += crate::clock::ticks() - t0;
    }

    // -------------------------------------------------------------- drawing

    fn bind_target(&mut self, t: &Tgt, prog: GLuint, view_loc: GLint) {
        unsafe {
            glBindFramebuffer(GL_FRAMEBUFFER, t.fbo);
            glViewport(0, 0, t.w, t.h);
            let c = t.clip.intersect(&IRect { x0: t.ox, y0: t.oy, x1: t.ox + t.w, y1: t.oy + t.h });
            glEnable(GL_SCISSOR_TEST);
            glScissor(c.x0 - t.ox, c.y0 - t.oy, c.w().max(0), c.h().max(0));
            glUseProgram(prog);
            glUniform4f(view_loc, t.ox as f32, t.oy as f32, t.w as f32, t.h as f32);
        }
    }

    fn emit(&mut self, q: &Quad) {
        let t0 = crate::clock::ticks();
        self.emit_(q);
        self.prof[2] += crate::clock::ticks() - t0;
    }

    fn emit_(&mut self, q: &Quad) {
        let mut v = [0f32; 36];
        for (k, &i) in [0usize, 1, 2, 0, 2, 3].iter().enumerate() {
            v[k * 6] = q.pos[i].0 as f32;
            v[k * 6 + 1] = q.pos[i].1 as f32;
            v[k * 6 + 2] = q.uv[i].0;
            v[k * 6 + 3] = q.uv[i].1;
            v[k * 6 + 4] = q.uv2[i].0;
            v[k * 6 + 5] = q.uv2[i].1;
        }
        unsafe {
            glBindVertexArray(self.quad_vao);
            glBindBuffer(GL_ARRAY_BUFFER, self.quad_vbo);
            if self.quad_at + 6 > QUAD_RING {
                // a fresh store: the GPU may still be reading the old one
                glBufferData(GL_ARRAY_BUFFER, (QUAD_RING * 24) as _, std::ptr::null(), GL_STREAM_DRAW);
                self.quad_at = 0;
            }
            glBufferSubData(GL_ARRAY_BUFFER, (self.quad_at * 24) as _, std::mem::size_of_val(&v) as _, v.as_ptr() as *const _);
            glDrawArrays(GL_TRIANGLES, self.quad_at, 6);
            self.quad_at += 6;
        }
        self.n[1] += 1;
    }


    fn set_blend(b: Blend) {
        unsafe {
            match b {
                Blend::Over => {
                    glEnable(GL_BLEND);
                    glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
                }
                Blend::Replace => glDisable(GL_BLEND),
            }
        }
    }

    fn bind_tex(unit: u32, tex: GLuint, linear: bool) {
        unsafe {
            glActiveTexture(GL_TEXTURE0 + unit);
            glBindTexture(GL_TEXTURE_2D, tex);
            let f = if linear { GL_LINEAR } else { GL_NEAREST } as i32;
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, f);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, f);
        }
    }

    /// Draw a quad with the draw program: a texture (or a solid color),
    /// optionally times a mask texture's alpha, through a color transform.
    #[allow(clippy::too_many_arguments)]
    fn quad(&mut self, t: &Tgt, q: &Quad, tex: Option<(GLuint, bool)>, color: u32, mask: Option<GLuint>, cx: &CxForm, b: Blend) {
        self.quad_filtered(t, q, tex, Sampling::Texture, color, mask, cx, b);
    }

    /// `quad`, the texture sampled as `how` says.
    #[allow(clippy::too_many_arguments)]
    fn quad_filtered(&mut self, t: &Tgt, q: &Quad, tex: Option<(GLuint, bool)>, how: Sampling, color: u32, mask: Option<GLuint>, cx: &CxForm, b: Blend) {
        let view = self.draw.loc("view");
        let id = self.draw.id;
        self.bind_target(t, id, view);
        unsafe {
            let p = &mut self.draw;
            match tex {
                Some((tid, linear)) => {
                    Self::bind_tex(0, tid, linear && how == Sampling::Texture);
                    let mode = match how {
                        Sampling::Texture => 0,
                        Sampling::Lanczos(w, h) | Sampling::Shrink(w, h) => {
                            glUniform2i(p.loc("lim"), w as i32, h as i32);
                            if how == Sampling::Lanczos(w, h) { 2 } else { 3 }
                        }
                    };
                    glUniform1i(p.loc("mode"), mode);
                }
                None => {
                    let c = rgba(color);
                    glUniform1i(p.loc("mode"), 1);
                    glUniform4f(p.loc("color"), c[0], c[1], c[2], c[3]);
                }
            }
            glUniform1i(p.loc("tex"), 0);
            glUniform1i(p.loc("atex"), 1);
            glUniform1i(p.loc("masked"), mask.is_some() as i32);
            if let Some(m) = mask {
                Self::bind_tex(1, m, true);
            }
            cx_uniforms(p, cx);
        }
        Self::set_blend(b);
        self.emit(q);
    }

    /// Render the newest scene into the window (size w x h pixels) for
    /// display at time `at`. False when nothing could be drawn yet.
    pub fn render(&mut self, w: i32, h: i32, at: f64) -> bool {
        if w <= 0 || h <= 0 {
            return false;
        }
        let alpha = self.alpha_at(at);
        self.last_alpha = alpha;
        let Some(scene) = self.scene.take() else { return false };
        if self.stats.is_some() {
            let shown = scene.at + alpha * scene.step;
            self.steps.push(shown - self.shown_at);
            self.shown_at = shown;
        }
        if self.timing {
            unsafe { glFinish() };
        }
        let t0 = miniquad::date::now();
        let n0 = self.n;
        let key = (scene.serial, if scene.moving { alpha.to_bits() } else { 0 }, (w, h));
        if self.screen.is_some_and(|s| (s.w, s.h) != (w, h)) {
            let s = self.screen.take().unwrap();
            self.delete_rt(s);
        }
        if self.screen.is_none() {
            self.screen = Some(self.rt(w, h));
            self.shown = None;
        }
        let screen = self.screen.unwrap();
        if self.shown != Some(key) {
            self.frame += 1;
            self.draw_scene(&scene, &screen, alpha);
            self.shown = Some(key);
            let f = self.frame;
            let mut stale = Vec::new();
            self.layers.retain(|_, c| {
                let keep = c.used == f;
                if !keep {
                    stale.push(c.rt);
                }
                keep
            });
            self.sprite_cache.retain(|_, c| {
                let keep = c.used == f;
                if !keep {
                    stale.push(c.rt);
                }
                keep
            });
            for r in stale {
                self.release(r);
            }
        }
        let (scene_serial, moving) = (scene.serial, scene.moving);
        self.scene = Some(scene);
        // Drawn, not copied with glBlitFramebuffer: a driver may learn of the
        // window's new size only from glViewport, and a copy then lands off by
        // the change in height (the picture's top cut off in fullscreen).
        unsafe {
            glDisable(GL_DEPTH_TEST);
            glDisable(GL_CULL_FACE);
            glDisable(GL_STENCIL_TEST);
            glColorMask(1, 1, 1, 1);
        }
        self.window_quad(screen.tex, screen.uv(), (w, h), (0.0, 0.0, w as f32, h as f32), Blend::Replace);
        let dt = miniquad::date::now() - t0;
        if dt > 0.008 && std::env::var_os("GCCS_HITCHES").is_some() {
            let d: Vec<u32> = (0..5).map(|i| self.n[i] - n0[i]).collect();
            eprintln!("[slow render] {:.1} ms: {} new surfaces, {} draws, {} layers drawn, {} reused, {} filter passes; scene {} moving {}", dt * 1e3, d[0], d[1], d[2], d[3], d[4], scene_serial, moving);
        }
        if self.timing {
            unsafe { glFinish() };
            self.gpu_secs[4] += miniquad::date::now() - t0;
            for (q, k) in std::mem::take(&mut self.queries) {
                let mut ns: u64 = 0;
                unsafe { glGetQueryObjectui64v(q, GL_QUERY_RESULT, &mut ns) };
                self.gpu_secs[k.min(3) as usize] += ns as f64 * 1e-9;
                self.free_queries.push(q);
            }
        }
        if let Some((since, n, ms)) = &mut self.stats {
            *n += 1;
            *ms += (miniquad::date::now() - t0) * 1000.0;
            if t0 - *since >= 1.0 {
                let c = self.n;
                let per = |v: u32| v as f64 / *n as f64;
                eprintln!(
                    "[gpu] {n} renders/s, {:.2} ms CPU each, delay {:.1} ms, alpha {:.2}, {} textures; per render: {:.1} new surfaces, {:.0} draws, {:.1} layers drawn, {:.1} reused, {:.1} filter passes",
                    *ms / *n as f64,
                    self.delay * 1000.0,
                    alpha,
                    self.textures.len(),
                    per(c[0]),
                    per(c[1]),
                    per(c[2]),
                    per(c[3]),
                    per(c[4])
                );
                // even steps of 1000 / renders per second: smooth movement
                let mut v = std::mem::take(&mut self.steps);
                v.sort_by(f64::total_cmp);
                let q = |p: f64| v.get(((v.len().max(1) - 1) as f64 * p) as usize).map_or(0.0, |s| s * 1000.0);
                let pm = self.prof.map(|v| crate::clock::ticks_to_ms(v) / *n as f64);
                eprintln!("[gpu prof] per render ms: sprite surfaces {:.2}, filter passes {:.2}, single quads {:.2}, surfaces+clears {:.2}, layers drawn {:.2}", pm[0], pm[1], pm[2], pm[3], pm[4]);
                self.prof = [0; 5];
                eprintln!("[gpu] movement per render: median {:.2} ms, 5-95% {:.2} to {:.2}, range {:.2} to {:.2}; {} renders showed the same moment", q(0.5), q(0.05), q(0.95), q(0.0), q(1.0), v.iter().filter(|s| s.abs() < 1e-6).count());
                if self.timing {
                    let g = self.gpu_secs.map(|v| v * 1e3 / *n as f64);
                    eprintln!("[gpu time] per render: {:.2} ms in all (finished); filter passes: box {:.2} ms ({:.0} Mtaps), shadow {:.2}, bevel {:.2}, matrix {:.2}", g[4], g[0], self.taps / *n as f64, g[1], g[2], g[3]);
                    self.gpu_secs = [0.0; 5];
                    self.taps = 0.0;
                }
                self.n = [0; 5];
                (*since, *n, *ms) = (t0, 0, 0.0);
            }
        }
        true
    }

    /// Draw the cursor image `id` over the window at (x, y, w, h) pixels.
    pub fn draw_overlay(&mut self, id: TexId, win: (i32, i32), r: (f32, f32, f32, f32)) {
        let Some(tex) = self.textures.get(&id).map(|t| t.id) else { return };
        self.window_quad(tex, UV, win, r, Blend::Over);
    }

    /// Draw a texture (its part `uv`) over the window at (x, y, w, h) pixels.
    fn window_quad(&mut self, tex: GLuint, uv: [(f32, f32); 4], win: (i32, i32), r: (f32, f32, f32, f32), b: Blend) {
        // the window's framebuffer has rows going up: flip the quad
        let t = Tgt { fbo: 0, ox: 0, oy: 0, w: win.0, h: win.1, clip: IRect::wh(win.0, win.1) };
        let (x0, x1) = (r.0 as f64, (r.0 + r.2) as f64);
        let (y0, y1) = ((win.1 as f32 - r.1) as f64, (win.1 as f32 - r.1 - r.3) as f64);
        let q = Quad { pos: [(x0, y0), (x1, y0), (x1, y1), (x0, y1)], uv, uv2: UV };
        self.quad(&t, &q, Some((tex, false)), 0, None, &CxForm::IDENTITY, b);
        unsafe { glDisable(GL_SCISSOR_TEST) };
    }

    /// Read the window's surface back (0xAARRGGBB, rows top to bottom).
    pub fn read_screen(&mut self) -> Option<(Vec<u32>, i32, i32)> {
        let s = self.screen?;
        let mut px = vec![0u32; (s.w * s.h) as usize];
        unsafe {
            glBindFramebuffer(GL_FRAMEBUFFER, s.fbo);
            glReadPixels(0, 0, s.w, s.h, GL_BGRA, GL_UNSIGNED_BYTE, px.as_mut_ptr() as *mut _);
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
        }
        Some((px, s.w, s.h))
    }

    fn draw_scene(&mut self, s: &Scene, screen: &Rt, alpha: f64) {
        let (w, h) = (screen.w, screen.h);
        let (ox, oy, fw, fh) = crate::render::frame_layout(w, h);
        let k = (fw as f64 / s.stage.0, fh as f64 / s.stage.1);
        self.stage_m = Mat { a: k.0, b: 0.0, c: 0.0, d: k.1, tx: ox as f64, ty: oy as f64 };
        unsafe {
            glDisable(GL_DEPTH_TEST);
            glDisable(GL_CULL_FACE);
            glDisable(GL_STENCIL_TEST);
            glColorMask(1, 1, 1, 1);
            glBindFramebuffer(GL_FRAMEBUFFER, screen.fbo);
            glDisable(GL_SCISSOR_TEST);
            glClearColor(0.0, 0.0, 0.0, 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            let bg = rgba(s.bg);
            glEnable(GL_SCISSOR_TEST);
            glScissor(ox, oy, fw, fh);
            glClearColor(bg[0], bg[1], bg[2], 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
        }
        let tgt = Tgt { fbo: screen.fbo, ox: 0, oy: 0, w, h, clip: IRect { x0: ox, y0: oy, x1: ox + fw, y1: oy + fh } };
        // the stage: its scene matrix is replaced by the window's own
        let stage_m = self.stage_m;
        self.draw_items(&s.root.items, &stage_m, &CxForm::IDENTITY, &tgt, alpha, false);
    }

    fn draw_node(&mut self, n: &Node, pfull: &Mat, pcx: &CxForm, tgt: &Tgt, t: f64, mask: bool) {
        let full = pfull.mul(&n.tf.matrix(t));
        let cx = if mask { CxForm::IDENTITY } else { pcx.mul(&n.tf.cxform(t)) };
        let mut tg = *tgt;
        let mut inner = full;
        if let Some((sx, sy, sw, sh)) = n.tf.scroll_rect(t) {
            let r = full.transform_rect(&Rect::xywh(0.0, 0.0, sw, sh));
            tg.clip = tg.clip.intersect(&IRect::cover(r.x0.round(), r.y0.round(), r.x1.round(), r.y1.round()));
            inner = full.mul(&Mat { tx: -sx, ty: -sy, ..Mat::IDENTITY });
        }
        if tg.clip.is_empty() {
            return;
        }
        let has_filters = n.layer.as_ref().is_some_and(|l| !l.filters.is_empty());
        if !mask && cx.mul[3] <= 0.0 && cx.add[3] <= 0.0 && !has_filters {
            return;
        }
        let mv = n.tf.moving();
        self.sliding += mv as u32;
        match &n.layer {
            Some(l) if !mask => self.draw_layer(n, l, &full, &inner, &cx, &tg, t),
            _ => self.draw_items(&n.items, &inner, &cx, &tg, t, mask),
        }
        self.sliding -= mv as u32;
    }

    fn draw_items(&mut self, items: &[Item], inner: &Mat, cx: &CxForm, tgt: &Tgt, t: f64, mask: bool) {
        for it in items {
            match it {
                Item::Leaf { tex, rect, inv } => {
                    let Some(tid) = self.textures.get(tex).map(|x| x.id) else { continue };
                    let tm = inner.mul(inv);
                    let (x0, y0, x1, y1) = (rect.0 as f64, rect.1 as f64, (rect.0 + rect.2) as f64, (rect.1 + rect.3) as f64);
                    let ident = (tm.a - 1.0).abs() < 1e-6 && (tm.d - 1.0).abs() < 1e-6 && tm.b.abs() < 1e-6 && tm.c.abs() < 1e-6;
                    let (pos, linear) = if ident {
                        let (dx, dy) = (crate::render::textfit::whole(tm.tx), crate::render::textfit::whole(tm.ty));
                        ([(x0 + dx, y0 + dy), (x1 + dx, y0 + dy), (x1 + dx, y1 + dy), (x0 + dx, y1 + dy)], false)
                    } else {
                        (corners(&tm, x0, y0, x1, y1), true)
                    };
                    let q = Quad { pos, uv: UV, uv2: UV };
                    let cxu = if mask { CxForm::IDENTITY } else { *cx };
                    self.quad(tgt, &q, Some((tid, linear)), 0, None, &cxu, Blend::Over);
                }
                Item::Bitmap { tex, tw, th, k, smooth, lanczos, shrink, snap } => {
                    let Some(tid) = self.textures.get(tex).map(|x| x.id) else { continue };
                    self.draw_bitmap(tgt, tid, (*tw, *th), UV, *k, *smooth, *lanczos, *shrink, *snap, inner, cx);
                }
                Item::Sprites(s) => {
                    let still = !s.ops.iter().any(|o| o.moving());
                    let key = (s.epoch, s.ops.len());
                    let cached = if still { self.sprite_cache.get_mut(&key) } else { None };
                    let rt = match cached {
                        Some(c) => {
                            c.used = self.frame;
                            c.rt
                        }
                        None => {
                            let t0 = crate::clock::ticks();
                            let rt = self.render_sprites(s, t);
                            self.prof[0] += crate::clock::ticks() - t0;
                            if still {
                                self.sprite_cache.insert(key, CachedLayer { rt, used: self.frame, r: IRect::EMPTY, at: (0.0, 0.0) });
                            }
                            rt
                        }
                    };
                    let shrink = crate::render::shrink::wanted(s.k, self.stage_m.a.min(self.stage_m.d));
                    self.draw_bitmap(tgt, rt.tex, (rt.w as u32, rt.h as u32), rt.uv(), s.k, s.smooth, false, shrink, false, inner, cx);
                    if !still {
                        self.release(rt);
                    }
                }
                Item::Solid { color, rect } => {
                    let q = Quad { pos: corners(inner, rect.x0, rect.y0, rect.x1, rect.y1), uv: UV, uv2: UV };
                    let cxu = if mask { CxForm::IDENTITY } else { *cx };
                    self.quad(tgt, &q, None, *color, None, &cxu, Blend::Over);
                }
                Item::Child(n) => self.draw_node(n, inner, cx, tgt, t, mask),
                Item::Clipped { mask: mn, bounds, items } => self.draw_clipped(mn, bounds, items, inner, cx, tgt, t, mask),
            }
        }
    }

    /// Draw a bitmap of `tw` x `th` texels (the part `uv` of its texture),
    /// `k` of them per logical pixel. `lanczos`: an unsmoothed bitmap shown
    /// enlarged goes through the Lanczos filter (only with `uv` the whole
    /// texture). `shrink`: one shown smaller is averaged; picking texels
    /// broke up the letters of tooltips in a small window. `snap`: it is
    /// kept on whole pixels.
    #[allow(clippy::too_many_arguments)]
    fn draw_bitmap(&mut self, tgt: &Tgt, tid: GLuint, (tw, th): (u32, u32), uv: [(f32, f32); 4], k: (f64, f64), smooth: bool, lanczos: bool, shrink: bool, snap: bool, inner: &Mat, cx: &CxForm) {
        use crate::render::shrink;
        let m = inner.mul(&Mat { a: 1.0 / k.0, d: 1.0 / k.1, ..Mat::IDENTITY });
        let (w, h) = (tw as f64, th as f64);
        let q = |pos| Quad { pos, uv, uv2: UV };
        let (quad, linear, how) = match snapped(&m, w, h) {
            Some(s) => (q(corners(&s, 0.0, 0.0, w, h)), false, Sampling::Texture),
            None => {
                let s = crate::render::lanczos::MIN_SCALE;
                let how = if shrink && shrink::shrinks(&m.invert()) {
                    Sampling::Shrink(tw, th)
                } else if lanczos && !smooth && (m.a * m.d - m.b * m.c).abs() >= s * s {
                    Sampling::Lanczos(tw, th)
                } else {
                    Sampling::Texture
                };
                let mut quad = q(corners(&m, 0.0, 0.0, w, h));
                if let Some((x0, y0, x1, y1)) = snap.then(|| shrink::on_pixels(&m, w, h)).flatten() {
                    // the same texels at every place: they are counted from
                    // the corner's pixel, wherever the far edges fall
                    let (u, v) = (((x1 - x0) / (m.a * w)) as f32, ((y1 - y0) / (m.d * h)) as f32);
                    let at = |x: f32, y: f32| (uv[0].0 + (uv[2].0 - uv[0].0) * x, uv[0].1 + (uv[2].1 - uv[0].1) * y);
                    quad = Quad { pos: [(x0, y0), (x1, y0), (x1, y1), (x0, y1)], uv: [at(0.0, 0.0), at(u, 0.0), at(u, v), at(0.0, v)], uv2: UV };
                }
                (quad, smooth, how)
            }
        };
        self.quad_filtered(tgt, &quad, Some((tid, linear)), how, 0, None, cx, Blend::Over);
    }

    /// Draw a bitmap's sprites (blended to `t`) into a surface of its own.
    fn render_sprites(&mut self, s: &Sprites, t: f64) -> Rt {
        let (w, h) = (((s.w as f64 * s.k.0).round() as i32).max(1), ((s.h as f64 * s.k.1).round() as i32).max(1));
        let rt = self.rt(w, h);
        self.clear(&rt, rgba(s.fill));
        let tgt = Tgt { fbo: rt.fbo, ox: 0, oy: 0, w, h, clip: IRect::wh(w, h) };
        let k = s.k;
        // sprites go in one draw while they share blending and their
        // textures fit the draw's slots
        let mut batch = SpriteBatch::default();
        for op in s.ops.iter() {
            match *op {
                SpriteOp::Copy { src, sx, sy, w: sw, h: sh, dst, pdst, blend, alpha, turn } => {
                    let Some(stid) = self.textures.get(&src.tex).map(|x| x.id) else { continue };
                    let (px, py) = (pdst.0 + (dst.0 - pdst.0) * t, pdst.1 + (dst.1 - pdst.1) * t);
                    // sub-pixel places, sampled bilinearly: whole-pixel
                    // steps made gliding monsters shimmer
                    let (x0, y0) = (px * k.0, py * k.1);
                    let (x1, y1) = ((px + sw as f64) * k.0, (py + sh as f64) * k.1);
                    let u = |x: f64, k: f64, n: u32| (x * k / n as f64) as f32;
                    let (u0, v0, u1, v1) = (u(sx as f64, src.k.0, src.tw), u(sy as f64, src.k.1, src.th), u((sx + sw) as f64, src.k.0, src.tw), u((sy + sh) as f64, src.k.1, src.th));
                    let uv = [(u0, v0), (u1, v0), (u1, v1), (u0, v1)];
                    let (uv2, mask) = match alpha {
                        Some((a, ax, ay)) => match self.textures.get(&a.tex).map(|x| x.id) {
                            Some(atid) => {
                                let (a0, b0, a1, b1) = (u(ax as f64, a.k.0, a.tw), u(ay as f64, a.k.1, a.th), u((ax + sw) as f64, a.k.0, a.tw), u((ay + sh) as f64, a.k.1, a.th));
                                ([(a0, b0), (a1, b0), (a1, b1), (a0, b1)], Some(atid))
                            }
                            None => continue,
                        },
                        None => (UV, None),
                    };
                    let mut pos = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
                    if let Some(tn) = turn {
                        // turned about the pivot, in logical pixels
                        let a = tn.pangle + (tn.angle - tn.pangle) * t;
                        let (sn, cs) = a.sin_cos();
                        let (cx, cy) = (px + tn.pivot.0, py + tn.pivot.1);
                        for p in pos.iter_mut() {
                            let (lx, ly) = (p.0 / k.0 - cx, p.1 / k.1 - cy);
                            *p = ((cx + lx * cs - ly * sn) * k.0, (cy + lx * sn + ly * cs) * k.1);
                        }
                    }
                    let q = Quad { pos, uv, uv2 };
                    // the slots this sprite needs, drawing what waits first
                    // if they do not fit (or the blending differs)
                    let fit = |b: &mut SpriteBatch| -> Option<(usize, Option<usize>)> {
                        if b.blend.is_some_and(|x| x != blend) {
                            return None;
                        }
                        let room = 1 + mask.is_some() as usize;
                        let n0 = b.slots.len();
                        let ts = b.slot(stid, true, room)?;
                        let ta = match mask {
                            // its own alpha: one texture, sampled one way
                            Some(m) if m == stid => Some(ts),
                            Some(m) => match b.slot(m, false, 1) {
                                Some(i) => Some(i),
                                None => {
                                    b.slots.truncate(n0);
                                    return None;
                                }
                            },
                            None => None,
                        };
                        Some((ts, ta))
                    };
                    let (ts, ta) = match fit(&mut batch) {
                        Some(x) => x,
                        None => {
                            self.flush_sprites(&tgt, &mut batch);
                            fit(&mut batch).expect("an empty batch takes any sprite")
                        }
                    };
                    batch.blend = Some(blend);
                    batch.quads.push((q, ts as f32, ta.map_or(-1.0, |i| i as f32)));
                }
                SpriteOp::Fill { x0, y0, x1, y1, c } => {
                    // replaces the pixels: drawn with the sprites that do
                    if batch.blend == Some(true) {
                        self.flush_sprites(&tgt, &mut batch);
                    }
                    let r = |v: i32, k: f64| (v as f64 * k).round();
                    let (a, b, cc, d) = (r(x0, k.0), r(y0, k.1), r(x1, k.0), r(y1, k.1));
                    let f = rgba(c);
                    let q = Quad { pos: [(a, b), (cc, b), (cc, d), (a, d)], uv: [(f[0], f[1]); 4], uv2: [(f[2], f[3]); 4] };
                    batch.blend = Some(false);
                    batch.quads.push((q, -1.0, -1.0));
                }
            }
        }
        self.flush_sprites(&tgt, &mut batch);
        self.draw_sprites(&tgt);
        rt
    }

    /// Queue the sprites waiting in `batch` as one draw and empty it.
    fn flush_sprites(&mut self, _tgt: &Tgt, batch: &mut SpriteBatch) {
        if batch.quads.is_empty() {
            batch.slots.clear();
            batch.blend = None;
            return;
        }
        let first = self.sprite_verts.len() / 8;
        let v = &mut self.sprite_verts;
        v.reserve(batch.quads.len() * 48);
        for (q, ts, ta) in &batch.quads {
            for &i in &[0usize, 1, 2, 0, 2, 3] {
                v.extend_from_slice(&[q.pos[i].0 as f32, q.pos[i].1 as f32, q.uv[i].0, q.uv[i].1, q.uv2[i].0, q.uv2[i].1, *ts, *ta]);
            }
        }
        self.sprite_draws.push((first, batch.quads.len() * 6, std::mem::take(&mut batch.slots), batch.blend == Some(true)));
        batch.quads.clear();
        batch.blend = None;
    }

    /// Send the queued sprite draws of one surface: their vertices in one
    /// upload, then a draw per batch.
    fn draw_sprites(&mut self, tgt: &Tgt) {
        if self.sprite_draws.is_empty() {
            return;
        }
        let view = self.sprite.loc("view");
        let id = self.sprite.id;
        self.bind_target(tgt, id, view);
        let draws = std::mem::take(&mut self.sprite_draws);
        unsafe {
            glBindVertexArray(self.vao);
            glBindBuffer(GL_ARRAY_BUFFER, self.vbo);
            let v = &self.sprite_verts;
            glBufferData(GL_ARRAY_BUFFER, (v.len() * 4) as _, v.as_ptr() as *const _, GL_STREAM_DRAW);
            for (i, off) in [(0u32, 0usize), (1, 2), (2, 4), (3, 6)] {
                glEnableVertexAttribArray(i);
                glVertexAttribPointer(i, 2, GL_FLOAT, GL_FALSE as u8, 32, (off * 4) as *const _);
            }
            // textures stay bound to their units between draws; the way a
            // texture is sampled is its own (not its unit's)
            let mut bound: [GLuint; SPRITE_SLOTS] = [0; SPRITE_SLOTS];
            let mut filter: HashMap<GLuint, bool> = HashMap::default();
            let mut blend = None;
            for (first, count, slots, over) in &draws {
                for (i, &(t, linear)) in slots.iter().enumerate() {
                    if bound[i] != t {
                        glActiveTexture(GL_TEXTURE0 + i as u32);
                        glBindTexture(GL_TEXTURE_2D, t);
                        bound[i] = t;
                    }
                    if filter.get(&t) != Some(&linear) {
                        glActiveTexture(GL_TEXTURE0 + i as u32);
                        let f = if linear { GL_LINEAR } else { GL_NEAREST } as i32;
                        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, f);
                        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, f);
                        filter.insert(t, linear);
                    }
                }
                if blend != Some(*over) {
                    Self::set_blend(if *over { Blend::Over } else { Blend::Replace });
                    blend = Some(*over);
                }
                glDrawArrays(GL_TRIANGLES, *first as i32, *count as i32);
                self.n[1] += 1;
            }
            // the other programs' vertices have no slots
            glDisableVertexAttribArray(3);
            glActiveTexture(GL_TEXTURE0);
        }
        self.sprite_verts.clear();
        self.sprite_draws = draws;
        self.sprite_draws.clear();
    }

    /// Children masked by a timeline mask layer.
    #[allow(clippy::too_many_arguments)]
    fn draw_clipped(&mut self, mn: &Node, bounds: &Rect, items: &[Node], inner: &Mat, cx: &CxForm, tgt: &Tgt, t: f64, mask: bool) {
        let mm = inner.mul(&mn.tf.matrix(t));
        let b = mm.transform_rect(bounds);
        let r = IRect::cover(b.x0, b.y0, b.x1, b.y1).intersect(&tgt.clip);
        if r.is_empty() || r.w() > self.max_tex || r.h() > self.max_tex {
            return;
        }
        let lr = self.rt(r.w(), r.h());
        self.clear(&lr, [0.0; 4]);
        let lt = Tgt { fbo: lr.fbo, ox: r.x0, oy: r.y0, w: r.w(), h: r.h(), clip: r };
        for n in items {
            self.draw_node(n, inner, cx, &lt, t, mask);
        }
        let mr = self.rt(r.w(), r.h());
        self.clear(&mr, [0.0; 4]);
        let mt = Tgt { fbo: mr.fbo, ..lt };
        self.draw_node(mn, inner, &CxForm::IDENTITY, &mt, t, true);
        let q = Quad { pos: corners(&Mat::IDENTITY, r.x0 as f64, r.y0 as f64, r.x1 as f64, r.y1 as f64), uv: lr.uv(), uv2: mr.uv() };
        self.quad(tgt, &q, Some((lr.tex, false)), 0, Some(mr.tex), &CxForm::IDENTITY, Blend::Over);
        self.release(lr);
        self.release(mr);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_layer(&mut self, n: &Node, l: &Layer, full: &Mat, inner: &Mat, cx: &CxForm, tgt: &Tgt, t: f64) {
        let (mut ml, mut mt, mut mr, mut mb) = (0.0, 0.0, 0.0, 0.0);
        for f in &l.filters {
            let (a, b, c, d) = f.margins();
            ml += a;
            mt += b;
            mr += c;
            mb += d;
        }
        let (ml, mt, mr, mb) = (ml.ceil() as i32, mt.ceil() as i32, mr.ceil() as i32, mb.ceil() as i32);
        let dev = if n.tf.scroll.is_some() {
            tgt.clip
        } else {
            let moved = full.mul(&l.full.invert());
            let b = moved.transform_rect(&l.reach);
            IRect::cover(b.x0, b.y0, b.x1, b.y1)
        };
        if dev.is_empty() {
            return;
        }
        let area = IRect { x0: dev.x0 - ml, y0: dev.y0 - mt, x1: dev.x1 + mr, y1: dev.y1 + mb };
        // while it slides (it or a parent moving between the game frames),
        // a layer is drawn once whole and moved by the GPU, as leaves are;
        // it is drawn exactly again where it stops
        let still_inside = !n.moving && !l.mask.as_ref().is_some_and(|m| m.moving || m.tf.moving());
        if self.sliding > 0 && still_inside && n.tf.scroll.is_none() && l.mask.is_none() && !area.is_empty() && area.w() <= self.max_tex && area.h() <= self.max_tex {
            self.slide_layer(n, l, inner, cx, tgt, t, area);
            return;
        }
        let limit = IRect { x0: tgt.clip.x0 - mr, y0: tgt.clip.y0 - mb, x1: tgt.clip.x1 + ml, y1: tgt.clip.y1 + mt };
        let r = area.intersect(&limit);
        if r.is_empty() || r.w() > self.max_tex || r.h() > self.max_tex {
            return;
        }
        let cacheable = !n.moving && !l.mask.as_ref().is_some_and(|m| m.moving || m.tf.moving());
        let key = (n.hash, [inner.a.to_bits(), inner.b.to_bits(), inner.c.to_bits(), inner.d.to_bits(), inner.tx.to_bits(), inner.ty.to_bits()], [r.x0, r.y0, r.x1, r.y1]);
        let cached = if cacheable { self.layers.get_mut(&key).map(|c| (c.rt, &mut c.used)) } else { None };
        let rt = match cached {
            Some((rt, used)) => {
                *used = self.frame;
                self.n[3] += 1;
                rt
            }
            None => {
                self.n[2] += 1;
                let tl = crate::clock::ticks();
                let mut rt = self.rt(r.w(), r.h());
                self.clear(&rt, [0.0; 4]);
                let lt = Tgt { fbo: rt.fbo, ox: r.x0, oy: r.y0, w: r.w(), h: r.h(), clip: r };
                self.draw_items(&n.items, inner, &CxForm::IDENTITY, &lt, t, false);
                for f in &l.filters {
                    rt = self.filter(f, rt);
                }
                if let Some(m) = &l.mask {
                    let mrt = self.rt(r.w(), r.h());
                    self.clear(&mrt, [0.0; 4]);
                    let mtg = Tgt { fbo: mrt.fbo, ..lt };
                    let sm = self.stage_m;
                    self.draw_node(m, &sm, &CxForm::IDENTITY, &mtg, t, true);
                    let out = self.rt(r.w(), r.h());
                    let ot = Tgt { fbo: out.fbo, ..lt };
                    let q = Quad { pos: corners(&Mat::IDENTITY, r.x0 as f64, r.y0 as f64, r.x1 as f64, r.y1 as f64), uv: rt.uv(), uv2: mrt.uv() };
                    self.quad(&ot, &q, Some((rt.tex, false)), 0, Some(mrt.tex), &CxForm::IDENTITY, Blend::Replace);
                    self.release(mrt);
                    self.release(rt);
                    rt = out;
                }
                if cacheable {
                    self.layers.insert(key, CachedLayer { rt, used: self.frame, r, at: (inner.tx, inner.ty) });
                }
                self.prof[4] += crate::clock::ticks() - tl;
                rt
            }
        };
        self.composite(tgt, &rt, r, cx, l.blend);
        if !cacheable {
            self.release(rt);
        }
    }

    /// A sliding layer: drawn whole (`area`, device pixels) once for its
    /// matrix without the translation, then placed where it is now.
    #[allow(clippy::too_many_arguments)]
    fn slide_layer(&mut self, n: &Node, l: &Layer, inner: &Mat, cx: &CxForm, tgt: &Tgt, t: f64, area: IRect) {
        // not on screen: nothing to draw
        if area.intersect(&tgt.clip).is_empty() {
            return;
        }
        // the drawing does not depend on where it is (its size may still
        // differ by a pixel with the position's fraction)
        const SLIDE: u64 = 0x5A1D_E000_0000_0001;
        let key = (n.hash ^ SLIDE, [inner.a.to_bits(), inner.b.to_bits(), inner.c.to_bits(), inner.d.to_bits(), 0, 0], [0; 4]);
        let (rt, r, at) = match self.layers.get_mut(&key) {
            Some(c) => {
                c.used = self.frame;
                self.n[3] += 1;
                (c.rt, c.r, c.at)
            }
            None => {
                self.n[2] += 1;
                let mut rt = self.rt(area.w(), area.h());
                self.clear(&rt, [0.0; 4]);
                let lt = Tgt { fbo: rt.fbo, ox: area.x0, oy: area.y0, w: area.w(), h: area.h(), clip: area };
                self.draw_items(&n.items, inner, &CxForm::IDENTITY, &lt, t, false);
                for f in &l.filters {
                    rt = self.filter(f, rt);
                }
                // it is sampled between pixels: the texels just past it
                // (a reused surface's old content) must be clear
                unsafe {
                    glBindFramebuffer(GL_FRAMEBUFFER, rt.fbo);
                    glEnable(GL_SCISSOR_TEST);
                    glClearColor(0.0, 0.0, 0.0, 0.0);
                    if rt.w < rt.tw {
                        glScissor(rt.w, 0, 1, (rt.h + 1).min(rt.th));
                        glClear(GL_COLOR_BUFFER_BIT);
                    }
                    if rt.h < rt.th {
                        glScissor(0, rt.h, (rt.w + 1).min(rt.tw), 1);
                        glClear(GL_COLOR_BUFFER_BIT);
                    }
                }
                let at = (inner.tx, inner.ty);
                self.layers.insert(key, CachedLayer { rt, used: self.frame, r: area, at });
                (rt, area, at)
            }
        };
        let (dx, dy) = (inner.tx - at.0, inner.ty - at.1);
        if l.blend > B_LAYER {
            // blending with what is under it: at whole pixels
            let (ix, iy) = (dx.round() as i32, dy.round() as i32);
            let moved = IRect { x0: r.x0 + ix, y0: r.y0 + iy, x1: r.x1 + ix, y1: r.y1 + iy };
            self.composite(tgt, &rt, moved, cx, l.blend);
            return;
        }
        let whole = dx == dx.round() && dy == dy.round();
        let q = Quad { pos: corners(&Mat::IDENTITY, r.x0 as f64 + dx, r.y0 as f64 + dy, r.x1 as f64 + dx, r.y1 as f64 + dy), uv: rt.uv(), uv2: UV };
        self.quad(tgt, &q, Some((rt.tex, !whole)), 0, None, cx, Blend::Over);
    }

    /// Put a layer (covering device rectangle r) onto the target.
    fn composite(&mut self, tgt: &Tgt, rt: &Rt, r: IRect, cx: &CxForm, mode: u8) {
        let q = Quad { pos: corners(&Mat::IDENTITY, r.x0 as f64, r.y0 as f64, r.x1 as f64, r.y1 as f64), uv: rt.uv(), uv2: UV };
        if mode <= B_LAYER {
            self.quad(tgt, &q, Some((rt.tex, false)), 0, None, cx, Blend::Over);
            return;
        }
        // the backdrop under the layer, copied out
        let c = r.intersect(&tgt.clip).intersect(&IRect { x0: tgt.ox, y0: tgt.oy, x1: tgt.ox + tgt.w, y1: tgt.oy + tgt.h });
        if c.is_empty() {
            return;
        }
        let back = self.rt(c.w(), c.h());
        unsafe {
            glDisable(GL_SCISSOR_TEST);
            glBindFramebuffer(GL_READ_FRAMEBUFFER, tgt.fbo);
            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, back.fbo);
            let (x, y) = (c.x0 - tgt.ox, c.y0 - tgt.oy);
            glBlitFramebuffer(x, y, x + c.w(), y + c.h(), 0, 0, c.w(), c.h(), GL_COLOR_BUFFER_BIT, GL_NEAREST);
        }
        let mut tg = *tgt;
        tg.clip = c;
        // layer coordinates and backdrop coordinates of the corners of c
        let lu = |x: i32, y: i32| ((x - r.x0) as f32 / rt.tw as f32, (y - r.y0) as f32 / rt.th as f32);
        let bu = |x: i32, y: i32| ((x - c.x0) as f32 / back.tw as f32, (y - c.y0) as f32 / back.th as f32);
        let q = Quad {
            pos: corners(&Mat::IDENTITY, c.x0 as f64, c.y0 as f64, c.x1 as f64, c.y1 as f64),
            uv: [lu(c.x0, c.y0), lu(c.x1, c.y0), lu(c.x1, c.y1), lu(c.x0, c.y1)],
            uv2: [bu(c.x0, c.y0), bu(c.x1, c.y0), bu(c.x1, c.y1), bu(c.x0, c.y1)],
        };
        let view = self.blend.loc("view");
        let id = self.blend.id;
        self.bind_target(&tg, id, view);
        unsafe {
            let p = &mut self.blend;
            Self::bind_tex(0, rt.tex, false);
            Self::bind_tex(1, back.tex, false);
            glUniform1i(p.loc("tex"), 0);
            glUniform1i(p.loc("dtex"), 1);
            glUniform1i(p.loc("atex"), 2);
            glUniform1i(p.loc("masked"), 0);
            glUniform1i(p.loc("blend"), mode as i32);
            cx_uniforms(p, cx);
        }
        Self::set_blend(Blend::Replace);
        self.emit(&q);
        self.release(back);
    }

    // -------------------------------------------------------------- filters

    /// A full-surface pass of program `which` from `src` into a new surface.
    fn pass(&mut self, src: &Rt, which: u8, setup: &dyn Fn(&mut Prog)) -> Rt {
        let t0 = crate::clock::ticks();
        let r = self.pass_(src, which, setup);
        self.prof[1] += crate::clock::ticks() - t0;
        r
    }

    fn pass_(&mut self, src: &Rt, which: u8, setup: &dyn Fn(&mut Prog)) -> Rt {
        self.n[4] += 1;
        let out = self.rt(src.w, src.h);
        let p = match which {
            0 => &mut self.boxp,
            1 => &mut self.shadow,
            2 => &mut self.bevel,
            _ => &mut self.cmat,
        };
        unsafe {
            glBindFramebuffer(GL_FRAMEBUFFER, out.fbo);
            glViewport(0, 0, src.w, src.h);
            glDisable(GL_SCISSOR_TEST);
            glDisable(GL_BLEND);
            glUseProgram(p.id);
            glUniform4f(p.loc("view"), 0.0, 0.0, src.w as f32, src.h as f32);
            glUniform2i(p.loc("lim"), src.w, src.h);
            glActiveTexture(GL_TEXTURE0);
            glBindTexture(GL_TEXTURE_2D, src.tex);
            glUniform1i(p.loc("tex"), 0);
            setup(p);
        }
        let (w, h) = (src.w as f64, src.h as f64);
        let q = self.timing.then(|| {
            let q = self.free_queries.pop().unwrap_or_else(|| {
                let mut q = 0;
                unsafe { glGenQueries(1, &mut q) };
                q
            });
            unsafe { glBeginQuery(GL_TIME_ELAPSED, q) };
            q
        });
        self.emit(&Quad { pos: [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)], uv: UV, uv2: UV });
        if let Some(q) = q {
            unsafe { glEndQuery(GL_TIME_ELAPSED) };
            self.queries.push((q, which));
        }
        out
    }

    /// Box-blur a surface (all channels); the source is kept.
    fn blur(&mut self, src: &Rt, bx: f64, by: f64, q: u32, premul: bool) -> Rt {
        let mut cur: Option<Rt> = None;
        let passes: Vec<(f64, (i32, i32))> = (0..q).flat_map(|_| [(bx.min(255.0), (1, 0)), (by.min(255.0), (0, 1))]).filter(|(s, _)| *s > 1.0).collect();
        let n = passes.len();
        for (i, (size, dir)) in passes.into_iter().enumerate() {
            let from = cur.unwrap_or(*src);
            let last = premul && i + 1 == n;
            self.taps += (from.w as f64 * from.h as f64) * size.ceil() / 1e6;
            let out = self.pass(&from, 0, &|p| unsafe {
                glUniform2i(p.loc("dir"), dir.0, dir.1);
                glUniform1f(p.loc("size"), size as f32);
                glUniform1i(p.loc("premul_out"), last as i32);
            });
            if let Some(c) = cur {
                self.release(c);
            }
            cur = Some(out);
        }
        match cur {
            Some(c) => c,
            None => {
                // nothing to blur: a copy
                let out = self.rt(src.w, src.h);
                unsafe {
                    glDisable(GL_SCISSOR_TEST);
                    glBindFramebuffer(GL_READ_FRAMEBUFFER, src.fbo);
                    glBindFramebuffer(GL_DRAW_FRAMEBUFFER, out.fbo);
                    glBlitFramebuffer(0, 0, src.w, src.h, 0, 0, src.w, src.h, GL_COLOR_BUFFER_BIT, GL_NEAREST);
                }
                out
            }
        }
    }

    /// Apply a filter: the result replaces `rt`.
    fn filter(&mut self, f: &Filter, rt: Rt) -> Rt {
        match *f {
            Filter::Blur { bx, by, q } => {
                if q == 0 || (bx <= 1.0 && by <= 1.0) {
                    return rt;
                }
                let out = self.blur(&rt, bx, by, q, true);
                self.release(rt);
                out
            }
            Filter::Shadow { color, bx, by, strength, q, inner, knockout, composite, dx, dy } => {
                let b = self.blur(&rt, bx, by, q, false);
                let col = [((color >> 16) & 0xFF) as f32 / 255.0, ((color >> 8) & 0xFF) as f32 / 255.0, (color & 0xFF) as f32 / 255.0, 1.0];
                let ca = (color >> 24) as f32 / 255.0;
                let (ox, oy) = (dx.round() as i32, dy.round() as i32);
                let btex = b.tex;
                let out = self.pass(&rt, 1, &|p| unsafe {
                    glActiveTexture(GL_TEXTURE0 + 1);
                    glBindTexture(GL_TEXTURE_2D, btex);
                    glUniform1i(p.loc("btex"), 1);
                    glUniform2i(p.loc("off"), ox, oy);
                    glUniform4f(p.loc("col"), col[0], col[1], col[2], col[3]);
                    glUniform1f(p.loc("ca"), ca);
                    glUniform1f(p.loc("st"), strength as f32);
                    glUniform1i(p.loc("inner"), inner as i32);
                    glUniform1i(p.loc("knockout"), knockout as i32);
                    glUniform1i(p.loc("comp"), composite as i32);
                });
                self.release(b);
                self.release(rt);
                out
            }
            Filter::Bevel { hi, sh, bx, by, strength, q, kind, knockout, dx, dy } => {
                let b = self.blur(&rt, bx, by, q, false);
                let c4 = |c: u32| [((c >> 16) & 0xFF) as f32 / 255.0, ((c >> 8) & 0xFF) as f32 / 255.0, (c & 0xFF) as f32 / 255.0, (c >> 24) as f32 / 255.0];
                let (hc, sc) = (c4(hi), c4(sh));
                let (ox, oy) = (dx.round() as i32, dy.round() as i32);
                let btex = b.tex;
                let out = self.pass(&rt, 2, &|p| unsafe {
                    glActiveTexture(GL_TEXTURE0 + 1);
                    glBindTexture(GL_TEXTURE_2D, btex);
                    glUniform1i(p.loc("btex"), 1);
                    glUniform2i(p.loc("off"), ox, oy);
                    glUniform4f(p.loc("hc"), hc[0], hc[1], hc[2], hc[3]);
                    glUniform4f(p.loc("sc"), sc[0], sc[1], sc[2], sc[3]);
                    glUniform1f(p.loc("st"), strength as f32);
                    glUniform1i(p.loc("kind"), kind as i32);
                    glUniform1i(p.loc("knockout"), knockout as i32);
                });
                self.release(b);
                self.release(rt);
                out
            }
            Filter::Matrix(m) => {
                // GLSL matrices are column-major: column c holds input c's weights
                let mut cols = [0f32; 16];
                for r in 0..4 {
                    for c in 0..4 {
                        cols[c * 4 + r] = m[r * 5 + c];
                    }
                }
                let add = [m[4], m[9], m[14], m[19]];
                let out = self.pass(&rt, 3, &|p| unsafe {
                    glUniformMatrix4fv(p.loc("m"), 1, GL_FALSE as u8, cols.as_ptr());
                    glUniform4f(p.loc("add"), add[0], add[1], add[2], add[3]);
                });
                self.release(rt);
                out
            }
        }
    }
}

// ------------------------------------------------------------------ vector drawings

/// Gradients in one batch at most (rows of the color table).
const MAX_LUT_ROWS: usize = 1024;

/// A vector drawing to fill into a new texture `id` of `w` x `h`, covering
/// device pixels from `origin`.
struct VJob {
    id: TexId,
    origin: (i32, i32),
    w: i32,
    h: i32,
    paths: Vec<GPath>,
}

/// Consecutive paths drawn as one: their fan triangles, cover quad and how
/// they are painted.
struct Group<'a> {
    fan: (i32, i32),
    cover: i32,
    rule: crate::render::raster::Rule,
    paint: &'a GPaint,
    clip: IRect,
    /// the gradient's row in the color table
    lut_row: i32,
}

/// A part of a job's texture (at most a tile) and where it is filled: page
/// `page` of the multisampled surface at (px, py).
struct Piece {
    job: usize,
    tx: i32,
    ty: i32,
    w: i32,
    h: i32,
    page: usize,
    px: i32,
    py: i32,
}

impl Gpu {
    /// The multisampled surface for filling vector drawings.
    fn ms(&mut self) -> GLuint {
        if let Some(m) = &self.vec.ms {
            return m.fbo;
        }
        unsafe {
            let (mut fbo, mut color, mut stencil) = (0, 0, 0);
            glGenRenderbuffers(1, &mut color);
            glBindRenderbuffer(GL_RENDERBUFFER, color);
            glRenderbufferStorageMultisample(GL_RENDERBUFFER, self.vec.samples, GL_RGBA8, VEC_TILE, VEC_TILE);
            glGenRenderbuffers(1, &mut stencil);
            glBindRenderbuffer(GL_RENDERBUFFER, stencil);
            glRenderbufferStorageMultisample(GL_RENDERBUFFER, self.vec.samples, GL_DEPTH24_STENCIL8_, VEC_TILE, VEC_TILE);
            glGenFramebuffers(1, &mut fbo);
            glBindFramebuffer(GL_FRAMEBUFFER, fbo);
            glFramebufferRenderbuffer(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_RENDERBUFFER, color);
            glFramebufferRenderbuffer(GL_FRAMEBUFFER, GL_DEPTH_STENCIL_ATTACHMENT_, GL_RENDERBUFFER, stencil);
            let st = glCheckFramebufferStatus(GL_FRAMEBUFFER);
            if st != GL_FRAMEBUFFER_COMPLETE {
                eprintln!("[gpu] vector surface incomplete ({st:#x}, {} samples)", self.vec.samples);
            }
            let mut rt = 0;
            glGenTextures(1, &mut rt);
            glBindTexture(GL_TEXTURE_2D, rt);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
            glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8 as i32, VEC_TILE, VEC_TILE, 0, GL_RGBA, GL_UNSIGNED_BYTE, std::ptr::null());
            glBindFramebuffer(GL_FRAMEBUFFER, self.vec.resolve);
            glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, rt, 0);
            self.vec.resolve_tex = rt;
            self.vec.ms = Some(Ms { fbo });
            fbo
        }
    }

    /// Fill vector drawings into new textures, all together: each path's
    /// outline is drawn as a triangle fan into the stencil (counting
    /// windings), then a quad over it paints where the fill rule says it
    /// is inside; 16 samples a pixel give the edges their coverage. The
    /// drawings (cut into tiles when large) are packed side by side into
    /// pages of the multisampled surface, so a page is cleared and resolved
    /// once for all of them; one vertex buffer and one gradient table serve
    /// the whole batch.
    fn fill_vectors(&mut self, jobs: &[VJob]) {
        use crate::render::raster::Rule;
        let c0 = miniquad::date::now();
        let texs: Vec<GLuint> = jobs
            .iter()
            .map(|j| unsafe {
                if let Some(old) = self.textures.remove(&j.id) {
                    glDeleteTextures(1, &old.id);
                }
                if j.w <= 0 || j.h <= 0 {
                    return 0;
                }
                let mut t = 0;
                glGenTextures(1, &mut t);
                glBindTexture(GL_TEXTURE_2D, t);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_BORDER_ as i32);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_BORDER_ as i32);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
                glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8 as i32, j.w, j.h, 0, GL_RGBA, GL_UNSIGNED_BYTE, std::ptr::null());
                self.textures.insert(j.id, Tex { id: t, w: 0, h: 0 });
                t
            })
            .collect();
        let c1 = miniquad::date::now();
        // vertices: each group's fan, then its cover quad
        let mut v: Vec<f32> = Vec::new();
        let mut groups: Vec<Group> = Vec::new();
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::with_capacity(jobs.len());
        let mut luts: Vec<u32> = Vec::new();
        for (k, j) in jobs.iter().enumerate() {
            let g0 = groups.len();
            if texs[k] != 0 {
                let mut bounds = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
                let mut start = 0i32;
                let mut anchor = (0.0f32, 0.0f32);
                let close = |v: &mut Vec<f32>, g: &mut Group, b: (f32, f32, f32, f32), start: i32| {
                    let n = (v.len() / 2) as i32;
                    g.fan = (start, n - start);
                    g.cover = n;
                    let (x0, y0, x1, y1) = (b.0.floor() - 1.0, b.1.floor() - 1.0, b.2.ceil() + 1.0, b.3.ceil() + 1.0);
                    v.extend_from_slice(&[x0, y0, x1, y0, x1, y1, x0, y0, x1, y1, x0, y1]);
                };
                for p in &j.paths {
                    if p.lines.is_empty() || p.clip.is_empty() {
                        continue;
                    }
                    // paths of one solid color, rule and clip in a row
                    // (glyphs of a text) are filled together
                    let joins = groups.len() > g0
                        && groups.last().is_some_and(|g| {
                            g.rule == p.rule && g.clip == p.clip && matches!((g.paint, &p.paint), (GPaint::Solid(a), GPaint::Solid(b)) if a == b) && p.rule == Rule::NonZero
                        });
                    if !joins {
                        if groups.len() > g0 {
                            close(&mut v, groups.last_mut().unwrap(), bounds, start);
                        }
                        bounds = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
                        start = (v.len() / 2) as i32;
                        anchor = (p.lines[0].x0, p.lines[0].y0);
                        let lut_row = match &p.paint {
                            GPaint::Gradient { lut, .. } => {
                                luts.extend_from_slice(&lut[..]);
                                (luts.len() / 256 - 1) as i32
                            }
                            _ => 0,
                        };
                        groups.push(Group { fan: (0, 0), cover: 0, rule: p.rule, paint: &p.paint, clip: p.clip, lut_row });
                    }
                    for l in &p.lines {
                        v.extend_from_slice(&[anchor.0, anchor.1, l.x0, l.y0, l.x1, l.y1]);
                        bounds = (bounds.0.min(l.x0.min(l.x1)), bounds.1.min(l.y0.min(l.y1)), bounds.2.max(l.x0.max(l.x1)), bounds.3.max(l.y0.max(l.y1)));
                    }
                    bounds = (bounds.0.min(anchor.0), bounds.1.min(anchor.1), bounds.2.max(anchor.0), bounds.3.max(anchor.1));
                }
                if groups.len() > g0 {
                    close(&mut v, groups.last_mut().unwrap(), bounds, start);
                }
            }
            ranges.push(g0..groups.len());
        }
        // the pieces, tallest first, in rows across the pages
        let mut pieces: Vec<Piece> = Vec::new();
        for (k, j) in jobs.iter().enumerate() {
            if texs[k] == 0 {
                continue;
            }
            for ty in (0..j.h).step_by(VEC_TILE as usize) {
                for tx in (0..j.w).step_by(VEC_TILE as usize) {
                    pieces.push(Piece { job: k, tx, ty, w: (j.w - tx).min(VEC_TILE), h: (j.h - ty).min(VEC_TILE), page: 0, px: 0, py: 0 });
                }
            }
        }
        pieces.sort_by_key(|p| std::cmp::Reverse((p.h, p.w)));
        let (mut page, mut x, mut y, mut row_h) = (0usize, 0, 0, 0);
        for p in &mut pieces {
            if x + p.w > VEC_TILE {
                (x, y, row_h) = (0, y + row_h, 0);
            }
            if y + p.h > VEC_TILE {
                (page, x, y, row_h) = (page + 1, 0, 0, 0);
            }
            (p.page, p.px, p.py) = (page, x, y);
            x += p.w;
            row_h = row_h.max(p.h);
        }
        let ms = self.ms();
        unsafe {
            glBindVertexArray(self.vec.vao);
            glBindBuffer(GL_ARRAY_BUFFER, self.vec.vbo);
            glBufferData(GL_ARRAY_BUFFER, (v.len() * 4).max(4) as _, if v.is_empty() { std::ptr::null() } else { v.as_ptr() as *const _ }, GL_STREAM_DRAW);
            glDisable(GL_DEPTH_TEST);
            glDisable(GL_CULL_FACE);
            glActiveTexture(GL_TEXTURE0 + 2);
            glBindTexture(GL_TEXTURE_2D, self.vec.lut);
            if !luts.is_empty() {
                let rows = (luts.len() / 256) as i32;
                glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
                if rows > self.vec.lut_rows {
                    self.vec.lut_rows = (rows as u32).next_power_of_two() as i32;
                    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8 as i32, 256, self.vec.lut_rows, 0, GL_RGBA, GL_UNSIGNED_BYTE, std::ptr::null());
                }
                glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, 256, rows, GL_BGRA, GL_UNSIGNED_BYTE, luts.as_ptr() as *const _);
            }
            glActiveTexture(GL_TEXTURE0);
        }
        let c2 = miniquad::date::now();
        let copy = super::glextra::copy_tex_sub_image_2d();
        let mut i = 0;
        while i < pieces.len() {
            let page = pieces[i].page;
            let n = pieces[i..].iter().take_while(|p| p.page == page).count();
            let on = &pieces[i..i + n];
            i += n;
            let ew = on.iter().map(|p| p.px + p.w).max().unwrap_or(0);
            let eh = on.iter().map(|p| p.py + p.h).max().unwrap_or(0);
            unsafe {
                glBindFramebuffer(GL_FRAMEBUFFER, ms);
                glViewport(0, 0, VEC_TILE, VEC_TILE);
                // only the part of the surface this page uses
                glEnable(GL_SCISSOR_TEST);
                glScissor(0, 0, ew, eh);
                glColorMask(1, 1, 1, 1);
                glStencilMaskSeparate(GL_FRONT_AND_BACK, 0xFF);
                glClearColor(0.0, 0.0, 0.0, 0.0);
                glClearStencil(0);
                glClear(GL_COLOR_BUFFER_BIT | GL_STENCIL_BUFFER_BIT);
                glEnable(GL_STENCIL_TEST);
            }
            self.vec_stats.0 += 1;
            self.vec_stats.1 += (ew * eh) as u64;
            for p in on {
                let j = &jobs[p.job];
                let dev = IRect { x0: j.origin.0 + p.tx, y0: j.origin.1 + p.ty, x1: j.origin.0 + p.tx + p.w, y1: j.origin.1 + p.ty + p.h };
                let view = (dev.x0 - p.px, dev.y0 - p.py);
                for g in &groups[ranges[p.job].clone()] {
                    let c = g.clip.intersect(&dev);
                    if c.is_empty() || g.fan.1 == 0 {
                        continue;
                    }
                    self.vec_stats.2 += 1;
                    self.fill_group(g, view, &c);
                }
            }
            unsafe {
                glDisable(GL_STENCIL_TEST);
                glDisable(GL_SCISSOR_TEST);
                // resolved once, then each piece copied out
                glBindFramebuffer(GL_READ_FRAMEBUFFER, ms);
                glBindFramebuffer(GL_DRAW_FRAMEBUFFER, self.vec.resolve);
                glBlitFramebuffer(0, 0, ew, eh, 0, 0, ew, eh, GL_COLOR_BUFFER_BIT, GL_NEAREST);
                glBindFramebuffer(GL_READ_FRAMEBUFFER, self.vec.resolve);
                for p in on {
                    let tex = texs[p.job];
                    match copy {
                        // without attaching the texture to a framebuffer
                        // (that costs the driver more than the drawing)
                        Some(copy) => {
                            glActiveTexture(GL_TEXTURE0);
                            glBindTexture(GL_TEXTURE_2D, tex);
                            copy(GL_TEXTURE_2D, 0, p.tx, p.ty, p.px, p.py, p.w, p.h);
                        }
                        None => {
                            glBindFramebuffer(GL_DRAW_FRAMEBUFFER, self.vec.attach);
                            glFramebufferTexture2D(GL_DRAW_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0);
                            glBlitFramebuffer(p.px, p.py, p.px + p.w, p.py + p.h, p.tx, p.ty, p.tx + p.w, p.ty + p.h, GL_COLOR_BUFFER_BIT, GL_NEAREST);
                        }
                    }
                }
            }
        }
        unsafe {
            glBindFramebuffer(GL_FRAMEBUFFER, 0);
            glBindVertexArray(0);
            glColorMask(1, 1, 1, 1);
        }
        let c3 = miniquad::date::now();
        self.vec_times[0] += c1 - c0;
        self.vec_times[1] += c2 - c1;
        self.vec_times[2] += c3 - c2;
        self.n[0] += jobs.len() as u32;
    }

    /// Stencil, then cover, one group within `c` (device pixels); device
    /// pixel (x, y) is at (x, y) - `view` in the page.
    fn fill_group(&mut self, g: &Group, view: (i32, i32), c: &IRect) {
        use crate::render::raster::Rule;
        let even_odd = g.rule == Rule::EvenOdd;
        let bmp = match g.paint {
            GPaint::Bitmap { tex, .. } => match self.textures.get(tex) {
                Some(t) => Some(t.id),
                None => return,
            },
            _ => None,
        };
        let (vx, vy) = (view.0 as f32, view.1 as f32);
        unsafe {
            glScissor(c.x0 - view.0, c.y0 - view.1, c.w(), c.h());
            // the outline's windings into the stencil
            let sp = &mut self.vec.stencil;
            glUseProgram(sp.id);
            glUniform4f(sp.loc("view"), vx, vy, VEC_TILE as f32, VEC_TILE as f32);
            glColorMask(0, 0, 0, 0);
            glDisable(GL_BLEND);
            glStencilFuncSeparate(GL_FRONT_AND_BACK, GL_ALWAYS, 0, 0xFF);
            if even_odd {
                glStencilMaskSeparate(GL_FRONT_AND_BACK, 0x01);
                glStencilOpSeparate(GL_FRONT_AND_BACK, GL_KEEP, GL_KEEP, GL_INVERT);
            } else {
                glStencilMaskSeparate(GL_FRONT_AND_BACK, 0xFF);
                glStencilOpSeparate(GL_FRONT, GL_KEEP, GL_KEEP, GL_INCR_WRAP);
                glStencilOpSeparate(GL_BACK, GL_KEEP, GL_KEEP, GL_DECR_WRAP);
            }
            glDrawArrays(GL_TRIANGLES, g.fan.0, g.fan.1);
            // paint where it is inside, clearing the stencil behind
            glColorMask(1, 1, 1, 1);
            glEnable(GL_BLEND);
            glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
            glStencilMaskSeparate(GL_FRONT_AND_BACK, 0xFF);
            glStencilFuncSeparate(GL_FRONT_AND_BACK, GL_NOTEQUAL, 0, if even_odd { 0x01 } else { 0xFF });
            glStencilOpSeparate(GL_FRONT_AND_BACK, GL_ZERO, GL_ZERO, GL_ZERO);
        }
        let cp = &mut self.vec.cover;
        unsafe {
            glUseProgram(cp.id);
            glUniform4f(cp.loc("view"), vx, vy, VEC_TILE as f32, VEC_TILE as f32);
            let inv = |cp: &mut Prog, m: &Mat| {
                glUniform3f(cp.loc("ix"), m.a as f32, m.c as f32, m.tx as f32);
                glUniform3f(cp.loc("iy"), m.b as f32, m.d as f32, m.ty as f32);
            };
            match g.paint {
                GPaint::Solid(col) => {
                    let c = rgba(*col);
                    glUniform1i(cp.loc("kind"), 0);
                    glUniform4f(cp.loc("color"), c[0], c[1], c[2], c[3]);
                }
                GPaint::Gradient { inv: m, radial, focal, spread, .. } => {
                    glUniform1i(cp.loc("kind"), 1);
                    inv(cp, m);
                    glUniform1i(cp.loc("radial"), *radial as i32);
                    glUniform1f(cp.loc("focal"), *focal as f32);
                    glUniform1i(cp.loc("spread"), *spread as i32);
                    // the table is bound to unit 2 for the whole batch
                    glUniform1i(cp.loc("lut"), 2);
                    glUniform1i(cp.loc("lut_row"), g.lut_row);
                }
                GPaint::Bitmap { tw, th, inv: m, repeat, smooth, lanczos, shrink, .. } => {
                    glUniform1i(cp.loc("kind"), 2);
                    inv(cp, m);
                    glActiveTexture(GL_TEXTURE0 + 3);
                    glBindTexture(GL_TEXTURE_2D, bmp.unwrap_or(0));
                    glUniform1i(cp.loc("bmp"), 3);
                    glUniform2i(cp.loc("bsize"), *tw as i32, *th as i32);
                    glUniform1i(cp.loc("repeat"), *repeat as i32);
                    glUniform1i(cp.loc("smooth_"), if *shrink { 3 } else if *lanczos { 2 } else { *smooth as i32 });
                    glActiveTexture(GL_TEXTURE0);
                }
            }
            glDrawArrays(GL_TRIANGLES, g.cover, 6);
        }
        self.n[1] += 2;
    }
}
