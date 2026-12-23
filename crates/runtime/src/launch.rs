//! Startup: find the player's own copy of the game, and get its native code.
//!
//! The executable contains no game data. On first launch it reads
//! `gc-cs-steam.swf` from its own folder, translates the ActionScript to
//! native code and caches the result in `gccs-cache/`; later launches reuse
//! the cache as long as the SWF and this executable are unchanged.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Instant;

use sha2::{Digest, Sha256};

/// Folder name for this program's cache and (on Linux) data folders.
pub const APP_DIR: &str = "Gemcraft-CS-Remastered";

pub const SWF_NAME: &str = "gc-cs-steam.swf";

pub struct Options {
    pub swf: Option<PathBuf>,
    pub threads: usize,
    /// ignore and overwrite the cache
    pub recompile: bool,
    /// compile, report hashes and exit without starting the game
    pub compile_only: bool,
    pub module_out: Option<PathBuf>,
    /// list the Flash/AIR classes the game uses and which are implemented
    pub api_report: bool,
    /// run without a window, on a fixed clock
    pub headless: bool,
    /// frames to run headless
    pub frames: u32,
    /// print the display list when the run ends
    pub dump_tree: bool,
    /// save the stage as a PNG when the run ends
    pub screenshot: Option<PathBuf>,
    /// output scale for the screenshot (1 = the game's own 1088x612)
    pub scale: f64,
    /// native resolution rendering, or Flash's own pixels enlarged
    pub scale_mode: crate::render::ScaleMode,
    /// scripted input for headless runs: "FRAME:action args; ..."
    pub input: Option<String>,
    /// print the bytecode of methods matching this (developer aid)
    pub disasm: Option<String>,
    /// window size at start (default: the size it had last time)
    pub window: Option<(i32, i32)>,
    pub fullscreen: bool,
}

pub struct Game {
    pub swf_path: PathBuf,
    /// the parsed game file; it lives as long as the program
    pub swf: &'static swf::Swf<'static>,
    pub abc: Vec<u8>,
    /// fully qualified name of the document class (SymbolClass id 0)
    pub doc_class: String,
    pub module: abi::Module,
}

pub fn parse_args() -> Result<Options, String> {
    let mut o = Options {
        swf: None,
        threads: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4),
        recompile: false,
        compile_only: false,
        module_out: None,
        api_report: false,
        headless: false,
        frames: 300,
        dump_tree: false,
        screenshot: None,
        scale: 1.0,
        scale_mode: crate::render::ScaleMode::Native,
        input: None,
        disasm: None,
        window: None,
        fullscreen: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        match x.as_str() {
            "--recompile" => o.recompile = true,
            "--compile-only" => o.compile_only = true,
            "--api-report" => o.api_report = true,
            "--headless" => o.headless = true,
            "--dump-tree" => o.dump_tree = true,
            "--screenshot" => o.screenshot = Some(it.next().ok_or("--screenshot needs a path")?.into()),
            "--scale" => o.scale = it.next().ok_or("--scale needs a number")?.parse().map_err(|_| "bad --scale")?,
            "--scale-mode" => {
                o.scale_mode = match it.next().as_deref() {
                    Some("native") => crate::render::ScaleMode::Native,
                    Some("exact") => crate::render::ScaleMode::Exact,
                    _ => return Err("--scale-mode needs native or exact".into()),
                }
            }
            "--fps-mode" => match it.next().as_deref() {
                Some("smooth") => crate::render::interp::set_smooth(true),
                Some("30") => crate::render::interp::set_smooth(false),
                _ => return Err("--fps-mode needs smooth or 30".into()),
            },
            "--fullscreen" => o.fullscreen = true,
            "--window" => {
                let v = it.next().ok_or("--window needs WIDTHxHEIGHT")?;
                let (w, h) = v.split_once('x').ok_or("--window needs WIDTHxHEIGHT")?;
                o.window = Some((w.parse().map_err(|_| "bad --window")?, h.parse().map_err(|_| "bad --window")?));
            }
            "--disasm" => o.disasm = Some(it.next().ok_or("--disasm needs a pattern")?),
            "--input" => o.input = Some(it.next().ok_or("--input needs a script")?),
            "--frames" => o.frames = it.next().ok_or("--frames needs a number")?.parse().map_err(|_| "bad --frames")?,
            "--module-out" => o.module_out = Some(it.next().ok_or("--module-out needs a path")?.into()),
            "--threads" => {
                o.threads = it.next().ok_or("--threads needs a number")?.parse().map_err(|_| "bad --threads")?
            }
            "-h" | "--help" => {
                println!(
                    "usage: Gemcraft-CS-Remastered [path/to/{SWF_NAME}] [options]\n\n\
                     Put this program in the game's folder and run it.\n\n\
                     options:\n  \
                     --recompile       ignore the code cache and translate again\n  \
                     --compile-only    translate, print hashes and exit\n  \
                     --module-out F    also write the native module to F\n  \
                     --api-report      list the Flash APIs the game uses and their status\n  \
                     --window WxH      window size (default: as last time); Alt+Enter or F11\n                    \
                     toggles fullscreen\n  \
                     --fullscreen      start in fullscreen\n  \
                     --fps-mode M      smooth: draw movement at the screen's rate (default);\n                    \
                     30: show only the game's own 30 frames a second\n  \
                     --headless        run without a window, on a fixed 30 fps clock\n  \
                     --frames N        frames to run headless (default 300)\n  \
                     --dump-tree       print the display list at the end of the run\n  \
                     --screenshot F    save the stage as a PNG at the end of the run\n  \
                     --scale K         screenshot scale (default 1)\n  \
                     --scale-mode M    native: draw vectors, text and the game's own bitmaps\n                    \
                     at the output resolution (default); exact: draw Flash's\n                    \
                     pixels at 1088x612 and enlarge them\n  \
                     --input S         headless input script: \"FRAME:ACTION; ...\" with actions\n                    \
                     move|down|up|click|rclick X Y, wheel X Y D, key CODE [CHAR],\n                    \
                     shot FILE (a screenshot at --scale)\n  \
                     --threads N       translation threads (default: all cores)"
                );
                std::process::exit(0);
            }
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ => o.swf = Some(x.into()),
        }
    }
    Ok(o)
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

fn find_swf(given: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = given {
        return Ok(p);
    }
    let mut candidates = vec![];
    if let Some(d) = exe_dir() {
        candidates.push(d.join(SWF_NAME));
    }
    candidates.push(PathBuf::from(SWF_NAME));
    candidates.into_iter().find(|p| p.is_file()).ok_or_else(|| {
        format!("{SWF_NAME} not found: put this program in the game's folder, or pass the path to the SWF")
    })
}

/// Decompress and parse the game file. It is kept for the whole run: assets
/// are read straight from it.
pub fn load_swf(swf_bytes: &[u8]) -> Result<&'static swf::Swf<'static>, String> {
    parse(swf::decompress_swf(swf_bytes).map_err(|e| format!("not a readable SWF: {e}"))?)
}

/// As load_swf, for a file that unpack.rs has unpacked to `body`.
fn load_unpacked(swf_bytes: &[u8], mut body: Vec<u8>) -> Result<&'static swf::Swf<'static>, String> {
    // the header, from the start of an unpacked file
    let mut head = b"FWS".to_vec();
    head.extend_from_slice(&swf_bytes[3..8]);
    let n = body.len().min(1 << 16);
    head.extend_from_slice(&body[..n]);
    let mut buf = swf::decompress_swf(&head[..]).map_err(|e| format!("not a readable SWF: {e}"))?;
    body.drain(..n - buf.data.len());
    buf.data = body;
    parse(buf)
}

fn parse(buf: swf::SwfBuf) -> Result<&'static swf::Swf<'static>, String> {
    let buf: &'static swf::SwfBuf = Box::leak(Box::new(buf));
    let parsed = swf::parse_swf(buf).map_err(|e| format!("SWF parse error: {e}"))?;
    Ok(Box::leak(Box::new(parsed)))
}

/// Unpacks quickly (see unpack.rs); in `cache_dirs`, for both platforms.
const INDEX_NAME: &str = "swf-index.bin";

/// Unpack and parse the game file with the index of an earlier launch, else
/// from start to end, leaving an index for the next. `sha` gives the file's
/// `digest` when it is known.
fn unpack_swf(swf_bytes: &[u8], sha: impl Fn() -> [u8; 32]) -> Result<&'static swf::Swf<'static>, String> {
    for d in cache_dirs() {
        let index = std::fs::read(d.join(INDEX_NAME)).ok().and_then(|b| crate::unpack::Index::from_bytes(&b));
        if let Some(i) = index {
            if let Some(body) = crate::unpack::pieces(swf_bytes, &i, threads()).filter(|_| i.is_for(&sha())) {
                return load_unpacked(swf_bytes, body);
            }
        }
    }
    let Some((body, index)) = crate::unpack::whole(swf_bytes, sha()) else {
        return load_swf(swf_bytes);
    };
    let bytes = index.to_bytes();
    let _ = cache_dirs().iter().any(|d| std::fs::create_dir_all(d).is_ok() && crate::files::write_whole(&d.join(INDEX_NAME), &bytes).is_ok());
    load_unpacked(swf_bytes, body)
}

/// The SWF's single ABC block and its document class name.
pub fn extract_abc(parsed: &swf::Swf) -> Result<(Vec<u8>, String), String> {
    let mut blocks = vec![];
    let mut doc = None;
    for t in &parsed.tags {
        match t {
            swf::Tag::DoAbc2(d) => blocks.push(d.data.to_vec()),
            swf::Tag::DoAbc(d) => blocks.push(d.to_vec()),
            swf::Tag::SymbolClass(links) => {
                for l in links {
                    if l.id == 0 {
                        doc = Some(String::from_utf8_lossy(l.class_name.as_bytes()).into_owned());
                    }
                }
            }
            _ => {}
        }
    }
    if blocks.len() != 1 {
        return Err(format!("expected one ActionScript block, found {}", blocks.len()));
    }
    let doc = doc.ok_or("the SWF has no document class")?;
    Ok((blocks.pop().unwrap(), doc))
}

pub fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// Cache directories to try, most preferred first.
fn cache_dirs() -> Vec<PathBuf> {
    let mut v = vec![];
    if let Some(d) = exe_dir() {
        v.push(d.join("gccs-cache"));
    }
    #[cfg(windows)]
    if let Some(d) = std::env::var_os("LOCALAPPDATA") {
        v.push(PathBuf::from(d).join(APP_DIR));
    }
    #[cfg(not(windows))]
    {
        if let Some(d) = std::env::var_os("XDG_CACHE_HOME") {
            v.push(PathBuf::from(d).join(APP_DIR));
        } else if let Some(h) = std::env::var_os("HOME") {
            v.push(PathBuf::from(h).join(".cache").join(APP_DIR));
        }
    }
    v
}

/// Modules are named by platform: the Linux and the Windows build share
/// the folder, and each keeps its own.
const MODULE_PREFIX: &str = if cfg!(windows) { "module-windows-" } else { "module-linux-" };

/// Whether `f` is a module of another version of the game or of this
/// program, for this platform or from when names did not tell.
fn old_module(f: &str, name: &str) -> bool {
    let Some(rest) = f.strip_prefix("module-") else { return false };
    let untagged = rest.strip_suffix(".bin").is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
    f.ends_with(".bin") && f != name && (untagged || f.starts_with(MODULE_PREFIX))
}

/// The cache key covers the game data and the exact translator that produced the code.
fn cache_name(swf_sha: &[u8], exe_sha: Option<[u8; 32]>) -> String {
    let mut h = Sha256::new();
    h.update(swf_sha);
    h.update(abi::MODULE_VERSION.to_le_bytes());
    h.update(env!("CARGO_PKG_VERSION").as_bytes());
    if let Some(exe) = exe_sha {
        h.update(exe);
    }
    format!("{MODULE_PREFIX}{}.bin", &hex(&h.finalize())[..24])
}

fn exe_sha() -> Option<[u8; 32]> {
    Some(digest(&std::env::current_exe().and_then(std::fs::read).ok()?))
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).min(16)
}

/// Names a file by its contents: the SHA-256 of the length and of the
/// SHA-256 of each MiB, which several threads can work out.
fn digest(data: &[u8]) -> [u8; 32] {
    let parts: Vec<&[u8]> = data.chunks(1 << 20).collect();
    let mut sums = vec![[0u8; 32]; parts.len()];
    let each = parts.len().div_ceil(threads()).max(1);
    std::thread::scope(|s| {
        for (sums, parts) in sums.chunks_mut(each).zip(parts.chunks(each)) {
            s.spawn(move || sums.iter_mut().zip(parts).for_each(|(s, p)| *s = Sha256::digest(p).into()));
        }
    });
    let mut h = Sha256::new();
    h.update((data.len() as u64).to_le_bytes());
    sums.iter().for_each(|s| h.update(s));
    h.finalize().into()
}

fn load_cached(name: &str) -> Option<abi::Module> {
    for d in cache_dirs() {
        let p = d.join(name);
        if let Ok(bytes) = std::fs::read(&p) {
            match abi::Module::deserialize(&bytes) {
                Ok(m) => return Some(m),
                Err(_) => {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
    }
    None
}

fn store_cached(name: &str, bytes: &[u8]) {
    for d in cache_dirs() {
        if std::fs::create_dir_all(&d).is_err() {
            continue;
        }
        // remove modules from older versions of the game or of this program
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                let f = e.file_name().to_string_lossy().into_owned();
                // (and what a write cut short long ago left)
                let left = f.starts_with("module-")
                    && f.ends_with(".gccs-tmp")
                    && e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|d| d.as_secs() > 3600));
                if left || old_module(&f, name) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        if crate::files::write_whole(&d.join(name), bytes).is_ok() {
            return;
        }
    }
    eprintln!("note: could not write the code cache; the game will be translated again next launch");
}

fn compile(abc: &[u8], threads: usize) -> Result<abi::Module, String> {
    let t0 = Instant::now();
    let progress = codegen::Progress::default();
    let module = std::thread::scope(|s| {
        let h = s.spawn(|| codegen::compile(abc, codegen::Target::host(), threads, &progress));
        while !h.is_finished() {
            let (d, t) = (progress.done.load(Ordering::Relaxed), progress.total.load(Ordering::Relaxed));
            if t > 0 {
                eprint!("\rtranslating game code: {d}/{t} methods");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        eprintln!();
        h.join().unwrap()
    })?;
    eprintln!(
        "translated {} methods in {:.1}s ({} KiB native code)",
        module.method_offsets.len(),
        t0.elapsed().as_secs_f64(),
        module.code.len() / 1024
    );
    Ok(module)
}

pub fn prepare(o: &Options) -> Result<Game, String> {
    let swf_path = find_swf(o.swf.clone())?;
    let mut swf_bytes = std::fs::read(&swf_path).map_err(|e| format!("{}: {e}", swf_path.display()))?;
    // (all at once: the hashes and the module take about as long as the file)
    let sha = std::sync::OnceLock::<[u8; 32]>::new();
    let swf_sha = || *sha.get_or_init(|| digest(&swf_bytes));
    let (name, cached, swf) = std::thread::scope(|t| {
        let module = t.spawn(|| {
            let exe = t.spawn(exe_sha);
            let sha = swf_sha();
            let name = cache_name(&sha, exe.join().unwrap());
            let cached = if o.recompile || o.compile_only { None } else { load_cached(&name) };
            (name, cached)
        });
        let swf = unpack_swf(&swf_bytes, swf_sha);
        let (name, cached) = module.join().unwrap();
        (name, cached, swf)
    });
    let swf = swf?;
    if !o.compile_only {
        drop(std::mem::take(&mut swf_bytes));
    }
    crate::memstats::mark("swf parsed");
    let (abc, doc_class) = extract_abc(swf)?;
    let abc_hash = codegen::swf_hash(&abc);
    crate::memstats::mark("abc extracted");
    let module = match cached.filter(|m| m.abc_hash == abc_hash) {
        Some(m) => m,
        None => {
            let m = compile(&abc, o.threads)?;
            let bytes = m.serialize();
            if o.compile_only {
                println!("swf    sha256 {}", hex(&Sha256::digest(&swf_bytes)));
                println!("module sha256 {}", hex(&Sha256::digest(&bytes)));
            }
            if let Some(out) = &o.module_out {
                std::fs::write(out, &bytes).map_err(|e| format!("{}: {e}", out.display()))?;
            }
            store_cached(&name, &bytes);
            drop(bytes);
            // the translation's working memory (a few hundred MB) is free
            // now: give it back rather than keep it for the whole run
            crate::render::work::give_back();
            m
        }
    };
    crate::memstats::mark("module ready");
    Ok(Game { swf_path, swf, abc, doc_class, module })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_platform_evicts_only_its_own_modules() {
        let name = format!("{MODULE_PREFIX}00ff.bin");
        let other = if cfg!(windows) { "module-linux-1234.bin" } else { "module-windows-1234.bin" };
        assert!(old_module(&format!("{MODULE_PREFIX}1234.bin"), &name));
        assert!(old_module("module-64f38c7a944323f473231e31.bin", &name));
        assert!(!old_module(&name, &name));
        assert!(!old_module(other, &name));
        assert!(!old_module("notes.bin", &name));
    }
}
