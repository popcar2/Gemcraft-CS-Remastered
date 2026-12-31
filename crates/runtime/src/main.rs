//! Gemcraft-CS-Remastered: a native player for GemCraft: Chasing Shadows.
//!
//! Put this executable in the game's folder and run it. It translates the
//! game's ActionScript into native code on first launch (cached afterwards)
//! and runs the game without Flash or AIR.
// On Windows a GUI program: no console window opens on double click (see
// console.rs for how terminal runs still get their output).
#![cfg_attr(windows, windows_subsystem = "windows")]

/// The game keeps tens of thousands of monsters, each made of dozens of
/// small blocks it reads every frame: mimalloc keeps small blocks of one
/// size together in the order they were made, so a monster's parts stay
/// close (fewer cache and TLB misses than the system allocator gives).
/// Big blocks (pixel planes, code) stay with the system allocator, which
/// gives them back sooner (render::work::share_heaps). The blocks of a
/// monster being made go to region.rs.
struct Alloc;

const SMALL: usize = 4096;

unsafe impl std::alloc::GlobalAlloc for Alloc {
    #[inline]
    unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
        if region::wants(l) {
            let p = region::alloc(l);
            if !p.is_null() {
                return p;
            }
        }
        if l.size() <= SMALL && l.align() <= 64 {
            mimalloc::MiMalloc.alloc(l)
        } else {
            std::alloc::System.alloc(l)
        }
    }
    #[inline]
    unsafe fn alloc_zeroed(&self, l: std::alloc::Layout) -> *mut u8 {
        if region::wants(l) {
            let p = region::alloc(l);
            if !p.is_null() {
                std::ptr::write_bytes(p, 0, l.size());
                return p;
            }
        }
        if l.size() <= SMALL && l.align() <= 64 {
            mimalloc::MiMalloc.alloc_zeroed(l)
        } else {
            std::alloc::System.alloc_zeroed(l)
        }
    }
    #[inline]
    unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
        if region::owns(p) {
            region::dealloc(p);
            return;
        }
        if l.size() <= SMALL && l.align() <= 64 {
            mimalloc::MiMalloc.dealloc(p, l)
        } else {
            std::alloc::System.dealloc(p, l)
        }
    }
    #[inline]
    unsafe fn realloc(&self, p: *mut u8, l: std::alloc::Layout, new: usize) -> *mut u8 {
        let small = |n: usize| n <= SMALL && l.align() <= 64;
        // a block of the slabs that grows while a monster is made (arrays
        // filled by push) stays in them, later it moves out (alloc and
        // dealloc pick the place); other blocks stay where they are
        let n = std::alloc::Layout::from_size_align_unchecked(new, l.align());
        if region::owns(p) {
            let q = self.alloc(n);
            if !q.is_null() {
                std::ptr::copy_nonoverlapping(p, q, l.size().min(new));
                self.dealloc(p, l);
            }
            return q;
        }
        match (small(l.size()), small(new)) {
            (true, true) => mimalloc::MiMalloc.realloc(p, l, new),
            (false, false) => std::alloc::System.realloc(p, l, new),
            _ => {
                let n = std::alloc::Layout::from_size_align_unchecked(new, l.align());
                let q = self.alloc(n);
                if !q.is_null() {
                    std::ptr::copy_nonoverlapping(p, q, l.size().min(new));
                    self.dealloc(p, l);
                }
                q
            }
        }
    }
}

#[global_allocator]
static ALLOC: Alloc = Alloc;

mod abcrt;
mod region;
mod sampler;
mod audio;
mod clock;
mod console;
mod builtins;
mod conv;
mod errors;
mod fast;
mod files;
mod fingerprint;
mod flash;
mod gc;
mod gpu;
mod imports;
mod launch;
mod loader;
mod unpack;
mod log;
mod memstats;
mod object;
mod oscursor;
mod pacing;
mod props;
mod remaster;
mod render;
mod screen;
mod settings;
mod simd;
mod steamclient;
mod steamhelper;
mod swfdata;
mod vm;
mod window;

use gc::Val;
use object::NsSpec;
use vm::{vm, Vm};

fn report_uncaught(context: &str) {
    let v = vm().take_pending();
    eprintln!("uncaught exception during {}: {}", context, errors::message_of(v));
}

/// Set up the VM, map the native code and run the game's entry script.
fn boot(game: &launch::Game, screen: Option<(u32, u32)>) -> Result<Val, String> {
    memstats::mark("boot");
    vm::install(Vm::new());
    builtins::install();
    memstats::mark("builtins");
    swfdata::load(game.swf);
    memstats::mark("swf loaded");
    flash::bitmapdata::predecode_symbols();
    // in the window, copies are made for the largest screen: the window
    // may be enlarged or made fullscreen after they are made
    if let Some((w, h)) = screen {
        let l = swfdata::lib();
        render::set_largest_scale((w as f64 / l.stage_w).min(h as f64 / l.stage_h));
    }
    // the code holds the caches' addresses: they never move again
    let vm_ = vm();
    vm::PropCache::table(vm_, game.module.prop_caches as usize);
    vm_.find_caches = vec![Default::default(); game.module.find_caches as usize];
    vm::ClassInfo::table(vm_, &game.module.slot_sums);
    let abc = swf::avm2::read::Reader::new(&game.abc).read().map_err(|e| format!("ABC parse error: {e}"))?;
    let entries = loader::map(&game.module, |code| fast::overrides(&abc, code))?;
    memstats::mark("code mapped");
    let rt = abcrt::load(abc, entries);
    abcrt::perf_map(&rt, u64::MAX >> 16);
    vm_.abc = Some(rt);
    abcrt::init_scripts();
    memstats::mark("abc loaded");

    let last = abcrt::abc().scripts.len().checked_sub(1).ok_or("the game has no scripts")?;
    if abcrt::run_script(last).is_err() {
        report_uncaught("startup");
        return Err("the game's entry script failed".into());
    }

    // document class: "pkg.Name" -> namespace pkg, name Name
    let (pkg, name) = game.doc_class.rsplit_once('.').unwrap_or(("", &game.doc_class));
    let n = vm_.intern(name);
    let ns = vm_.ns_public_uri(pkg);
    let cls = match props::get_global(n, &NsSpec::One(ns)) {
        Ok(Some(c)) => c,
        Ok(None) => return Err(format!("document class {} not found", game.doc_class)),
        Err(_) => {
            report_uncaught("loading the document class");
            return Err("could not load the document class".into());
        }
    };
    let c = props::class_of_value(cls);
    if c.is_null() {
        return Err(format!("{} is not a class", game.doc_class));
    }
    memstats::mark("entry script run");
    match flash::display::start(c) {
        Ok(v) => {
            memstats::mark("document constructed");
            Ok(v)
        }
        Err(_) => {
            report_uncaught("constructing the document class");
            Err("the document class constructor failed".into())
        }
    }
}

/// One step of a headless input script.
enum Step {
    Input(flash::input::Input),
    Shot(std::path::PathBuf),
    /// call PKG::Class.prop.method (a development aid: jump to a screen)
    Call(String, Vec<f64>),
}

/// Run a `call` step: look the class up by its full name, follow the
/// properties and call the last one with no arguments.
fn call_path(path: &str, args: &[f64]) {
    // "?PATH" prints the value at PATH instead of calling it; "=PATH V"
    // sets it to the number V
    let (show, path) = match path.strip_prefix('?') {
        Some(p) => (true, p),
        None => (false, path),
    };
    let (assign, path) = match path.strip_prefix('=') {
        Some(p) => (true, p),
        None => (false, path),
    };
    let run = || -> Result<(), String> {
        // the class name ends at the first dot after the package
        let start = path.find("::").map(|i| i + 2).unwrap_or(0);
        let dot = path[start..].find('.').ok_or("call needs Class.member")? + start;
        let (class, rest) = (&path[..dot], &path[dot + 1..]);
        let (pkg, name) = class.rsplit_once("::").unwrap_or(("", class));
        let v = vm();
        let ns = v.ns_public_uri(pkg);
        let err = |_: object::Thrown| errors::message_of(vm().take_pending());
        let mut this = props::get_global(v.intern(name), &object::NsSpec::One(ns)).map_err(err)?.ok_or("no such class")?;
        let parts: Vec<&str> = rest.split('.').collect();
        for p in &parts[..parts.len() - 1] {
            // a number is an index (Array/Vector element)
            this = match p.parse::<u32>() {
                Ok(i) => props::get_rt(this, &object::NsSpec::One(object::NS_PUBLIC), Val::num(i as f64)),
                Err(_) => props::get_public(this, v.intern(p)),
            }
            .map_err(err)?;
        }
        if assign {
            let name = Val::str(v.intern(parts[parts.len() - 1]));
            let x = Val::number(*args.first().ok_or("=PATH needs a value")?);
            return props::set_rt(this, &object::NsSpec::One(object::NS_PUBLIC), name, x, false).map_err(err);
        }
        let f = props::get_public(this, v.intern(parts[parts.len() - 1])).map_err(err)?;
        if show {
            eprintln!("[value] {path} = {}", conv::to_number(f).map_err(err)?);
            return Ok(());
        }
        let args: Vec<Val> = args.iter().map(|&a| Val::num(a)).collect();
        props::call_value(f, this, &args).map_err(err)?;
        Ok(())
    };
    if let Err(e) = run() {
        eprintln!("call {path}: {e}");
    }
}

/// Parse "FRAME:ACTION ARGS; ..." (positions in stage pixels).
/// "@FILE" reads the steps from a file.
fn parse_script(s: &str) -> Result<Vec<(u32, Step)>, String> {
    use flash::input::Input;
    let file;
    let s = match s.strip_prefix('@') {
        Some(p) => {
            file = std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"))?;
            &file
        }
        None => s,
    };
    let mut out = Vec::new();
    for part in s.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        let (f, act) = part.split_once(':').ok_or_else(|| format!("bad input step {part:?}: no FRAME:"))?;
        let f: u32 = f.trim().parse().map_err(|_| format!("bad frame in {part:?}"))?;
        let w: Vec<&str> = act.split_whitespace().collect();
        let num = |i: usize| -> Result<f64, String> { w.get(i).and_then(|v| v.parse().ok()).ok_or_else(|| format!("bad number in {part:?}")) };
        match w.first().copied() {
            Some("move") => out.push((f, Step::Input(Input::Move(num(1)?, num(2)?)))),
            Some("down") => out.push((f, Step::Input(Input::Down(num(1)?, num(2)?, 0)))),
            Some("up") => out.push((f, Step::Input(Input::Up(num(1)?, num(2)?, 0)))),
            Some(c @ ("click" | "rclick")) => {
                let b = if c == "click" { 0 } else { 1 };
                out.push((f, Step::Input(Input::Down(num(1)?, num(2)?, b))));
                out.push((f, Step::Input(Input::Up(num(1)?, num(2)?, b))));
            }
            Some("wheel") => out.push((f, Step::Input(Input::Wheel(num(1)?, num(2)?, num(3)? as i32)))),
            Some("key") => {
                let code = num(1)? as u32;
                let ch = if w.len() > 2 { num(2)? as u32 } else { 0 };
                out.push((f, Step::Input(Input::Key { down: true, code, char_code: ch })));
                out.push((f, Step::Input(Input::Key { down: false, code, char_code: ch })));
            }
            Some("shot") => out.push((f, Step::Shot(w.get(1).ok_or("shot needs a file")?.into()))),
            Some("call") => {
                let args = (2..w.len()).map(num).collect::<Result<Vec<_>, _>>()?;
                out.push((f, Step::Call(w.get(1).ok_or("call needs a path")?.to_string(), args)))
            }
            _ => return Err(format!("unknown input action in {part:?}")),
        }
    }
    Ok(out)
}

/// The input script of a window run (--input): steps by game frame.
static WINDOW_SCRIPT: std::sync::Mutex<Vec<(u32, Step)>> = std::sync::Mutex::new(Vec::new());

// steps hold plain data and paths
unsafe impl Send for Step {}

/// Run the window's input script steps for game frame `frame` (on the
/// game thread, before the frame). A shot saves the software renderer's
/// drawing at the window's size as PATH.cpu.png and asks the window for
/// its own drawing as PATH.
pub fn window_script(frame: u32, size: (i32, i32)) {
    let steps: Vec<Step> = {
        let mut s = WINDOW_SCRIPT.lock().unwrap();
        let (now, later): (Vec<_>, Vec<_>) = std::mem::take(&mut *s).into_iter().partition(|(f, _)| *f == frame);
        *s = later;
        now.into_iter().map(|(_, st)| st).collect()
    };
    for st in steps {
        match st {
            Step::Input(e) => flash::input::push(e),
            Step::Call(p, a) => call_path(&p, &a),
            Step::Shot(p) => {
                // GCCS_SHOT_GPU_ONLY: no CPU copy (it stalls the game)
                if std::env::var_os("GCCS_SHOT_GPU_ONLY").is_none() {
                    let cpu = p.with_extension("cpu.png");
                    let px = render::render_frame(size.0, size.1);
                    let _ = std::fs::write(&cpu, render::png::encode(&px, size.0 as u32, size.1 as u32));
                }
                window::request_shot(p.to_string_lossy().into_owned());
            }
        }
    }
}

/// Save the stage as a PNG at output scale `k`.
fn screenshot(path: &std::path::Path, k: f64) {
    let lib = swfdata::lib();
    let (w, h) = ((lib.stage_w * k).round() as i32, (lib.stage_h * k).round() as i32);
    let px = render::render_frame(w, h);
    if let Err(e) = std::fs::write(path, render::png::encode(&px, w as u32, h as u32)) {
        eprintln!("could not write {}: {e}", path.display());
    }
}

/// One frame of the game: queued input, then the frame's phases. True
/// when the game has asked to quit.
pub fn frame() -> bool {
    clock::anchor();
    render::fcache::next_frame();
    flash::bitmapdata::next_frame();
    render::work::next_frame();
    flash::input::process();
    remaster::sync_projector_zoom();
    flash::display::run_frame();
    fast::frame_end();
    fast::flush_anim();
    remaster::tick();
    flash::bitmapdata::flush_hi();
    flash::media::tick();
    flash::steam::tick();
    // the last collection's sweep, once its lists are split
    vm().heap.poll_sweep(false);
    if vm().heap.should_collect() {
        vm().collect();
    }
    flash::display::player().exit_requested.is_some()
}

/// GCCS_FRAME_LOG=FILE: append "frame ms" for every headless game frame.
fn frame_log(i: u32, ms: f64, scene: f64) {
    use std::io::Write;
    static LOG: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let log = LOG.get_or_init(|| {
        let p = std::env::var_os("GCCS_FRAME_LOG")?;
        std::fs::File::create(p).ok().map(std::sync::Mutex::new)
    });
    if let Some(f) = log {
        let _ = writeln!(f.lock().unwrap(), "{i} {ms:.3} {scene:.3}");
    }
}

/// Run the game without a window for a number of frames, on a fixed clock.
fn run_headless(frames: u32, script: &[(u32, Step)], k: f64) -> i32 {
    let rate = flash::display::player().frame_rate.max(1.0);
    // GCCS_BENCH_DRAWS=FROM:N draws the stage N times per game frame from
    // frame FROM on, interpolated as the window does, and reports the time
    // (N = 0: game frames timed only)
    let bench: Option<(u32, u32)> = std::env::var("GCCS_BENCH_DRAWS").ok().and_then(|v| {
        let (a, b) = v.split_once(':')?;
        Some((a.parse().ok()?, b.parse::<u32>().ok()?))
    });
    let (mut bench_ms, mut bench_n) = (0.0f64, 0u32);
    let mut logic_ms: Vec<f64> = Vec::new();
    // GCCS_HEADLESS_GPU=WxH: bitmaps behave as under the window's GPU
    // renderer (sprite logs, pixels that wait) and its scene is built after
    // every frame (and dropped): the window's game thread without a window
    let gpu: Option<(i32, i32)> = std::env::var("GCCS_HEADLESS_GPU").ok().and_then(|v| {
        let (w, h) = v.split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    });
    let mut builder = gpu.map(|_| {
        render::gpu::set_active(true, 16384);
        render::gpu::build::Builder::new()
    });
    let mut scene_ms: Vec<f64> = Vec::new();
    for i in 0..frames {
        sampler::frame(i);
        let benching = bench.filter(|b| i >= b.0);
        if bench.is_some_and(|b| i == b.0) {
            props::profile::reset();
        }
        // GCCS_PROFILE_FROM=N: the native profile from game frame N on
        static PFROM: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
        if *PFROM.get_or_init(|| std::env::var("GCCS_PROFILE_FROM").ok().and_then(|v| v.parse().ok())) == Some(i) {
            props::profile::reset();
        }
        if benching.is_some() && render::interp::enabled() {
            render::interp::snapshot(flash::display::player().stage);
        }
        vm().virtual_ms = Some(i as f64 * 1000.0 / rate);
        // (calls a script makes count as part of the frame)
        let mut called = 0.0;
        for (_, step) in script.iter().filter(|(f, _)| *f == i) {
            match step {
                Step::Input(e) => flash::input::push(*e),
                Step::Shot(p) => screenshot(p, k),
                Step::Call(p, a) => {
                    let t0 = std::time::Instant::now();
                    call_path(p, a);
                    called += t0.elapsed().as_secs_f64() * 1000.0;
                }
            }
        }
        let t0 = std::time::Instant::now();
        let quit = frame();
        static SLOW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let ms = called + t0.elapsed().as_secs_f64() * 1000.0;
        if ms > 50.0 && *SLOW.get_or_init(|| std::env::var_os("GCCS_SLOW_FRAMES").is_some()) {
            eprintln!("[frame] {i}: {ms:.0} ms");
        }
        if i + 1 == frames || quit {
            sampler::finish();
        }
        fast::state_log(i);
        memstats::tick(i);
        if benching.is_some() {
            logic_ms.push(ms);
        }
        let mut build_ms = 0.0;
        if let (Some(b), Some(size)) = (builder.as_mut(), gpu) {
            let t0 = clock::ticks();
            let scene = std::hint::black_box(b.build(size, i as f64 / rate, 1.0 / rate));
            build_ms = clock::ticks_to_ms(clock::ticks().wrapping_sub(t0));
            if benching.is_some() {
                scene_ms.push(build_ms);
            }
            // GCCS_SCENE_LOG: what each scene holds, to compare builds
            if log::env_flag!("GCCS_SCENE_LOG") {
                let (h, n) = render::gpu::scene_print(&scene);
                println!("[scene] {i} {n} {h:016x}");
            }
        }
        // (the game frame, and the scene built after it on the same thread)
        frame_log(i, ms, build_ms);
        if let Some((_, n)) = benching {
            let lib = swfdata::lib();
            let (w, h) = ((lib.stage_w * k).round() as i32, (lib.stage_h * k).round() as i32);
            for d in 0..n {
                let t0 = clock::ticks();
                render::interp::begin(render::interp::enabled().then_some((d + 1) as f64 / n as f64));
                let px = render::render_frame(w, h);
                render::interp::end();
                bench_ms += clock::ticks_to_ms(clock::ticks().wrapping_sub(t0));
                bench_n += 1;
                std::hint::black_box(px);
            }
        }
        if quit {
            let code = flash::display::player().exit_requested.unwrap_or(0);
            eprintln!("the game asked to exit (code {code}) at frame {i}");
            return code;
        }
    }
    if bench_n > 0 {
        eprintln!("[bench] {bench_n} drawings, {:.2} ms per drawing", bench_ms / bench_n as f64);
    }
    if !scene_ms.is_empty() {
        let mut v = scene_ms.clone();
        v.sort_by(f64::total_cmp);
        eprintln!("[bench] {} scene builds: mean {:.2} ms, p50 {:.2}, p95 {:.2}", v.len(), v.iter().sum::<f64>() / v.len() as f64, v[v.len() / 2], v[v.len() * 95 / 100]);
    }
    if !logic_ms.is_empty() {
        let n = logic_ms.len();
        let mean = logic_ms.iter().sum::<f64>() / n as f64;
        logic_ms.sort_by(f64::total_cmp);
        let p = |q: f64| logic_ms[((n - 1) as f64 * q) as usize];
        eprintln!("[bench] {n} game frames: mean {mean:.2} ms, p50 {:.2}, p95 {:.2}, max {:.2}", p(0.5), p(0.95), p(1.0));
    }
    let (o, s) = vm().collect_now();
    if log::env_flag!("GCCS_ALLOC_STATS") {
        eprintln!("[region] {}", region::stats());
    }
    eprintln!(
        "ran {frames} frames; {} live objects after collecting {o} objects and {s} strings",
        vm().heap.objects.len()
    );
    0
}

/// Every Flash/AIR class the game names, and whether the runtime provides it.
fn api_report(abc_bytes: &[u8]) -> Result<(), String> {
    use swf::avm2::types::{Multiname, Namespace};
    let abc = swf::avm2::read::Reader::new(abc_bytes).read().map_err(|e| format!("ABC parse error: {e}"))?;
    vm::install(Vm::new());
    builtins::install();
    let pool = &abc.constant_pool;
    let s = |i: u32| if i == 0 { String::new() } else { String::from_utf8_lossy(&pool.strings[i as usize - 1]).into_owned() };
    let mut names = std::collections::BTreeSet::new();
    for m in &pool.multinames {
        if let Multiname::QName { namespace, name } = m {
            if let Some(Namespace::Package(p)) = pool.namespaces.get(namespace.0 as usize - 1) {
                let pkg = s(p.0);
                let n = s(name.0);
                let lib = ["flash.", "air.", "adobe.", "com.amanitadesign."].iter().any(|x| pkg.starts_with(x));
                if lib && n.starts_with(|c: char| c.is_ascii_uppercase()) {
                    names.insert(format!("{pkg}::{n}"));
                }
            }
        }
    }
    let (mut have, mut missing) = (0, 0);
    for n in &names {
        let ok = vm().classes_by_name.contains_key(n);
        if ok {
            have += 1;
        } else {
            missing += 1;
        }
        println!("{} {}", if ok { "ok     " } else { "MISSING" }, n);
    }
    println!("\n{have} implemented, {missing} missing");

    // Members: names used by property opcodes that no game trait defines.
    // These belong to library classes (or are dynamic properties); a name is
    // "ok" if some native class or the global object defines it.
    use swf::avm2::types::{Op, Trait};
    use swf::extensions::ReadSwfExt;
    let mut defined = std::collections::HashSet::new();
    let mut def = |ts: &[Trait]| {
        for t in ts {
            if let Some(Multiname::QName { name, .. }) = pool.multinames.get(t.name.0 as usize - 1) {
                defined.insert(s(name.0));
            }
        }
    };
    for (i, c) in abc.instances.iter().zip(&abc.classes) {
        def(&i.traits);
        def(&c.traits);
    }
    for sc in &abc.scripts {
        def(&sc.traits);
    }
    for b in &abc.method_bodies {
        def(&b.traits);
    }
    let mn_name = |i: u32| -> Option<String> {
        match pool.multinames.get(i as usize - 1)? {
            Multiname::QName { name, .. } | Multiname::Multiname { name, .. } | Multiname::RTQName { name } => {
                Some(s(name.0))
            }
            Multiname::QNameA { name, .. } | Multiname::MultinameA { name, .. } | Multiname::RTQNameA { name } => {
                Some(s(name.0))
            }
            _ => None,
        }
    };
    let mut used = std::collections::BTreeSet::new();
    for b in &abc.method_bodies {
        let code = &b.code[..];
        let mut r = swf::avm2::read::Reader::new(code);
        while r.pos(code) < code.len() {
            let Ok(op) = r.read_op() else { break };
            let idx = match op {
                Op::GetProperty { index }
                | Op::SetProperty { index }
                | Op::InitProperty { index }
                | Op::GetSuper { index }
                | Op::SetSuper { index }
                | Op::CallProperty { index, .. }
                | Op::CallPropLex { index, .. }
                | Op::CallPropVoid { index, .. }
                | Op::CallSuper { index, .. }
                | Op::CallSuperVoid { index, .. }
                | Op::ConstructProp { index, .. } => index.0,
                _ => continue,
            };
            if let Some(n) = mn_name(idx) {
                if !n.is_empty() && !defined.contains(&n) {
                    used.insert(n);
                }
            }
        }
    }
    let vm_ = vm();
    let mut native_names = std::collections::HashSet::new();
    for &c in vm_.classes_by_name.values() {
        for t in unsafe { [&(*c).itraits, &(*c).ctraits] } {
            for k in t.by_name.keys() {
                native_names.insert(unsafe { (**k).to_string_lossy() });
            }
        }
    }
    let gl = unsafe { &(*(*vm_.native_global).class).itraits };
    for k in gl.by_name.keys() {
        native_names.insert(unsafe { (**k).to_string_lossy() });
    }
    let (mut mh, mut mm) = (0, 0);
    println!("\nmembers used by the game and not defined by it:");
    for n in &used {
        let ok = native_names.contains(n);
        if ok { mh += 1 } else { mm += 1 }
        println!("{} .{}", if ok { "ok     " } else { "MISSING" }, n);
    }
    println!("\n{mh} member names provided, {mm} not provided (some may be dynamic properties)");
    Ok(())
}

/// Developer aid: print the bytecode of the game's methods whose
/// "Class::method" name contains `pattern`.
fn disasm(abc_bytes: &[u8], pattern: &str) -> Result<(), String> {
    use swf::avm2::types::{Multiname, Op, Trait, TraitKind};
    use swf::extensions::ReadSwfExt;
    let abc = swf::avm2::read::Reader::new(abc_bytes).read().map_err(|e| format!("ABC parse error: {e}"))?;
    let pool = &abc.constant_pool;
    let s = |i: u32| if i == 0 { String::new() } else { String::from_utf8_lossy(&pool.strings[i as usize - 1]).into_owned() };
    let mn = |i: u32| -> String {
        match pool.multinames.get((i as usize).wrapping_sub(1)) {
            Some(Multiname::QName { name, .. } | Multiname::QNameA { name, .. }) => s(name.0),
            Some(Multiname::Multiname { name, .. } | Multiname::MultinameA { name, .. }) => s(name.0),
            Some(Multiname::RTQName { name } | Multiname::RTQNameA { name }) => s(name.0),
            Some(m) => format!("{m:?}"),
            None => "*".into(),
        }
    };
    let body_of: std::collections::HashMap<u32, usize> = abc.method_bodies.iter().enumerate().map(|(i, b)| (b.method.0, i)).collect();
    let print = |owner: &str, t: &Trait| {
        let m = match &t.kind {
            TraitKind::Method { method, .. } | TraitKind::Getter { method, .. } | TraitKind::Setter { method, .. } | TraitKind::Function { function: method, .. } => method.0,
            _ => return,
        };
        let name = format!("{owner}::{}", mn(t.name.0));
        if !name.contains(pattern) {
            return;
        }
        let Some(&bi) = body_of.get(&m) else { return };
        println!("\n== {name} (method {m})");
        let code = &abc.method_bodies[bi].code[..];
        let mut r = swf::avm2::read::Reader::new(code);
        while r.pos(code) < code.len() {
            let at = r.pos(code);
            let Ok(op) = r.read_op() else { break };
            let text = match &op {
                Op::GetProperty { index } => format!("GetProperty {}", mn(index.0)),
                Op::SetProperty { index } => format!("SetProperty {}", mn(index.0)),
                Op::InitProperty { index } => format!("InitProperty {}", mn(index.0)),
                Op::GetLex { index } => format!("GetLex {}", mn(index.0)),
                Op::FindPropStrict { index } => format!("FindPropStrict {}", mn(index.0)),
                Op::FindProperty { index } => format!("FindProperty {}", mn(index.0)),
                Op::CallProperty { index, num_args } => format!("CallProperty {} ({num_args})", mn(index.0)),
                Op::CallPropVoid { index, num_args } => format!("CallPropVoid {} ({num_args})", mn(index.0)),
                Op::CallPropLex { index, num_args } => format!("CallPropLex {} ({num_args})", mn(index.0)),
                Op::ConstructProp { index, num_args } => format!("ConstructProp {} ({num_args})", mn(index.0)),
                Op::GetSuper { index } => format!("GetSuper {}", mn(index.0)),
                Op::SetSuper { index } => format!("SetSuper {}", mn(index.0)),
                Op::CallSuper { index, num_args } => format!("CallSuper {} ({num_args})", mn(index.0)),
                Op::CallSuperVoid { index, num_args } => format!("CallSuperVoid {} ({num_args})", mn(index.0)),
                Op::PushString { value } => format!("PushString {:?}", s(value.0)),
                Op::PushInt { value } => format!("PushInt {}", pool.ints.get((value.0 as usize).wrapping_sub(1)).copied().unwrap_or(0)),
                Op::PushUint { value } => format!("PushUint {}", pool.uints.get((value.0 as usize).wrapping_sub(1)).copied().unwrap_or(0)),
                Op::PushDouble { value } => format!("PushDouble {}", pool.doubles.get((value.0 as usize).wrapping_sub(1)).copied().unwrap_or(f64::NAN)),
                Op::Coerce { index } => format!("Coerce {}", mn(index.0)),
                Op::AsType { type_name } => format!("AsType {}", mn(type_name.0)),
                Op::IsType { index } => format!("IsType {}", mn(index.0)),
                Op::GetDescendants { index } => format!("GetDescendants {}", mn(index.0)),
                Op::DeleteProperty { index } => format!("DeleteProperty {}", mn(index.0)),
                o => format!("{o:?}"),
            };
            println!("  {at:5}  {text}");
        }
    };
    for (i, c) in abc.instances.iter().zip(&abc.classes) {
        let owner = mn(i.name.0);
        for t in &i.traits {
            print(&owner, t);
        }
        for t in &c.traits {
            print(&format!("{owner}$"), t);
        }
        if let Some(&_b) = body_of.get(&i.init_method.0) {
            print(&owner, &Trait { name: i.name, kind: TraitKind::Method { disp_id: 0, method: i.init_method }, metadata: vec![], is_final: false, is_override: false });
        }
    }
    Ok(())
}

fn main() {
    console::init();
    steamhelper::run_if_asked();
    region::init();
    render::work::share_heaps();
    gpu::prefer_discrete();
    clock::anchor();
    let opts = match launch::parse_args() {
        Ok(o) => o,
        Err(e) => {
            console::error(&e.to_string());
            std::process::exit(2);
        }
    };
    memstats::mark("main");
    let game = match launch::prepare(&opts) {
        Ok(g) => g,
        Err(e) => {
            console::error(&e.to_string());
            std::process::exit(1);
        }
    };
    memstats::mark("prepared");
    if opts.compile_only {
        return;
    }
    if let Some(p) = &opts.disasm {
        if let Err(e) = disasm(&game.abc, p) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }
    if opts.api_report {
        if let Err(e) = api_report(&game.abc) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }
    // the output scale decides the resolution of high-resolution bitmap
    // copies, so it is set before the game runs
    render::set_output(opts.scale_mode, opts.scale.clamp(0.25, 8.0));
    memstats::mark("set_output");
    // headless runs are tests: they never touch the player's saves unless
    // asked to (GCCS_SAVE_DIR)
    let temp_saves = (opts.headless && std::env::var_os("GCCS_SAVE_DIR").is_none()).then(|| {
        let d = std::env::temp_dir().join(format!("gccs-headless-{}", std::process::id()));
        std::env::set_var("GCCS_SAVE_DIR", d.join("Local Store"));
        d
    });
    // sound plays only in the window (headless runs stay silent)
    if !opts.headless {
        audio::start();
    }
    // the real folder of the game (the SWF may be a link to it)
    let swf = std::fs::canonicalize(&game.swf_path).unwrap_or_else(|_| game.swf_path.clone());
    let game_dir = swf.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    flash::steam::configure(game_dir.clone(), opts.headless);
    flash::air::configure(game_dir);
    flash::air::import_proton_saves();
    memstats::mark("proton import");
    settings::load();
    memstats::mark("settings");
    let start = move |screen: Option<(u32, u32)>| -> Result<(), String> {
        boot(&game, screen)?;
        audio::predecode();
        if std::env::var_os("GCCS_AUDIO_CHECK").is_some() {
            audio::check();
        }
        Ok(())
    };
    if !opts.headless {
        match opts.input.as_deref().map(parse_script).transpose() {
            Ok(s) => *WINDOW_SCRIPT.lock().unwrap() = s.unwrap_or_default(),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(2);
            }
        }
        // the game boots and runs on a thread of its own, in the window
        let screen = screen::largest();
        let saved = || window::saved_window(screen).unwrap_or((window::DEFAULT_SIZE, false));
        let ((width, height), maximized) = opts.window.map_or_else(saved, |size| (size, false));
        let code = window::run(window::WindowOptions { width, height, maximized, fullscreen: opts.fullscreen, scale_mode: opts.scale_mode }, Box::new(move || start(screen)));
        std::process::exit(code);
    }
    if let Err(e) = start(None) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
    let script = match opts.input.as_deref().map(parse_script).transpose() {
        Ok(s) => s.unwrap_or_default(),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let code = run_headless(opts.frames, &script, opts.scale.clamp(0.25, 8.0));
    if let Some(d) = &temp_saves {
        let _ = std::fs::remove_dir_all(d);
    }
    if opts.dump_tree {
        let mut out = String::new();
        flash::display::dump_tree(flash::display::player().stage, 0, &mut out);
        print!("{out}");
    }
    if let Some(path) = &opts.screenshot {
        let lib = swfdata::lib();
        let k = opts.scale.clamp(0.25, 8.0);
        let (w, h) = ((lib.stage_w * k).round() as i32, (lib.stage_h * k).round() as i32);
        // GCCS_RENDER_REPEAT=N renders N times, for timing
        let n: u32 = std::env::var("GCCS_RENDER_REPEAT").ok().and_then(|v| v.parse().ok()).unwrap_or(1).max(1);
        render::stats::reset();
        let t0 = std::time::Instant::now();
        let mut px = Vec::new();
        for _ in 0..n {
            px = render::render_frame(w, h);
        }
        eprintln!("rendered {w}x{h} in {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0 / n as f64);
        render::stats::report(n);
        if render::stats::on() {
            let (c, b) = flash::bitmapdata::hi_usage();
            eprintln!("  {c} high-resolution bitmap copies, {:.1} MiB", b as f64 / (1 << 20) as f64);
        }
        if std::env::var_os("GCCS_RENDER_VERIFY").is_some() {
            let one = render::render_frame_with(w, h, 1);
            let diff = one.iter().zip(&px).filter(|(a, b)| a != b).count();
            eprintln!("1 thread vs {}: {diff} pixels differ", render::render_threads());
            for (i, (a, b)) in one.iter().zip(&px).enumerate().filter(|(_, (a, b))| a != b).take(5) {
                eprintln!("  at ({}, {}): {a:08x} vs {b:08x}", i as i32 % w, i as i32 / w);
            }
        }
        if let Err(e) = std::fs::write(path, render::png::encode(&px, w as u32, h as u32)) {
            eprintln!("could not write {}: {e}", path.display());
        }
    }
    props::profile::report();
    if opts.screenshot.is_none() && render::stats::on() {
        eprintln!("render totals over the run (main thread):");
        render::stats::report(1);
    }
    let n = vm().missing.len();
    if n > 0 {
        eprintln!("{n} unimplemented API(s) were used");
    }
    std::process::exit(code);
}
