//! The game window. The game runs on a thread of its own: it boots, runs
//! its frames at its own rate and draws each new frame at the window's
//! resolution. The window's thread shows the newest frame through OpenGL,
//! draws the cursor and passes input on, so the window and the cursor stay
//! smooth while a frame takes long (loading, starting a field).

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use miniquad::*;

use crate::flash::{display, input::Input};
use crate::gc::Val;
use crate::render;
use crate::settings;

/// The window's WM_CLASS on X11.
pub const WM_CLASS: &str = "Gemcraft-CS-Remastered";

/// The size of the window the first time, and of "Set default game window
/// size" in the game's options.
pub const DEFAULT_SIZE: (i32, i32) = (1632, 918);

/// How long a new size has to last to be the window's own (seconds): the
/// size of a maximized window may come before the news that it is maximized.
const SETTLED: f64 = 0.5;

pub struct WindowOptions {
    pub width: i32,
    pub height: i32,
    /// start maximized (`width` x `height` is the size when it is not)
    pub maximized: bool,
    pub fullscreen: bool,
    pub scale_mode: render::ScaleMode,
}

const VERTEX: &str = r#"#version 100
attribute vec2 in_pos;
attribute vec2 in_uv;
varying lowp vec2 uv;
void main() {
    gl_Position = vec4(in_pos, 0.0, 1.0);
    uv = in_uv;
}
"#;

// frames are 0xAARRGGBB words, so the bytes arrive as B, G, R, A
const FRAGMENT: &str = r#"#version 100
varying lowp vec2 uv;
uniform sampler2D tex;
void main() {
    gl_FragColor = vec4(texture2D(tex, uv).bgr, 1.0);
}
"#;

// a registered cursor (premultiplied, like frames), placed by `rect`
// (x, y, w, h in clip space)
const CURSOR_VERTEX: &str = r#"#version 100
attribute vec2 in_pos;
attribute vec2 in_uv;
varying lowp vec2 uv;
uniform vec4 rect;
void main() {
    gl_Position = vec4(rect.xy + in_uv * rect.zw, 0.0, 1.0);
    uv = in_uv;
}
"#;

const CURSOR_FRAGMENT: &str = r#"#version 100
varying lowp vec2 uv;
uniform sampler2D tex;
void main() {
    gl_FragColor = texture2D(tex, uv).bgra;
}
"#;

/// The shaders above in the GLSL version the context offers. They are
/// written in GLSL ES 1.00, which a desktop core-profile context accepts only
/// through ARB_ES2_compatibility (NVIDIA always does; other drivers need
/// not), so a desktop context gets them as GLSL 1.30 or later.
fn glsl_for(ctx: &dyn RenderingBackend, vertex: &str, fragment: &str) -> (String, String) {
    let g = ctx.info().glsl_support;
    let version = if g.v330 {
        "330"
    } else if g.v150 {
        "150"
    } else if g.v130 {
        "130"
    } else {
        return (vertex.to_string(), fragment.to_string());
    };
    let head = format!("#version {version}");
    let vs = vertex.replacen("#version 100", &head, 1).replace("attribute ", "in ").replace("varying ", "out ");
    let fs = fragment
        .replacen("#version 100", &format!("{head}\nout vec4 frag_color;"), 1)
        .replace("varying ", "in ")
        .replace("texture2D(", "texture(")
        .replace("gl_FragColor", "frag_color");
    (vs, fs)
}

#[repr(C)]
struct CursorRect {
    rect: [f32; 4],
}

fn now() -> f64 {
    date::now()
}

/// Seconds, for timing parts of a frame: the TSC clock, as the system
/// clock can be slow to read (HPET) and some parts are timed per object.
pub fn hitch_clock() -> f64 {
    crate::clock::now_ms() / 1000.0
}

/// GCCS_HITCHES: print game frames, scene builds and GPU work slower than
/// 8 ms (what makes a visible hitch at high refresh rates).
pub fn hitch(what: &str, frame: u32, ms: f64) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if ms > 8.0 && *ON.get_or_init(|| std::env::var_os("GCCS_HITCHES").is_some()) {
        eprintln!("[hitch] frame {frame}: {what} {ms:.1} ms");
    }
}

/// A screenshot the input script asked for: the path, and the first scene
/// that shows the frame it was asked on.
static SHOT: Mutex<Option<(String, u64)>> = Mutex::new(None);
static SCENES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Save the window's next drawing of the current game state as `path`
/// (GPU renderer; with the software renderer, nothing).
pub fn request_shot(path: String) {
    let next = SCENES.load(std::sync::atomic::Ordering::Relaxed) + 1;
    *SHOT.lock().unwrap() = Some((path, next));
}

/// The GPU texture holding the drawn cursor.
const CURSOR_TEX: render::gpu::TexId = u64::MAX - 1;

// ------------------------------------------------------------------ between the threads

/// What the window tells the game.
enum Msg {
    Input(Input),
    Focus(bool),
    /// the window's size in pixels
    Size(i32, i32),
    ToggleFullscreen,
    /// the window is closing: send Event.EXITING and stop
    Exiting,
    /// the window showed a frame (at about this time, after a vsync)
    Shown(f64),
}

/// The cursor the game wants shown.
#[derive(Clone, Copy, PartialEq)]
enum Pointer {
    Hidden,
    Os(CursorIcon),
    /// the registered cursor whose image was last sent
    Drawn,
}

/// A registered cursor's image (premultiplied, like frames).
struct CursorImage {
    px: Vec<u32>,
    w: u32,
    h: u32,
    hot: (f32, f32),
}

/// What the game tells the window.
struct Out {
    /// the newest frame not yet shown: pixels, width, height
    frame: Option<(Vec<u32>, i32, i32)>,
    /// the newest scene not yet taken (GPU renderer)
    scene: Option<Box<render::gpu::Scene>>,
    fullscreen: bool,
    /// a window size the game asked for (stage.stageWidth, stageHeight)
    resize: Option<(f64, f64)>,
    pointer: Pointer,
    /// a new image for the drawn cursor
    cursor_image: Option<CursorImage>,
    /// the game has stopped, with this exit code
    done: Option<i32>,
}

struct Shared {
    msgs: Mutex<Vec<Msg>>,
    /// wakes the game thread when a message arrives
    wake: Condvar,
    out: Mutex<Out>,
    /// signalled when the game thread stops
    stopped: Condvar,
}

impl Shared {
    fn send(&self, m: Msg) {
        self.msgs.lock().unwrap().push(m);
        self.wake.notify_one();
    }

    /// Ask the game to stop (it gets Event.EXITING) and wait a few seconds
    /// at most. Its exit code.
    fn stop_game(&self) -> i32 {
        if let Some(code) = self.out.lock().unwrap().done {
            return code;
        }
        self.send(Msg::Exiting);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut out = self.out.lock().unwrap();
        while out.done.is_none() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                eprintln!("the game did not stop in time");
                return 0;
            }
            out = self.stopped.wait_timeout(out, left).unwrap().0;
        }
        out.done.unwrap_or(0)
    }
}

// ------------------------------------------------------------------ the game thread

struct Game {
    shared: Arc<Shared>,
    mode: render::ScaleMode,
    size: (i32, i32),
    /// (cursor data object, bitmap, bitmap version) of the image last sent
    cursor_key: Option<(usize, usize, u64)>,
    /// GCCS_WINDOW_STATS: (since, game frames, renderings, ms rendering)
    stats: Option<(f64, u32, u32, f64)>,
    /// GCCS_WINDOW_STATS: ms in game frames this second
    logic_ms: f64,
    /// frames drawn between game frames at the refresh rate (render::interp)
    interp: bool,
    /// when the window last showed a frame, and the time between them
    shown_at: f64,
    refresh: f64,
    /// scenes for the GPU renderer (when the window uses it)
    builder: Option<render::gpu::build::Builder>,
    /// game frames run
    game_frames: u32,
}

impl Game {
    /// Boot, then run frames until the game quits or the window closes.
    fn run(mut self, boot: Box<dyn FnOnce() -> Result<(), String> + Send>) {
        let code = match boot() {
            Ok(()) => self.frames(),
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        };
        let mut out = self.shared.out.lock().unwrap();
        out.done = Some(code);
        self.shared.stopped.notify_all();
    }

    /// Handle the window's messages. Some(exit code) when the game must stop.
    fn messages(&mut self, dirty: &mut bool) -> Option<i32> {
        let msgs = std::mem::take(&mut *self.shared.msgs.lock().unwrap());
        for m in msgs {
            match m {
                Msg::Input(i) => crate::flash::input::push(i),
                Msg::Focus(active) => crate::flash::air::focus_changed(active),
                Msg::Size(w, h) => {
                    self.size = (w, h);
                    let l = crate::swfdata::lib();
                    render::set_output(self.mode, (w as f64 / l.stage_w).min(h as f64 / l.stage_h));
                    *dirty = true;
                }
                Msg::ToggleFullscreen => {
                    let p = display::player();
                    let full = is_fullscreen(p.display_state);
                    p.display_state = crate::vm::vm().str_val(if full { "normal" } else { "fullScreenInteractive" });
                    crate::remaster::fullscreen_changed(!full);
                }
                Msg::Shown(t) => {
                    let dt = t - self.shown_at;
                    // ignore pauses (a hidden window)
                    if dt > 0.0 && dt < 0.1 {
                        self.refresh += (dt - self.refresh) * 0.1;
                    }
                    self.shown_at = t;
                }
                Msg::Exiting => {
                    crate::flash::air::exiting();
                    return Some(display::player().exit_requested.unwrap_or(0));
                }
            }
        }
        None
    }

    /// The frame loop. Its result is the exit code.
    ///
    /// Game frames run at the game's frame rate. With interpolation, the
    /// stage is drawn again whenever the window has shown the last drawing
    /// and something moved, at the screen's refresh rate; each drawing shows
    /// the moment it will be on screen, between the last two game frames.
    fn frames(&mut self) -> i32 {
        use render::interp;
        let mut behind = 0.0;
        let mut last = now();
        let mut dirty = true;
        // the last drawing blended a transform: another one would differ
        let mut moving = false;
        // seconds a drawing takes (running average)
        let mut render_s = 0.004;
        // game frames in a row that made pictures: the game is loading, one
        // step per frame, and nothing is gained by waiting between them.
        // (From the second on: play never does so twice in a row, and must
        // not run faster than it should.)
        let mut loading = 0;
        loop {
            if let Some(code) = self.messages(&mut dirty) {
                return code;
            }
            let t = now();
            let step = 1.0 / display::player().frame_rate.max(1.0);
            // after a stall, run at most a few frames to catch up
            behind = (behind + t - last).min(step * 4.0);
            last = t;
            if loading >= 2 {
                behind = step;
            }
            while behind >= step {
                behind -= step;
                if self.interp {
                    interp::snapshot(display::player().stage);
                }
                let f0 = now();
                self.game_frames += 1;
                // GCCS_FRAME_CLOCK: the game's clock counts frames, as in
                // headless runs, so that (with GCCS_SEED) runs repeat
                // whatever the speed
                if crate::log::env_flag!("GCCS_FRAME_CLOCK") {
                    let rate = display::player().frame_rate.max(1.0);
                    crate::vm::vm().virtual_ms = Some(self.game_frames as f64 * 1000.0 / rate);
                }
                crate::window_script(self.game_frames, self.size);
                crate::fast::state_log(self.game_frames);
                crate::memstats::tick(self.game_frames);
                if crate::frame() {
                    return display::player().exit_requested.unwrap_or(0);
                }
                self.logic_ms += (now() - f0) * 1000.0;
                hitch("game frame", self.game_frames, (now() - f0) * 1000.0);
                dirty = true;
                if let Some(s) = &mut self.stats {
                    s.1 += 1;
                }
                loading = if crate::flash::bitmapdata::made_pictures() { loading + 1 } else { 0 };
                if loading >= 2 {
                    behind = 0.0;
                    break;
                }
                // slow frames (loading): show each one rather than run
                // more of them unseen
                if now() - t > step {
                    behind = 0.0;
                    break;
                }
            }
            // when the game's current state was due
            let state_at = t - behind;
            let (w, h) = self.size;
            if render::gpu::active() {
                if dirty && w > 0 && h > 0 {
                    dirty = false;
                    let t0 = now();
                    let b = self.builder.get_or_insert_with(render::gpu::build::Builder::new);
                    let mut scene = Box::new(b.build((w, h), state_at, step));
                    SCENES.store(scene.serial, std::sync::atomic::Ordering::Relaxed);
                    hitch("scene build", self.game_frames, (now() - t0) * 1000.0);
                    {
                        let mut out = self.shared.out.lock().unwrap();
                        // a scene not taken yet: its texture changes come first
                        if let Some(old) = out.scene.take() {
                            let mut tex = old.tex;
                            tex.append(&mut scene.tex);
                            scene.tex = tex;
                        }
                        out.scene = Some(scene);
                    }
                    if let Some(s) = &mut self.stats {
                        s.2 += 1;
                        s.3 += (now() - t0) * 1000.0;
                    }
                }
            }
            let draw = !render::gpu::active() && w > 0 && h > 0 && if self.interp {
                // draw when the window has taken the last drawing, or will
                // have by the time this one is done (drawing may take longer
                // than a refresh); between game frames, only if it is done
                // before the next one is due
                let n = now();
                let p = self.refresh.max(0.001);
                let next_vsync = self.shown_at + p * ((n - self.shown_at) / p).ceil();
                let free = self.shared.out.lock().unwrap().frame.is_none() || next_vsync < n + render_s;
                free && (dirty || moving && n + render_s < state_at + step)
            } else {
                dirty
            };
            if draw {
                dirty = false;
                let t0 = now();
                let alpha = self.interp.then(|| {
                    // the vsync it will be shown at
                    let p = self.refresh.max(0.001);
                    let ready = t0 + render_s;
                    let at = self.shown_at + p * ((ready - self.shown_at) / p).ceil().max(1.0);
                    (at - state_at) / step
                });
                interp::begin(alpha);
                let px = render::render_frame(w, h);
                interp::end();
                moving = interp::moved();
                let took = now() - t0;
                render_s += (took - render_s) * 0.2;
                if let Some(s) = &mut self.stats {
                    s.2 += 1;
                    s.3 += took * 1000.0;
                }
                self.shared.out.lock().unwrap().frame = Some((px, w, h));
            }
            self.publish_state();
            if let Some((since, frames, drawn, ms)) = &mut self.stats {
                if t - *since >= 1.0 {
                    eprintln!("[window] {w}x{h}: {frames} game frames/s, {drawn} rendered, {:.1} ms per rendering, {:.1} ms per game frame, screen {:.0} Hz", *ms / (*drawn).max(1) as f64, self.logic_ms / (*frames).max(1) as f64, 1.0 / self.refresh);
                    self.logic_ms = 0.0;
                    (*since, *frames, *drawn, *ms) = (t, 0, 0, 0.0);
                }
            }
            // sleep until the next frame is due or a message comes (the
            // window sends one each time it shows a frame)
            let due = step - behind - (now() - last);
            if due > 0.0 && loading < 2 {
                let msgs = self.shared.msgs.lock().unwrap();
                if msgs.is_empty() {
                    drop(self.shared.wake.wait_timeout(msgs, Duration::from_secs_f64(due)).unwrap());
                }
            }
        }
    }

    /// Tell the window the display state and the cursor to show.
    fn publish_state(&mut self) {
        let fullscreen = is_fullscreen(display::player().display_state);
        let (drawn, image) = self.registered_cursor();
        let ms = crate::flash::misc::mouse();
        let pointer = if ms.hidden {
            Pointer::Hidden
        } else if drawn {
            Pointer::Drawn
        } else {
            Pointer::Os(match ms.cursor.as_str() {
                "button" | "hand" => CursorIcon::Pointer,
                "ibeam" => CursorIcon::Text,
                _ => CursorIcon::Default,
            })
        };
        let resize = match display::player().window_size {
            (Some(w), Some(h)) => {
                display::player().window_size = (None, None);
                Some((w, h))
            }
            _ => None,
        };
        let mut out = self.shared.out.lock().unwrap();
        out.fullscreen = fullscreen;
        if resize.is_some() {
            out.resize = resize;
        }
        out.pointer = pointer;
        if image.is_some() {
            out.cursor_image = image;
        }
    }

    /// Is a registered cursor (Mouse.registerCursor) shown, and its image
    /// if it changed since it was last sent.
    fn registered_cursor(&mut self) -> (bool, Option<CursorImage>) {
        let ms = crate::flash::misc::mouse();
        if ms.hidden {
            return (false, None);
        }
        let Some(&data) = ms.registered.get(&ms.cursor) else { return (false, None) };
        let Some(o) = data.as_obj() else { return (false, None) };
        // MouseCursorData: data (Vector.<BitmapData>), hotSpot, frameRate
        let frames = match o.slots.first().and_then(|v| v.as_obj()).map(|v| &v.kind) {
            Some(crate::object::ObjKind::Vector(v)) => v.items.clone(),
            _ => return (false, None),
        };
        let rate = o.slots.get(2).map(|v| v.numv()).unwrap_or(0.0);
        let i = if frames.len() > 1 && rate > 0.0 { (now() * rate) as usize % frames.len() } else { 0 };
        let Some(&bv) = frames.get(i) else { return (false, None) };
        let Ok(b) = crate::flash::bitmapdata::bmp(bv) else { return (false, None) };
        if b.disposed || b.w == 0 || b.h == 0 {
            return (false, None);
        }
        let key = (data.obj_ptr() as usize, bv.obj_ptr() as usize, b.version);
        if self.cursor_key == Some(key) {
            return (true, None);
        }
        self.cursor_key = Some(key);
        let (w, h) = (b.w, b.h);
        let px = b.pixels().clone();
        let hot = crate::flash::geom::point_of(o.slots.get(1).copied().unwrap_or(Val::NULL)).ok().flatten().unwrap_or((0.0, 0.0));
        (true, Some(CursorImage { px, w, h, hot: (hot.0 as f32, hot.1 as f32) }))
    }
}

fn is_fullscreen(state: Val) -> bool {
    crate::conv::to_rust_string(state).is_ok_and(|s| s.starts_with("fullScreen"))
}

// ------------------------------------------------------------------ the window thread

/// The game's cursor drawn over the frame (Mouse.registerCursor).
struct Cursor {
    pipeline: Pipeline,
    bindings: Bindings,
    /// an image was uploaded
    ready: bool,
    size: (u32, u32),
    hot: (f32, f32),
}

/// The game's cursors made into system cursors (crate::oscursor), so they
/// follow the pointer without waiting for drawings.
struct SysCursors {
    /// None: not tried yet; Some(None): the system cannot (draw instead)
    native: Option<Option<crate::oscursor::Native>>,
    /// made so far: (image key, cursor)
    made: Vec<(u64, crate::oscursor::Image)>,
    /// the one for the game's current cursor image
    current: Option<u64>,
    /// the one set on the window
    shown: Option<u64>,
    /// miniquad has cursor requests to carry out first (they would replace
    /// ours): set ours at the next update
    wait: bool,
}

impl SysCursors {
    /// A system cursor for a new image of the game's cursor, made at most
    /// once for each image.
    fn take_image(&mut self, img: &CursorImage) {
        self.current = None;
        if std::env::var_os("GCCS_DRAWN_CURSOR").is_some() {
            return;
        }
        let native = self.native.get_or_insert_with(|| {
            let n = crate::oscursor::Native::new();
            if n.is_none() {
                eprintln!("[window] system cursors unavailable: drawing the game's cursor");
            }
            n
        });
        let Some(native) = native.as_mut() else { return };
        let k = window::dpi_scale();
        let key = {
            use std::hash::{Hash, Hasher};
            let mut h = rustc_hash::FxHasher::default();
            (&img.px, img.w, img.h, img.hot.0.to_bits(), img.hot.1.to_bits(), k.to_bits()).hash(&mut h);
            h.finish()
        };
        if !self.made.iter().any(|m| m.0 == key) {
            let Some(c) = native.make(&img.px, img.w, img.h, img.hot, k) else { return };
            // keep a few (the game switches between a pressed and a
            // released cursor)
            if self.made.len() >= 8 {
                if let Some(i) = self.made.iter().position(|m| Some(m.0) != self.shown) {
                    native.free(self.made.remove(i).1);
                }
            }
            self.made.push((key, c));
        }
        self.current = Some(key);
    }
}

struct App {
    shared: Arc<Shared>,
    cursor: Cursor,
    sys_cursors: SysCursors,
    /// the window's size when not fullscreen, in pixels (as it is opened with)
    windowed: (i32, i32),
    /// when the window took its present size, while that is not yet in
    /// `windowed` or known to be the size of a maximized window
    resized_at: Option<f64>,
    /// maximized, or it was when it became fullscreen
    maximized: bool,
    /// the pointer, in window pixels
    pointer: Option<(f32, f32)>,
    /// what the game wants shown as the cursor
    want_pointer: Pointer,
    /// the system cursor shape shown (None: hidden)
    os_cursor: Option<CursorIcon>,
    ctx: Box<dyn RenderingBackend>,
    pipeline: Pipeline,
    bindings: Bindings,
    /// texture size
    tex_size: (u32, u32),
    /// window size in pixels
    size: (i32, i32),
    /// the GPU in use was printed
    gpu_reported: bool,
    fullscreen: bool,
    /// keyboard modifiers last sent to the game
    mods: (bool, bool, bool),
    /// keys that are down
    held: Vec<KeyCode>,
    /// when the window last got the focus, and whether the Tab that is down
    /// was pressed before that (see key_down_event)
    focused_at: f64,
    old_tab: bool,
    /// GCCS_QUIT_AFTER=seconds: quit after that long (for tests)
    quit_at: Option<f64>,
    /// the GPU renderer, when the window draws with it
    gpu: Option<render::gpu::gl::Gpu>,
    /// when draw() last ran, and the time between refreshes
    last_draw: f64,
    period: f64,
    /// holds drawings to the chosen frame rate, and when this one began
    limiter: crate::pacing::Limiter,
    began: f64,
    refreshes: crate::pacing::Refreshes,
    /// vsync and the kind of fullscreen as they were last set on the window
    vsync: bool,
    exclusive: bool,
    /// GCCS_GPU_SHOT=N:path: save the Nth GPU drawing (for tests)
    shot: Option<(u32, String)>,
    drawn: u32,
    /// the game has stopped (it asked to quit, or the window closed)
    finished: bool,
}

impl App {
    fn new(o: &WindowOptions, shared: Arc<Shared>) -> App {
        let mut ctx = window::new_rendering_backend();
        #[rustfmt::skip]
        let verts: [f32; 16] = [
            -1.0, -1.0, 0.0, 1.0,
             1.0, -1.0, 1.0, 1.0,
             1.0,  1.0, 1.0, 0.0,
            -1.0,  1.0, 0.0, 0.0,
        ];
        let vb = ctx.new_buffer(BufferType::VertexBuffer, BufferUsage::Immutable, BufferSource::slice(&verts));
        let indices: [u16; 6] = [0, 1, 2, 0, 2, 3];
        let ib = ctx.new_buffer(BufferType::IndexBuffer, BufferUsage::Immutable, BufferSource::slice(&indices));
        let tex = ctx.new_texture_from_rgba8(1, 1, &[0, 0, 0, 255]);
        ctx.texture_set_filter(tex, FilterMode::Nearest, MipmapFilterMode::None);
        let (vs, fs) = glsl_for(&*ctx, VERTEX, FRAGMENT);
        let shader = ctx
            .new_shader(
                ShaderSource::Glsl { vertex: &vs, fragment: &fs },
                ShaderMeta { images: vec!["tex".to_string()], uniforms: UniformBlockLayout { uniforms: vec![] } },
            )
            .expect("could not compile the display shader");
        let pipeline = ctx.new_pipeline(
            &[BufferLayout::default()],
            &[VertexAttribute::new("in_pos", VertexFormat::Float2), VertexAttribute::new("in_uv", VertexFormat::Float2)],
            shader,
            PipelineParams::default(),
        );
        let bindings = Bindings { vertex_buffers: vec![vb], index_buffer: ib, images: vec![tex] };
        let ctex = ctx.new_texture_from_rgba8(1, 1, &[0, 0, 0, 0]);
        ctx.texture_set_filter(ctex, FilterMode::Nearest, MipmapFilterMode::None);
        let (cvs, cfs) = glsl_for(&*ctx, CURSOR_VERTEX, CURSOR_FRAGMENT);
        let cshader = ctx
            .new_shader(
                ShaderSource::Glsl { vertex: &cvs, fragment: &cfs },
                ShaderMeta {
                    images: vec!["tex".to_string()],
                    uniforms: UniformBlockLayout { uniforms: vec![UniformDesc::new("rect", UniformType::Float4)] },
                },
            )
            .expect("could not compile the cursor shader");
        let cpipeline = ctx.new_pipeline(
            &[BufferLayout::default()],
            &[VertexAttribute::new("in_pos", VertexFormat::Float2), VertexAttribute::new("in_uv", VertexFormat::Float2)],
            cshader,
            PipelineParams {
                // premultiplied alpha
                color_blend: Some(BlendState::new(Equation::Add, BlendFactor::One, BlendFactor::OneMinusValue(BlendValue::SourceAlpha))),
                ..Default::default()
            },
        );
        let cursor = Cursor {
            pipeline: cpipeline,
            bindings: Bindings { vertex_buffers: vec![vb], index_buffer: ib, images: vec![ctex] },
            ready: false,
            size: (1, 1),
            hot: (0.0, 0.0),
        };
        let (w, h) = window::screen_size();
        let gpu = if render::gpu::wanted() && o.scale_mode == render::ScaleMode::Native {
            match render::gpu::gl::Gpu::new() {
                Ok(g) => {
                    render::gpu::set_active(true, g.max_texture());
                    Some(g)
                }
                Err(e) => {
                    eprintln!("[gpu] drawing on the CPU: {e}");
                    None
                }
            }
        } else {
            None
        };
        let app = App {
            shared,
            windowed: (if o.fullscreen { 0 } else { o.width }, if o.fullscreen { 0 } else { o.height }),
            resized_at: None,
            maximized: o.maximized,
            cursor,
            sys_cursors: SysCursors { native: None, made: Vec::new(), current: None, shown: None, wait: false },
            pointer: None,
            want_pointer: Pointer::Os(CursorIcon::Default),
            os_cursor: Some(CursorIcon::Default),
            ctx,
            pipeline,
            bindings,
            tex_size: (1, 1),
            size: (w as i32, h as i32),
            gpu_reported: false,
            fullscreen: o.fullscreen,
            mods: (false, false, false),
            held: Vec::new(),
            focused_at: now(),
            old_tab: false,
            quit_at: std::env::var("GCCS_QUIT_AFTER").ok().and_then(|v| v.parse::<f64>().ok()).map(|s| now() + s),
            finished: false,
            gpu,
            last_draw: now(),
            period: 1.0 / 60.0,
            limiter: crate::pacing::Limiter::new(),
            began: now(),
            refreshes: crate::pacing::Refreshes::new(),
            vsync: settings::vsync(),
            exclusive: settings::exclusive_fullscreen(),
            shot: std::env::var("GCCS_GPU_SHOT").ok().and_then(|v| {
                let (n, p) = v.split_once(':')?;
                Some((n.parse().ok()?, p.to_string()))
            }),
            drawn: 0,
        };
        window::set_fullscreen_exclusive(app.exclusive);
        if o.maximized && !o.fullscreen {
            window::set_maximized(true);
        }
        app.shared.send(Msg::Size(app.size.0, app.size.1));
        app
    }

    fn send(&self, m: Msg) {
        self.shared.send(m);
    }

    /// Window pixel to stage coordinates, through the letterbox.
    fn to_stage(&self, x: f32, y: f32) -> (f64, f64) {
        let l = crate::swfdata::lib();
        let (ox, oy, fw, fh) = render::frame_layout(self.size.0, self.size.1);
        ((x as f64 - ox as f64) * l.stage_w / fw as f64, (y as f64 - oy as f64) * l.stage_h / fh as f64)
    }

    fn send_mods(&mut self, m: KeyMods) {
        let mods = (m.ctrl, m.alt, m.shift);
        if mods != self.mods {
            self.mods = mods;
            self.send(Msg::Input(Input::Mods { ctrl: m.ctrl, alt: m.alt, shift: m.shift }));
        }
    }

    /// Take what the game has sent: a new frame, the display state and the
    /// cursor. False once the game has stopped.
    fn receive(&mut self) -> bool {
        let (frame, scene, fullscreen, resize, pointer, image, done) = {
            let mut out = self.shared.out.lock().unwrap();
            (out.frame.take(), out.scene.take(), out.fullscreen, out.resize.take(), out.pointer, out.cursor_image.take(), out.done)
        };
        if let (Some(s), Some(g)) = (scene, self.gpu.as_mut()) {
            let t0 = now();
            g.receive(s, t0);
            let (n, px, groups) = std::mem::take(&mut g.vec_stats);
            let vt = std::mem::take(&mut g.vec_times);
            let up = std::mem::take(&mut g.up_stats);
            hitch(&format!("gpu receive ({n} vector pages, {:.1} Mpx, {groups} groups; textures {:.1} ms, vertices {:.1}, filling {:.1}; {} uploads {:.1} Mpx {:.1} ms)", px as f64 / 1e6, vt[0] * 1e3, vt[1] * 1e3, vt[2] * 1e3, up.0, up.1 as f64 / 1e6, vt[3] * 1e3), 0, (now() - t0) * 1000.0);
        }
        if let Some((px, w, h)) = frame {
            let bytes = unsafe { std::slice::from_raw_parts(px.as_ptr() as *const u8, px.len() * 4) };
            let tex = self.bindings.images[0];
            if self.tex_size != (w as u32, h as u32) {
                self.ctx.texture_resize(tex, w as u32, h as u32, Some(bytes));
                self.tex_size = (w as u32, h as u32);
            } else {
                self.ctx.texture_update(tex, bytes);
            }
        }
        if let Some(img) = &image {
            self.sys_cursors.take_image(img);
        }
        if let (Some(img), Some(g)) = (&image, self.gpu.as_mut()) {
            g.set_texture(CURSOR_TEX, img.w, img.h, &img.px);
            self.cursor.size = (img.w, img.h);
            self.cursor.hot = img.hot;
            self.cursor.ready = true;
        } else if let Some(img) = image {
            let bytes = unsafe { std::slice::from_raw_parts(img.px.as_ptr() as *const u8, img.px.len() * 4) };
            let tex = self.cursor.bindings.images[0];
            self.ctx.texture_resize(tex, img.w, img.h, Some(bytes));
            self.cursor.size = (img.w, img.h);
            self.cursor.hot = img.hot;
            self.cursor.ready = true;
        }
        if fullscreen != self.fullscreen {
            self.settle_size(true);
            self.fullscreen = fullscreen;
            window::set_fullscreen(fullscreen);
        }
        if let Some((w, h)) = resize.filter(|_| !self.fullscreen) {
            let px = |v: f64| (v.clamp(64.0, 16384.0) * window::dpi_scale() as f64).round() as u32;
            let l = crate::swfdata::lib();
            // the game's own size stands for the default one
            let (w, h) = if (w, h) == (l.stage_w, l.stage_h) { (DEFAULT_SIZE.0 as u32, DEFAULT_SIZE.1 as u32) } else { (px(w), px(h)) };
            if self.maximized {
                window::set_maximized(false);
            }
            window::set_window_size(w, h);
        }
        self.want_pointer = pointer;
        if pointer == Pointer::Drawn && self.sys_cursors.current.is_some() {
            self.show_sys_cursor();
            return done.is_none();
        }
        if self.sys_cursors.shown.take().is_some() || self.sys_cursors.wait {
            // back to miniquad's cursors: set its state again, whatever
            // it was
            self.sys_cursors.wait = false;
            if let Some(n) = self.sys_cursors.native.as_mut().and_then(|n| n.as_mut()) {
                n.hide();
            }
            self.os_cursor = Some(CursorIcon::Default);
            window::show_mouse(true);
            window::set_mouse_cursor(CursorIcon::Default);
        }
        let want = match pointer {
            Pointer::Hidden => None,
            Pointer::Drawn if self.cursor.ready => None,
            Pointer::Drawn => Some(CursorIcon::Default),
            Pointer::Os(c) => Some(c),
        };
        if want != self.os_cursor {
            if want.is_none() != self.os_cursor.is_none() {
                window::show_mouse(want.is_some());
            }
            if let Some(c) = want {
                window::set_mouse_cursor(c);
            }
            self.os_cursor = want;
        }
        done.is_none()
    }

    /// Show the game's current cursor as a system cursor.
    fn show_sys_cursor(&mut self) {
        let sc = &mut self.sys_cursors;
        // Windows counts ShowCursor calls: the system cursor must be shown
        // for ours to be (on X11 this sets miniquad's cursor, so ours
        // follows at the next update)
        if self.os_cursor.is_none() {
            window::show_mouse(true);
            self.os_cursor = Some(CursorIcon::Default);
            sc.wait = true;
            sc.shown = None;
            return;
        }
        if std::mem::take(&mut sc.wait) {
            sc.shown = None;
        }
        if sc.shown == sc.current {
            return;
        }
        let Some(native) = sc.native.as_mut().and_then(|n| n.as_mut()) else { return };
        if let Some((_, c)) = sc.made.iter().find(|m| Some(m.0) == sc.current) {
            native.show(c);
            sc.shown = sc.current;
            if std::env::var_os("GCCS_WINDOW_STATS").is_some() {
                eprintln!("[window] system cursor {:016x} shown", sc.shown.unwrap_or(0));
            }
        }
    }

    fn draw_cursor(&mut self) {
        let Some((x, y)) = self.pointer else { return };
        if self.want_pointer != Pointer::Drawn || !self.cursor.ready || self.sys_cursors.current.is_some() {
            return;
        }
        // system cursors are not scaled with the stage, only with the
        // screen's density
        let k = window::dpi_scale();
        let (w, h) = (self.cursor.size.0 as f32 * k, self.cursor.size.1 as f32 * k);
        let (x0, y0) = (x - self.cursor.hot.0 * k, y - self.cursor.hot.1 * k);
        let (sw, sh) = (self.size.0.max(1) as f32, self.size.1.max(1) as f32);
        if let Some(g) = self.gpu.as_mut() {
            g.draw_overlay(CURSOR_TEX, (sw as i32, sh as i32), (x0, y0, w, h));
            return;
        }
        let rect = CursorRect { rect: [x0 / sw * 2.0 - 1.0, 1.0 - y0 / sh * 2.0, w / sw * 2.0, -h / sh * 2.0] };
        self.ctx.apply_pipeline(&self.cursor.pipeline);
        self.ctx.apply_bindings(&self.cursor.bindings);
        self.ctx.apply_uniforms(UniformsSource::table(&rect));
        self.ctx.draw(0, 6, 1);
    }

    /// Draw the newest scene with the GPU, as it will be when shown.
    fn draw_gpu(&mut self) {
        let t = self.began;
        let dt = t - self.last_draw;
        self.last_draw = t;
        if dt > 0.0 && dt < 0.1 {
            self.period += (dt - self.period) * 0.1;
        }
        let (w, h) = self.size;
        let g = self.gpu.as_mut().unwrap();
        // shown at the next refresh (which comes sooner than the next
        // drawing when a frame rate limit spaces the drawings out)
        let t0 = now();
        let t = if self.vsync { self.refreshes.next(t) } else { t };
        let drawn = g.render(w, h, t + self.period.min(1.0 / 60.0));
        hitch("gpu render", 0, (now() - t0) * 1000.0);
        if !drawn {
            unsafe {
                miniquad::gl::glBindFramebuffer(miniquad::gl::GL_FRAMEBUFFER, 0);
                miniquad::gl::glDisable(miniquad::gl::GL_SCISSOR_TEST);
                miniquad::gl::glClearColor(0.0, 0.0, 0.0, 1.0);
                miniquad::gl::glClear(miniquad::gl::GL_COLOR_BUFFER_BIT);
            }
        } else {
            self.drawn += 1;
            let want = SHOT.lock().unwrap().clone();
            if let Some((path, serial)) = want {
                // GCCS_SHOT_GPU_ONLY also takes frames between game frames
                let any = std::env::var_os("GCCS_SHOT_GPU_ONLY").is_some();
                if g.scene_serial() >= serial && (any || g.settled()) {
                    *SHOT.lock().unwrap() = None;
                    if let Some((px, w, h)) = g.read_screen() {
                        // a .raw path: the pixels as they are (fast enough
                        // to save every frame), after an 8-byte size
                        let data = if path.ends_with(".raw") {
                            let mut d = Vec::with_capacity(px.len() * 4 + 8);
                            d.extend_from_slice(&(w as u32).to_le_bytes());
                            d.extend_from_slice(&(h as u32).to_le_bytes());
                            d.extend(px.iter().flat_map(|p| p.to_le_bytes()));
                            d
                        } else {
                            render::png::encode(&px, w as u32, h as u32)
                        };
                        let _ = std::fs::write(&path, data);
                        eprintln!("[gpu] saved {path}");
                    }
                }
            }
            if let Some((n, path)) = &self.shot {
                if self.drawn == *n {
                    if let Some((px, w, h)) = g.read_screen() {
                        let _ = std::fs::write(path, render::png::encode(&px, w as u32, h as u32));
                        eprintln!("[gpu] saved {path}");
                    }
                }
            }
        }
        self.draw_cursor();
        if !self.gpu_reported {
            self.gpu_reported = true;
            crate::gpu::report();
        }
    }

    /// Take note of the window's own size and of whether it is maximized.
    /// `now_on`: do not wait for the size to settle.
    fn settle_size(&mut self, now_on: bool) {
        // (a minimized window has no size on Windows)
        if self.fullscreen || self.size.0 <= 1 {
            return;
        }
        self.maximized = window::is_maximized();
        if self.resized_at.is_some_and(|t| now_on || now() - t >= SETTLED) {
            self.resized_at = None;
            if !self.maximized {
                self.windowed = self.size;
            }
        }
    }

    /// Remember the window's size for next time.
    fn save_size(&mut self) {
        self.settle_size(true);
        let (w, h) = self.windowed;
        if w >= 64 && h >= 64 {
            let p = size_file();
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(p, format!("{w}x{h} {}\n", self.maximized as u8));
        }
    }

    /// Stop the game (if it still runs) and remember the window's size.
    fn finish(&mut self) {
        if !self.finished {
            self.finished = true;
            self.shared.stop_game();
            self.save_size();
        }
    }
}

impl EventHandler for App {
    fn update(&mut self) {
        // called once per drawing, after the last one was handed over (with
        // vsync: shown)
        let vsync = settings::vsync();
        if vsync != self.vsync {
            self.vsync = vsync;
            if !crate::pacing::set_vsync(vsync) {
                eprintln!("[window] vsync cannot be changed here before a restart");
            }
        }
        let exclusive = settings::exclusive_fullscreen();
        if exclusive != self.exclusive {
            self.exclusive = exclusive;
            window::set_fullscreen_exclusive(exclusive);
        }
        self.settle_size(false);
        self.limiter.wait(settings::max_fps(), vsync);
        self.began = now();
        // timing for the game's interpolated drawings
        if render::interp::enabled() && self.gpu.is_none() {
            self.shared.send(Msg::Shown(now()));
        }
        if !self.receive() {
            // the game asked to quit
            self.finish();
            window::order_quit();
            return;
        }
        if self.quit_at.is_some_and(|t| now() >= t) {
            self.finish();
            window::order_quit();
        }
    }

    fn draw(&mut self) {
        if self.gpu.is_some() {
            self.draw_gpu();
            return;
        }
        self.ctx.begin_default_pass(PassAction::Nothing);
        self.ctx.apply_pipeline(&self.pipeline);
        self.ctx.apply_bindings(&self.bindings);
        self.ctx.draw(0, 6, 1);
        self.draw_cursor();
        self.ctx.end_render_pass();
        self.ctx.commit_frame();
        if !self.gpu_reported {
            self.gpu_reported = true;
            crate::gpu::report();
        }
    }

    fn resize_event(&mut self, w: f32, h: f32) {
        self.size = (w as i32, h as i32);
        if !self.fullscreen {
            self.resized_at = Some(now());
        }
        self.send(Msg::Size(self.size.0, self.size.1));
    }

    fn mouse_motion_event(&mut self, x: f32, y: f32) {
        self.pointer = Some((x, y));
        let (sx, sy) = self.to_stage(x, y);
        self.send(Msg::Input(Input::Move(sx, sy)));
    }

    fn mouse_wheel_event(&mut self, _x: f32, y: f32) {
        // (0: turned sideways)
        let Some((px, py)) = self.pointer.filter(|_| y != 0.0) else { return };
        let (sx, sy) = self.to_stage(px, py);
        // Flash reports about 3 per notch
        let d = if y > 0.0 { 3 } else { -3 };
        self.send(Msg::Input(Input::Wheel(sx, sy, d)));
    }

    fn mouse_button_down_event(&mut self, b: MouseButton, x: f32, y: f32) {
        let (sx, sy) = self.to_stage(x, y);
        self.send(Msg::Input(Input::Down(sx, sy, button(b))));
    }

    fn mouse_button_up_event(&mut self, b: MouseButton, x: f32, y: f32) {
        let (sx, sy) = self.to_stage(x, y);
        self.send(Msg::Input(Input::Up(sx, sy, button(b))));
    }

    fn mouse_leave_event(&mut self) {
        self.pointer = None;
        self.send(Msg::Input(Input::Leave));
    }

    fn key_down_event(&mut self, k: KeyCode, m: KeyMods, repeat: bool) {
        let first = !self.held.contains(&k);
        if first {
            self.held.push(k);
        }
        if k == KeyCode::Tab {
            // Alt+Tab to this window, with Alt let go first: Tab goes on
            // repeating, now to the game, which must not take it for a press.
            // Windows tells that it is a repeat; on X11 it comes at once
            if first {
                self.old_tab = (cfg!(windows) && repeat) || now() - self.focused_at < 0.25;
            }
            if self.old_tab {
                return;
            }
        }
        if (k == KeyCode::Enter && m.alt) || k == KeyCode::F11 {
            // (once per press, not for every repeat while held)
            if !repeat {
                self.send(Msg::ToggleFullscreen);
            }
            return;
        }
        self.send_mods(mods_after(k, &self.held, m));
        if let Some(code) = flash_key(k) {
            self.send(Msg::Input(Input::Key { down: true, code, char_code: char_code(k, m.shift) }));
        }
    }

    fn key_up_event(&mut self, k: KeyCode, m: KeyMods) {
        self.held.retain(|&h| h != k);
        self.send_mods(mods_after(k, &self.held, m));
        if let Some(code) = flash_key(k) {
            self.send(Msg::Input(Input::Key { down: false, code, char_code: char_code(k, m.shift) }));
        }
    }

    fn quit_requested_event(&mut self) {
        self.finish();
    }

    fn window_minimized_event(&mut self) {
        // a key released while another window has the focus sends no event
        // here: without this a modifier, or Tab (which acts once per press,
        // see remaster.rs), would stay held
        self.send_mods(KeyMods::default());
        if std::mem::take(&mut self.held).contains(&KeyCode::Tab) {
            self.send(Msg::Input(Input::Key { down: false, code: 9, char_code: 9 }));
        }
        self.send(Msg::Focus(false));
    }

    fn window_restored_event(&mut self) {
        self.focused_at = now();
        self.send(Msg::Focus(true));
    }
}

/// Open the window and run the game in it until it quits. `boot` starts
/// the game, on the game's own thread, while the window is already up.
/// The result is the game's exit code.
pub fn run(o: WindowOptions, boot: Box<dyn FnOnce() -> Result<(), String> + Send>) -> i32 {
    #[cfg(windows)]
    {
        // waits for the next frame sleep to the millisecond, not 15.6 ms
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(ms: u32) -> u32;
        }
        unsafe { timeBeginPeriod(1) };
    }
    let shared = Arc::new(Shared {
        msgs: Mutex::new(Vec::new()),
        wake: Condvar::new(),
        out: Mutex::new(Out { frame: None, scene: None, fullscreen: o.fullscreen, resize: None, pointer: Pointer::Os(CursorIcon::Default), cursor_image: None, done: None }),
        stopped: Condvar::new(),
    });
    let game = Game {
        shared: shared.clone(),
        mode: o.scale_mode,
        size: (0, 0),
        cursor_key: None,
        stats: std::env::var_os("GCCS_WINDOW_STATS").map(|_| (now(), 0, 0, 0.0)),
        interp: render::interp::enabled(),
        logic_ms: 0.0,
        shown_at: now(),
        refresh: 1.0 / 60.0,
        builder: None,
        game_frames: 0,
    };
    // the game's code may recurse deeply
    std::thread::Builder::new().name("game".into()).stack_size(64 << 20).spawn(move || game.run(boot)).expect("could not start the game thread");
    let conf = conf::Conf {
        // The title, and below the class of the original game's window (Adobe
        // AIR's): tools for the game, such as WGemCombiner, find it by both
        window_title: "GemCraft Chasing Shadows".to_string(),
        window_width: o.width,
        window_height: o.height,
        high_dpi: true,
        fullscreen: o.fullscreen,
        window_resizable: true,
        platform: conf::Platform { swap_interval: Some(settings::vsync() as i32), linux_wm_class: WM_CLASS, windows_class: "ApolloRuntimeContentWindow", ..Default::default() },
        icon: game_icon().or(conf::Conf::default().icon),
        ..Default::default()
    };
    let app_shared = shared.clone();
    start(conf, move || Box::new(App::new(&o, app_shared)));
    // the window has closed (the game has been stopped already, unless the
    // window closed some other way)
    shared.stop_game()
}

/// The window and taskbar icon: the game's gem with a "+" badge
/// (assets/icon.ico, made by assets/make_icon.py; build.rs also puts it in
/// the Windows exe). Its 16, 32 and 64 px images, each stored as a PNG.
fn game_icon() -> Option<conf::Icon> {
    let ico: &[u8] = include_bytes!("../assets/icon.ico");
    let count = u16::from_le_bytes([*ico.get(4)?, *ico.get(5)?]) as usize;
    let image = |n: u32| -> Option<Vec<u8>> {
        (0..count).find_map(|i| {
            let e = ico.get(6 + 16 * i..22 + 16 * i)?;
            let len = u32::from_le_bytes(e[8..12].try_into().ok()?) as usize;
            let at = u32::from_le_bytes(e[12..16].try_into().ok()?) as usize;
            let (w, h, px) = render::png::decode(ico.get(at..at + len)?)?;
            (w == n && h == n).then_some(px)
        })
    };
    Some(conf::Icon { small: image(16)?.try_into().ok()?, medium: image(32)?.try_into().ok()?, big: image(64)?.try_into().ok()? })
}

fn button(b: MouseButton) -> u8 {
    match b {
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        _ => 0,
    }
}

/// The modifiers as they are after key `k` went down or up (`held`: the
/// keys down then). X11 reports them as they were before the event, so a
/// press of Shift says "no Shift": a shift-click would reach the game as a
/// plain click. Windows reports them as they are after it.
fn mods_after(k: KeyCode, held: &[KeyCode], mut m: KeyMods) -> KeyMods {
    use KeyCode::*;
    if cfg!(windows) {
        return m;
    }
    // one of a pair may be released while the other stays down
    let either = |l, r| held.contains(&l) || held.contains(&r);
    match k {
        LeftShift | RightShift => m.shift = either(LeftShift, RightShift),
        LeftControl | RightControl => m.ctrl = either(LeftControl, RightControl),
        LeftAlt | RightAlt => m.alt = either(LeftAlt, RightAlt),
        _ => {}
    }
    m
}

/// Flash's keyCode for a key (Windows virtual-key codes).
fn flash_key(k: KeyCode) -> Option<u32> {
    use KeyCode::*;
    let v = k as u32;
    Some(match k {
        A | B | C | D | E | F | G | H | I | J | K | L | M | N | O | P | Q | R | S | T | U | V | W | X | Y | Z => v,
        Key0 | Key1 | Key2 | Key3 | Key4 | Key5 | Key6 | Key7 | Key8 | Key9 => v,
        Space => 32,
        Enter | KpEnter => 13,
        Escape => 27,
        Tab => 9,
        Backspace => 8,
        Delete => 46,
        Insert => 45,
        Left => 37,
        Up => 38,
        Right => 39,
        Down => 40,
        PageUp => 33,
        PageDown => 34,
        Home => 36,
        End => 35,
        LeftShift | RightShift => 16,
        LeftControl | RightControl => 17,
        LeftAlt | RightAlt => 18,
        CapsLock => 20,
        Pause => 19,
        F1 | F2 | F3 | F4 | F5 | F6 | F7 | F8 | F9 | F10 | F11 | F12 => 112 + (v - F1 as u32),
        Kp0 | Kp1 | Kp2 | Kp3 | Kp4 | Kp5 | Kp6 | Kp7 | Kp8 | Kp9 => 96 + (v - Kp0 as u32),
        KpMultiply => 106,
        KpAdd => 107,
        KpSubtract => 109,
        KpDecimal => 110,
        KpDivide => 111,
        Semicolon => 186,
        Equal => 187,
        Comma => 188,
        Minus => 189,
        Period => 190,
        Slash => 191,
        GraveAccent => 192,
        LeftBracket => 219,
        Backslash => 220,
        RightBracket => 221,
        Apostrophe => 222,
        _ => return None,
    })
}

/// The character a key types on a US layout (Flash's charCode), or 0.
fn char_code(k: KeyCode, shift: bool) -> u32 {
    use KeyCode::*;
    let v = k as u32;
    match k {
        A | B | C | D | E | F | G | H | I | J | K | L | M | N | O | P | Q | R | S | T | U | V | W | X | Y | Z => {
            if shift {
                v
            } else {
                v + 32
            }
        }
        Key0 | Key1 | Key2 | Key3 | Key4 | Key5 | Key6 | Key7 | Key8 | Key9 => {
            if shift {
                b")!@#$%^&*("[(v - 48) as usize] as u32
            } else {
                v
            }
        }
        Space => 32,
        Enter | KpEnter => 13,
        Backspace => 8,
        Tab => 9,
        Escape => 27,
        Kp0 | Kp1 | Kp2 | Kp3 | Kp4 | Kp5 | Kp6 | Kp7 | Kp8 | Kp9 => 48 + (v - Kp0 as u32),
        Minus => (if shift { '_' } else { '-' }) as u32,
        Equal => (if shift { '+' } else { '=' }) as u32,
        Comma => (if shift { '<' } else { ',' }) as u32,
        Period => (if shift { '>' } else { '.' }) as u32,
        Slash => (if shift { '?' } else { '/' }) as u32,
        Semicolon => (if shift { ':' } else { ';' }) as u32,
        Apostrophe => (if shift { '"' } else { '\'' }) as u32,
        _ => 0,
    }
}

/// Where the window's size is kept between runs (beside the saves).
fn size_file() -> std::path::PathBuf {
    settings::file("window")
}

/// The window's size when not maximized, and whether it was maximized, at
/// the end of the last run, if that was saved.
pub fn saved_window(screen: Option<(u32, u32)>) -> Option<((i32, i32), bool)> {
    parse_window(&std::fs::read_to_string(size_file()).ok()?, screen)
}

/// "1632x918 0": the size, and 1 if the window was maximized. Older versions
/// wrote only the size, a maximized window's too: one as wide as the screen
/// is taken for that.
fn parse_window(s: &str, screen: Option<(u32, u32)>) -> Option<((i32, i32), bool)> {
    let mut parts = s.split_whitespace();
    let (w, h) = parts.next()?.split_once('x')?;
    let size = (w.parse::<i32>().ok()?, h.parse::<i32>().ok()?);
    if !(64..=16384).contains(&size.0) || !(64..=16384).contains(&size.1) {
        return None;
    }
    match parts.next() {
        Some(m) => Some((size, m == "1")),
        None if screen.is_some_and(|(sw, _)| size.0 as u32 >= sw) => Some((DEFAULT_SIZE, true)),
        None => Some((size, false)),
    }
}

#[cfg(test)]
#[test]
fn reads_saved_windows() {
    let screen = Some((2560, 1440));
    assert_eq!(parse_window("800x600 1\n", screen), Some(((800, 600), true)));
    assert_eq!(parse_window("2560x1400 0\n", screen), Some(((2560, 1400), false)));
    // from older versions
    assert_eq!(parse_window("1632x918\n", screen), Some(((1632, 918), false)));
    assert_eq!(parse_window("2560x1377\n", screen), Some((DEFAULT_SIZE, true)));
    assert_eq!(parse_window("2560x1377\n", None), Some(((2560, 1377), false)));
    assert_eq!(parse_window("10x10 0", screen), None);
    assert_eq!(parse_window("", screen), None);
}
