//! AVM2 bytecode -> native machine code, via Cranelift.
//!
//! Output is deterministic: the target ISA is fixed (x86-64-v2, never the
//! host CPU), methods are assembled in index order, and nothing depends on
//! thread scheduling, timestamps or hash-map iteration order.

pub mod analyze;
pub mod classes;
pub mod types;
pub mod translate;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cranelift_codegen::binemit::Reloc;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::{ExternalName, UserExternalName};
use cranelift_codegen::isa::{self, OwnedTargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{Context, RelocTarget};
use cranelift_frontend::FunctionBuilderContext;
use swf::avm2::types::AbcFile;

pub use translate::ModuleInfo;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    LinuxX64,
    WindowsX64,
}

impl Target {
    pub fn host() -> Target {
        if cfg!(windows) {
            Target::WindowsX64
        } else {
            Target::LinuxX64
        }
    }
    fn triple(self) -> &'static str {
        match self {
            Target::LinuxX64 => "x86_64-unknown-linux-gnu",
            Target::WindowsX64 => "x86_64-pc-windows-gnu",
        }
    }
}

pub fn make_isa(target: Target) -> Result<OwnedTargetIsa, String> {
    let mut flags = settings::builder();
    let set = |b: &mut settings::Builder, k: &str, v: &str| b.set(k, v).map_err(|e| format!("{}: {}", k, e));
    set(&mut flags, "opt_level", "speed")?;
    set(&mut flags, "is_pic", "false")?;
    let verify = std::env::var_os("GCCS_VERIFY").is_some();
    set(&mut flags, "enable_verifier", if verify { "true" } else { "false" })?;
    set(&mut flags, "enable_probestack", "true")?;
    set(&mut flags, "probestack_strategy", "inline")?;
    set(&mut flags, "preserve_frame_pointers", "true")?;
    let mut ib = isa::lookup_by_name(target.triple()).map_err(|e| e.to_string())?;
    // x86-64-v2 baseline, fixed so output never depends on the build machine
    for f in ["has_sse3", "has_ssse3", "has_sse41", "has_sse42", "has_popcnt"] {
        ib.set(f, "true").map_err(|e| format!("{}: {}", f, e))?;
    }
    ib.finish(settings::Flags::new(flags)).map_err(|e| e.to_string())
}

pub struct Progress {
    pub done: AtomicUsize,
    pub total: AtomicUsize,
}

impl Default for Progress {
    fn default() -> Self {
        Progress { done: AtomicUsize::new(0), total: AtomicUsize::new(0) }
    }
}

struct Compiled {
    code: Vec<u8>,
    relocs: Vec<(u32, u8, u32)>, // (offset in function, abi::RELOC_*, index)
}

/// Compile every method body in `abc_bytes` into a module.
pub fn compile(abc_bytes: &[u8], target: Target, threads: usize, progress: &Progress) -> Result<abi::Module, String> {
    let abc: AbcFile = swf::avm2::read::Reader::new(abc_bytes).read().map_err(|e| format!("ABC parse error: {}", e))?;
    let isa = make_isa(target)?;
    let cc = isa.default_call_conv();
    let n = abc.methods.len();

    // pass 1: analysis + deterministic cache-id allocation
    let mut analyses = Vec::with_capacity(n);
    let (mut pc, mut fc) = (0u32, 0u32);
    let mut bases = Vec::with_capacity(n);
    for (mi, m) in abc.methods.iter().enumerate() {
        match m.body {
            Some(bi) => {
                let body = &abc.method_bodies[bi.0 as usize];
                let an = analyze::analyze(&abc, body, mi as u32)?;
                let (p, f) = translate::count_caches(&an);
                bases.push((pc, fc));
                pc += p;
                fc += f;
                analyses.push(Some(an));
            }
            None => {
                bases.push((pc, fc));
                analyses.push(None);
            }
        }
    }
    progress.total.store(n, Ordering::Relaxed);
    let info = ModuleInfo::new(&abc, analyses);
    let analyses = &info.analyses;

    // pass 2: translate + compile in parallel
    let results: Vec<Mutex<Option<Result<Compiled, String>>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    // the biggest first, so that none is left running alone at the end
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&mi| std::cmp::Reverse(analyses[mi].as_ref().map_or(0, |a| a.insns.len())));
    let threads = threads.max(1);
    let isa = Arc::new(isa);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut fctx = FunctionBuilderContext::new();
                let mut ctx = Context::new();
                loop {
                    let Some(&mi) = order.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                    let r = match &analyses[mi] {
                        None => Ok(Compiled { code: vec![], relocs: vec![] }),
                        Some(an) => {
                            let (pb, fb) = bases[mi];
                            let func = translate::translate(&info, mi as u32, an, cc, pb, fb, &mut fctx, isa.frontend_config());
                            ctx.clear();
                            ctx.func = func;
                            let compiled = match ctx.compile(&**isa, &mut ControlPlane::default()) {
                                Ok(cc) => Ok((cc.code_buffer().to_vec(), cc.buffer.relocs().to_vec())),
                                Err(e) => Err(format!("method {}: codegen error: {:?}", mi, e)),
                            };
                            compiled.and_then(|(code, raw)| {
                                let mut relocs = vec![];
                                for r in raw {
                                    let target = match &r.target {
                                        RelocTarget::ExternalName(ExternalName::User(u)) => {
                                            let UserExternalName { namespace, index } =
                                                ctx.func.params.user_named_funcs()[*u].clone();
                                            match namespace {
                                                translate::NS_METHOD => Some((abi::RELOC_METHOD, index)),
                                                translate::NS_CLASS => Some((abi::RELOC_CLASS, index)),
                                                translate::NS_IMPORT => Some((abi::RELOC_IMPORT, index)),
                                                translate::NS_PROP_CACHE => Some((abi::RELOC_PROP_CACHE, index)),
                                                translate::NS_FIND_CACHE => Some((abi::RELOC_FIND_CACHE, index)),
                                                _ => None,
                                            }
                                        }
                                        _ => None,
                                    };
                                    match (matches!(r.kind, Reloc::Abs8), target, r.addend) {
                                        (true, Some((kind, t)), 0) => relocs.push((r.offset, kind, t)),
                                        _ => {
                                            return Err(format!(
                                                "method {}: unsupported relocation {:?} -> {:?}",
                                                mi, r.kind, r.target
                                            ))
                                        }
                                    }
                                }
                                Ok(Compiled { code, relocs })
                            })
                        }
                    };
                    *results[mi].lock().unwrap() = Some(r);
                    progress.done.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });

    // pass 3: assemble in index order
    let mut module = abi::Module {
        abc_hash: swf_hash(abc_bytes),
        method_offsets: Vec::with_capacity(n),
        prop_caches: pc,
        find_caches: fc,
        slot_sums: info.classes.slot_sums(),
        code: Vec::new(),
        relocs: Vec::new(),
    };
    for (mi, slot) in results.into_iter().enumerate() {
        let c = slot.into_inner().unwrap().ok_or_else(|| format!("method {} was not compiled", mi))??;
        if analyses[mi].is_none() {
            module.method_offsets.push(abi::NO_BODY);
            continue;
        }
        while module.code.len() % 16 != 0 {
            module.code.push(0xCC);
        }
        let base = module.code.len() as u32;
        module.method_offsets.push(base);
        module.code.extend_from_slice(&c.code);
        for (off, kind, target) in c.relocs {
            module.relocs.push((base + off, kind, target));
        }
    }
    Ok(module)
}

/// Developer aid: compile one method as compile() does and return its code
/// with (start, end, bytecode position) ranges of the machine code.
pub fn srcmap(abc_bytes: &[u8], target: Target, mi: usize) -> Result<(Vec<u8>, Vec<(u32, u32, u32)>), String> {
    let abc: AbcFile = swf::avm2::read::Reader::new(abc_bytes).read().map_err(|e| format!("ABC parse error: {}", e))?;
    let isa = make_isa(target)?;
    let mut analyses = Vec::new();
    let (mut pc, mut fc, mut base) = (0u32, 0u32, (0, 0));
    for (i, m) in abc.methods.iter().enumerate() {
        if i == mi {
            base = (pc, fc);
        }
        analyses.push(match m.body {
            Some(bi) => {
                let an = analyze::analyze(&abc, &abc.method_bodies[bi.0 as usize], i as u32)?;
                let (p, f) = translate::count_caches(&an);
                pc += p;
                fc += f;
                Some(an)
            }
            None => None,
        });
    }
    let info = ModuleInfo::new(&abc, analyses);
    let an = info.analyses[mi].as_ref().ok_or("no body")?;
    let mut fctx = FunctionBuilderContext::new();
    let mut ctx = Context::new();
    ctx.func = translate::translate(&info, mi as u32, an, isa.default_call_conv(), base.0, base.1, &mut fctx, isa.frontend_config());
    let b0 = ctx.func.params.base_srcloc();
    let cc = ctx.compile(&*isa, &mut ControlPlane::default()).map_err(|e| format!("{:?}", e))?;
    let map = cc.buffer.get_srclocs_sorted().iter().map(|l| (l.start, l.end, if l.loc.is_abs() { l.loc.as_abs().bits() } else { l.loc.relocate(b0).bits() })).collect();
    Ok((cc.code_buffer().to_vec(), map))
}

pub fn swf_hash(abc: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in abc {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
