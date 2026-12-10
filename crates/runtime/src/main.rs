//! gccs-native: a native player for GemCraft: Chasing Shadows.
//!
//! Put this executable in the game's folder and run it. It translates the
//! game's ActionScript into native code on first launch (cached afterwards)
//! and runs the game without Flash or AIR.

mod abcrt;
mod audio;
mod clock;
mod builtins;
mod conv;
mod errors;
mod flash;
mod gc;
mod gpu;
mod imports;
mod launch;
mod loader;
mod log;
mod object;
mod props;
mod render;
mod steamclient;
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
fn boot(game: &launch::Game) -> Result<Val, String> {
    vm::install(Vm::new());
    builtins::install();
    swfdata::load(game.swf);
    let entries = loader::map(&game.module)?;
    let abc = swf::avm2::read::Reader::new(&game.abc).read().map_err(|e| format!("ABC parse error: {e}"))?;
    let rt = abcrt::load(abc, entries);
    let vm_ = vm();
    vm_.abc = Some(rt);
    vm_.prop_caches = vec![Default::default(); game.module.prop_caches as usize];
    vm_.find_caches = vec![Default::default(); game.module.find_caches as usize];
    abcrt::init_scripts();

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
    match flash::display::start(c) {
        Ok(v) => Ok(v),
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
    Call(String),
}

/// Run a `call` step: look the class up by its full name, follow the
/// properties and call the last one with no arguments.
fn call_path(path: &str) {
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
            this = props::get_public(this, v.intern(p)).map_err(err)?;
        }
        let f = props::get_public(this, v.intern(parts[parts.len() - 1])).map_err(err)?;
        props::call_value(f, this, &[]).map_err(err)?;
        Ok(())
    };
    if let Err(e) = run() {
        eprintln!("call {path}: {e}");
    }
}

/// Parse "FRAME:ACTION ARGS; ..." (positions in stage pixels).
fn parse_script(s: &str) -> Result<Vec<(u32, Step)>, String> {
    use flash::input::Input;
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
            Some("call") => out.push((f, Step::Call(w.get(1).ok_or("call needs a path")?.to_string()))),
            _ => return Err(format!("unknown input action in {part:?}")),
        }
    }
    Ok(out)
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
    flash::bitmapdata::promote_shown();
    flash::input::process();
    flash::display::run_frame();
    flash::media::tick();
    flash::steam::tick();
    if vm().heap.should_collect() {
        vm().collect();
    }
    flash::display::player().exit_requested.is_some()
}

/// Run the game without a window for a number of frames, on a fixed clock.
fn run_headless(frames: u32, script: &[(u32, Step)], k: f64) -> i32 {
    let rate = flash::display::player().frame_rate.max(1.0);
    for i in 0..frames {
        vm().virtual_ms = Some(i as f64 * 1000.0 / rate);
        for (_, step) in script.iter().filter(|(f, _)| *f == i) {
            match step {
                Step::Input(e) => flash::input::push(*e),
                Step::Shot(p) => screenshot(p, k),
                Step::Call(p) => call_path(p),
            }
        }
        let t0 = std::time::Instant::now();
        let quit = frame();
        static SLOW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if ms > 50.0 && *SLOW.get_or_init(|| std::env::var_os("GCCS_SLOW_FRAMES").is_some()) {
            eprintln!("[frame] {i}: {ms:.0} ms");
        }
        if quit {
            let code = flash::display::player().exit_requested.unwrap_or(0);
            eprintln!("the game asked to exit (code {code}) at frame {i}");
            return code;
        }
    }
    let (o, s) = vm().collect();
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
    gpu::prefer_discrete();
    clock::anchor();
    let opts = match launch::parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let game = match launch::prepare(&opts) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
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
    if let Err(e) = boot(&game) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
    audio::predecode();
    if std::env::var_os("GCCS_AUDIO_CHECK").is_some() {
        audio::check();
    }
    if !opts.headless {
        let (width, height) = opts.window.or_else(window::saved_size).unwrap_or((1632, 918));
        window::run(window::WindowOptions { width, height, fullscreen: opts.fullscreen, scale_mode: opts.scale_mode });
        std::process::exit(flash::display::player().exit_requested.unwrap_or(0));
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
