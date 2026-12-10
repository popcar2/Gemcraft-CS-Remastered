//! gccs-native: a native player for GemCraft: Chasing Shadows.
//!
//! Put this executable in the game's folder and run it. It translates the
//! game's ActionScript into native code on first launch (cached afterwards)
//! and runs the game without Flash or AIR.

mod abcrt;
mod builtins;
mod conv;
mod errors;
mod gc;
mod imports;
mod launch;
mod loader;
mod log;
mod object;
mod props;
mod vm;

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
    match props::construct_value(cls, &[]) {
        Ok(v) => Ok(v),
        Err(_) => {
            report_uncaught("constructing the document class");
            Err("the document class constructor failed".into())
        }
    }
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
    Ok(())
}

fn main() {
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
    if opts.api_report {
        if let Err(e) = api_report(&game.abc) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }
    match boot(&game) {
        Ok(doc) => {
            let n = vm().missing.len();
            eprintln!("booted: document object {:?}; {} unimplemented API(s) reported", doc, n);
            let (o, s) = vm().collect();
            eprintln!("gc: freed {o} objects, {s} strings");
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}
