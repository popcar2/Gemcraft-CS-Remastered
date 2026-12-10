//! gccs-recomp: drop it next to your copy of `gc-cs-steam.swf` and run it.
//!
//! Translates the game's ActionScript bytecode into native code and writes
//! the native game executable next to the SWF. Nothing from the game is
//! contained in this program; everything is produced on your machine.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Instant;

use sha2::{Digest, Sha256};

const SWF_NAME: &str = "gc-cs-steam.swf";

struct Args {
    swf: Option<PathBuf>,
    module_out: Option<PathBuf>,
    threads: usize,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        swf: None,
        module_out: None,
        threads: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4),
    };
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        match x.as_str() {
            "--module-out" => a.module_out = Some(it.next().ok_or("--module-out needs a path")?.into()),
            "--threads" => {
                a.threads = it.next().ok_or("--threads needs a number")?.parse().map_err(|_| "bad --threads")?
            }
            "-h" | "--help" => {
                println!("usage: gccs-recomp [path/to/{}] [--threads N] [--module-out FILE]", SWF_NAME);
                std::process::exit(0);
            }
            s if s.starts_with("--") => return Err(format!("unknown option {}", s)),
            _ => a.swf = Some(x.into()),
        }
    }
    Ok(a)
}

fn find_swf(given: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = given {
        return Ok(p);
    }
    let mut candidates = vec![PathBuf::from(SWF_NAME)];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.insert(0, dir.join(SWF_NAME));
        }
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| format!("{} not found: put this program in the game's folder, or pass the path", SWF_NAME))
}

fn extract_abc(swf_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let buf = swf::decompress_swf(swf_bytes).map_err(|e| format!("not a readable SWF: {}", e))?;
    let parsed = swf::parse_swf(&buf).map_err(|e| format!("SWF parse error: {}", e))?;
    let mut blocks = vec![];
    for t in &parsed.tags {
        match t {
            swf::Tag::DoAbc2(d) => blocks.push(d.data.to_vec()),
            swf::Tag::DoAbc(d) => blocks.push(d.to_vec()),
            _ => {}
        }
    }
    if blocks.len() != 1 {
        return Err(format!("expected one ActionScript block, found {}", blocks.len()));
    }
    Ok(blocks.pop().unwrap())
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{:02x}", b)).collect()
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let swf_path = find_swf(args.swf)?;
    println!("reading {}", swf_path.display());
    let swf_bytes = std::fs::read(&swf_path).map_err(|e| format!("{}: {}", swf_path.display(), e))?;
    println!("  SWF sha256 {}", hex(&Sha256::digest(&swf_bytes)));
    let abc = extract_abc(&swf_bytes)?;

    let t0 = Instant::now();
    let progress = codegen::Progress::default();
    let module = std::thread::scope(|s| {
        let h = s.spawn(|| codegen::compile(&abc, codegen::Target::host(), args.threads, &progress));
        while !h.is_finished() {
            let (d, t) = (progress.done.load(Ordering::Relaxed), progress.total.load(Ordering::Relaxed));
            if t > 0 {
                eprint!("\r  compiling methods {}/{}", d, t);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        eprintln!();
        h.join().unwrap()
    })?;
    let bytes = module.serialize();
    let bodies = module.method_offsets.iter().filter(|&&o| o != abi::NO_BODY).count();
    println!(
        "  compiled {} methods ({} with bodies) in {:.1}s: {} KiB code, {} relocations, {} + {} inline caches",
        module.method_offsets.len(),
        bodies,
        t0.elapsed().as_secs_f64(),
        module.code.len() / 1024,
        module.relocs.len(),
        module.prop_caches,
        module.find_caches
    );
    println!("  module sha256 {}", hex(&Sha256::digest(&bytes)));
    if let Some(out) = args.module_out {
        std::fs::write(&out, &bytes).map_err(|e| format!("{}: {}", out.display(), e))?;
        println!("wrote {}", out.display());
    }
    let _ = Path::new(".");
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {}", e);
        std::process::exit(1);
    }
}
