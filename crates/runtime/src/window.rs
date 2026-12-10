//! The game window: runs the game's frames at its own rate, draws each new
//! frame at the window's resolution and shows it through OpenGL, and turns
//! window input into Flash input.

use miniquad::*;

use crate::flash::{display, input::Input};
use crate::gc::Val;
use crate::render;

pub struct WindowOptions {
    pub width: i32,
    pub height: i32,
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

#[repr(C)]
struct CursorRect {
    rect: [f32; 4],
}

/// The game's cursor drawn over the frame (Mouse.registerCursor).
struct Cursor {
    pipeline: Pipeline,
    bindings: Bindings,
    /// (cursor data object, bitmap, bitmap version) of the texture
    key: Option<(usize, usize, u64)>,
    size: (u32, u32),
    hot: (f32, f32),
}

struct App {
    cursor: Cursor,
    /// the window's size when not fullscreen, in screen points
    windowed: (i32, i32),
    /// the pointer, in window pixels
    pointer: Option<(f32, f32)>,
    /// the system cursor shape shown (None: hidden)
    os_cursor: Option<CursorIcon>,
    ctx: Box<dyn RenderingBackend>,
    pipeline: Pipeline,
    bindings: Bindings,
    /// texture size
    tex_size: (u32, u32),
    /// window size in pixels
    size: (i32, i32),
    mode: render::ScaleMode,
    /// time not yet run as game frames, in seconds
    behind: f64,
    last: f64,
    /// when the frame was last drawn
    last_drawn: f64,
    /// the GPU in use was printed
    gpu_reported: bool,
    /// a game frame ran since the last drawing
    dirty: bool,
    fullscreen: bool,
    /// keyboard modifiers last sent to the game
    mods: (bool, bool, bool),
    /// GCCS_WINDOW_STATS: (since, game frames, drawn frames, ms drawing)
    stats: Option<(f64, u32, u32, f64)>,
    /// GCCS_QUIT_AFTER=seconds: quit after that long (for tests)
    quit_at: Option<f64>,
}

impl App {
    fn new(o: &WindowOptions) -> App {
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
        let shader = ctx
            .new_shader(
                ShaderSource::Glsl { vertex: VERTEX, fragment: FRAGMENT },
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
        let cshader = ctx
            .new_shader(
                ShaderSource::Glsl { vertex: CURSOR_VERTEX, fragment: CURSOR_FRAGMENT },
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
            key: None,
            size: (1, 1),
            hot: (0.0, 0.0),
        };
        let (w, h) = window::screen_size();
        let mut app = App {
            windowed: (if o.fullscreen { 0 } else { o.width }, if o.fullscreen { 0 } else { o.height }),
            cursor,
            pointer: None,
            os_cursor: Some(CursorIcon::Default),
            ctx,
            pipeline,
            bindings,
            tex_size: (1, 1),
            size: (w as i32, h as i32),
            mode: o.scale_mode,
            behind: 0.0,
            last: date::now(),
            last_drawn: 0.0,
            gpu_reported: false,
            dirty: true,
            fullscreen: o.fullscreen,
            mods: (false, false, false),
            stats: std::env::var_os("GCCS_WINDOW_STATS").map(|_| (date::now(), 0, 0, 0.0)),
            quit_at: std::env::var("GCCS_QUIT_AFTER").ok().and_then(|v| v.parse::<f64>().ok()).map(|s| date::now() + s),
        };
        app.resized();
        app
    }

    fn resized(&mut self) {
        let (w, h) = self.size;
        let l = crate::swfdata::lib();
        render::set_output(self.mode, (w as f64 / l.stage_w).min(h as f64 / l.stage_h));
        self.dirty = true;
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
            crate::flash::input::push(Input::Mods { ctrl: m.ctrl, alt: m.alt, shift: m.shift });
        }
    }

    /// Follow the game's display state and cursor visibility.
    fn sync_window(&mut self) {
        let p = display::player();
        let want = crate::conv::to_rust_string(p.display_state).map(|s| s.starts_with("fullScreen")).unwrap_or(false);
        if want != self.fullscreen {
            self.fullscreen = want;
            window::set_fullscreen(want);
        }
        let custom = self.update_cursor();
        let ms = crate::flash::misc::mouse();
        let want = if ms.hidden || custom {
            None
        } else {
            Some(match ms.cursor.as_str() {
                "button" | "hand" => CursorIcon::Pointer,
                "ibeam" => CursorIcon::Text,
                _ => CursorIcon::Default,
            })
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
    }

    /// Bring the cursor texture up to date with the game's current
    /// registered cursor. False when the game shows a system cursor.
    fn update_cursor(&mut self) -> bool {
        let ms = crate::flash::misc::mouse();
        if ms.hidden {
            return false;
        }
        let Some(&data) = ms.registered.get(&ms.cursor) else { return false };
        let Some(o) = data.as_obj() else { return false };
        // MouseCursorData: data (Vector.<BitmapData>), hotSpot, frameRate
        let frames = match o.slots.first().and_then(|v| v.as_obj()).map(|v| &v.kind) {
            Some(crate::object::ObjKind::Vector(v)) => v.items.clone(),
            _ => return false,
        };
        let rate = o.slots.get(2).map(|v| v.numv()).unwrap_or(0.0);
        let i = if frames.len() > 1 && rate > 0.0 { (date::now() * rate) as usize % frames.len() } else { 0 };
        let Some(&bv) = frames.get(i) else { return false };
        let Ok(b) = crate::flash::bitmapdata::bmp(bv) else { return false };
        if b.disposed || b.w == 0 || b.h == 0 {
            return false;
        }
        let key = (data.obj_ptr() as usize, bv.obj_ptr() as usize, b.version);
        if self.cursor.key != Some(key) {
            self.cursor.key = Some(key);
            let (w, h) = (b.w, b.h);
            let px = b.pixels();
            let bytes = unsafe { std::slice::from_raw_parts(px.as_ptr() as *const u8, px.len() * 4) };
            let tex = self.cursor.bindings.images[0];
            self.ctx.texture_resize(tex, w, h, Some(bytes));
            self.cursor.size = (w, h);
            let hot = crate::flash::geom::point_of(o.slots.get(1).copied().unwrap_or(Val::NULL)).ok().flatten().unwrap_or((0.0, 0.0));
            self.cursor.hot = (hot.0 as f32, hot.1 as f32);
        }
        true
    }

    fn draw_cursor(&mut self) {
        let Some((x, y)) = self.pointer else { return };
        if self.os_cursor.is_some() || self.cursor.key.is_none() || crate::flash::misc::mouse().hidden {
            return;
        }
        // system cursors are not scaled with the stage, only with the
        // screen's density
        let k = window::dpi_scale();
        let (w, h) = (self.cursor.size.0 as f32 * k, self.cursor.size.1 as f32 * k);
        let (x0, y0) = (x - self.cursor.hot.0 * k, y - self.cursor.hot.1 * k);
        let (sw, sh) = (self.size.0.max(1) as f32, self.size.1.max(1) as f32);
        let rect = CursorRect { rect: [x0 / sw * 2.0 - 1.0, 1.0 - y0 / sh * 2.0, w / sw * 2.0, -h / sh * 2.0] };
        self.ctx.apply_pipeline(&self.cursor.pipeline);
        self.ctx.apply_bindings(&self.cursor.bindings);
        self.ctx.apply_uniforms(UniformsSource::table(&rect));
        self.ctx.draw(0, 6, 1);
    }

    /// Remember the window's size for next time.
    fn quit(&mut self) {
        let (w, h) = self.windowed;
        if w >= 64 && h >= 64 {
            let p = size_file();
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(p, format!("{w}x{h}\n"));
        }
    }

    fn toggle_fullscreen(&mut self) {
        let p = display::player();
        p.display_state = crate::vm::vm().str_val(if self.fullscreen { "normal" } else { "fullScreenInteractive" });
        self.sync_window();
    }
}

impl EventHandler for App {
    fn update(&mut self) {
        let now = date::now();
        let rate = display::player().frame_rate.max(1.0);
        let step = 1.0 / rate;
        // after a stall, run at most a few frames to catch up
        self.behind = (self.behind + now - self.last).min(step * 4.0);
        self.last = now;
        while self.behind >= step {
            self.behind -= step;
            if crate::frame() {
                self.quit();
                window::order_quit();
                return;
            }
            self.dirty = true;
            if let Some(s) = &mut self.stats {
                s.1 += 1;
            }
            // while frames are slow (loading), show one at least every
            // tenth of a second instead of running slow frames unseen
            let t = date::now();
            if t - now > step && t - self.last_drawn >= 0.1 {
                self.behind = 0.0;
                break;
            }
        }
        self.sync_window();
        if self.quit_at.is_some_and(|t| now >= t) {
            self.quit();
            window::order_quit();
        }
        if let Some((since, frames, drawn, ms)) = &mut self.stats {
            if now - *since >= 1.0 {
                eprintln!("[window] {}x{}: {} game frames/s, {} drawn, {:.1} ms per drawing", self.size.0, self.size.1, frames, drawn, *ms / (*drawn).max(1) as f64);
                (*since, *frames, *drawn, *ms) = (now, 0, 0, 0.0);
            }
        }
    }

    fn draw(&mut self) {
        let (w, h) = self.size;
        if self.dirty && w > 0 && h > 0 {
            self.dirty = false;
            self.last_drawn = date::now();
            let t0 = date::now();
            let px = render::render_frame(w, h);
            if let Some(s) = &mut self.stats {
                s.2 += 1;
                s.3 += (date::now() - t0) * 1000.0;
            }
            let bytes = unsafe { std::slice::from_raw_parts(px.as_ptr() as *const u8, px.len() * 4) };
            let tex = self.bindings.images[0];
            if self.tex_size != (w as u32, h as u32) {
                self.ctx.texture_resize(tex, w as u32, h as u32, Some(bytes));
                self.tex_size = (w as u32, h as u32);
            } else {
                self.ctx.texture_update(tex, bytes);
            }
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
            let k = window::dpi_scale().max(0.1);
            self.windowed = ((w / k).round() as i32, (h / k).round() as i32);
        }
        self.resized();
    }

    fn mouse_motion_event(&mut self, x: f32, y: f32) {
        self.pointer = Some((x, y));
        let (sx, sy) = self.to_stage(x, y);
        crate::flash::input::push(Input::Move(sx, sy));
    }

    fn mouse_wheel_event(&mut self, _x: f32, y: f32) {
        let p = display::player();
        let (sx, sy) = (p.mouse_x, p.mouse_y);
        // Flash reports about 3 per notch
        let d = (y.signum() * 3.0) as i32;
        if d != 0 {
            crate::flash::input::push(Input::Wheel(sx, sy, d));
        }
    }

    fn mouse_button_down_event(&mut self, b: MouseButton, x: f32, y: f32) {
        let (sx, sy) = self.to_stage(x, y);
        crate::flash::input::push(Input::Down(sx, sy, button(b)));
    }

    fn mouse_button_up_event(&mut self, b: MouseButton, x: f32, y: f32) {
        let (sx, sy) = self.to_stage(x, y);
        crate::flash::input::push(Input::Up(sx, sy, button(b)));
    }

    fn mouse_leave_event(&mut self) {
        self.pointer = None;
        crate::flash::input::push(Input::Leave);
    }

    fn key_down_event(&mut self, k: KeyCode, m: KeyMods, _repeat: bool) {
        if (k == KeyCode::Enter && m.alt) || k == KeyCode::F11 {
            self.toggle_fullscreen();
            return;
        }
        self.send_mods(m);
        if let Some(code) = flash_key(k) {
            crate::flash::input::push(Input::Key { down: true, code, char_code: char_code(k, m.shift) });
        }
    }

    fn key_up_event(&mut self, k: KeyCode, m: KeyMods) {
        self.send_mods(m);
        if let Some(code) = flash_key(k) {
            crate::flash::input::push(Input::Key { down: false, code, char_code: char_code(k, m.shift) });
        }
    }

    fn quit_requested_event(&mut self) {
        crate::flash::air::exiting();
        self.quit();
    }

    fn window_minimized_event(&mut self) {
        crate::flash::air::focus_changed(false);
    }

    fn window_restored_event(&mut self) {
        crate::flash::air::focus_changed(true);
    }
}

fn button(b: MouseButton) -> u8 {
    match b {
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        _ => 0,
    }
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

/// Open the window and run the game until it quits.
/// Where the window's size is kept between runs (beside the saves).
fn size_file() -> std::path::PathBuf {
    let store = crate::flash::air::storage_dir();
    store.parent().map(|p| p.to_path_buf()).unwrap_or(store).join("window")
}

/// The window size of the last run, if it was saved.
pub fn saved_size() -> Option<(i32, i32)> {
    let s = std::fs::read_to_string(size_file()).ok()?;
    let (w, h) = s.trim().split_once('x')?;
    let (w, h) = (w.parse::<i32>().ok()?, h.parse::<i32>().ok()?);
    (64..=16384).contains(&w).then_some(())?;
    (64..=16384).contains(&h).then_some((w, h))
}

pub fn run(o: WindowOptions) {
    let conf = conf::Conf {
        window_title: "GemCraft: Chasing Shadows".to_string(),
        window_width: o.width,
        window_height: o.height,
        high_dpi: true,
        fullscreen: o.fullscreen,
        window_resizable: true,
        platform: conf::Platform { swap_interval: Some(1), ..Default::default() },
        ..Default::default()
    };
    start(conf, move || Box::new(App::new(&o)));
}
