//! GCCS_MEM_STATS=N: every N game frames, a census of everything the
//! runtime keeps (objects by class, strings, bitmaps and their copies and
//! logs, listeners, caches), to find what grows during a long battle.

use crate::flash::bitmapdata::BmpData;
use crate::object::ObjKind;
use crate::vm::vm;

fn every() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("GCCS_MEM_STATS").ok().and_then(|v| v.parse().ok()).unwrap_or(0))
}

/// After game frame `frame` (on the game thread).
pub fn tick(frame: u32) {
    let n = every();
    if n == 0 || frame % n != 0 {
        return;
    }
    let t0 = crate::clock::ticks();
    let (freed, freed_s) = vm().collect();
    let gc_ms = crate::clock::ticks_to_ms(crate::clock::ticks().wrapping_sub(t0));
    let v = vm();
    let mut by: rustc_hash::FxHashMap<&str, usize> = Default::default();
    let (mut elems, mut dynp) = (0usize, 0usize);
    let (mut bmps, mut px, mut hi, mut ops, mut turns) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut logs: Vec<(usize, u32, u32)> = Vec::new();
    let mut listeners = 0usize;
    let mut arrays: Vec<usize> = Vec::new();
    for &o in &v.heap.objects {
        let o = unsafe { &*o };
        let name = if o.class.is_null() { "(no class)" } else { o.class().full_name.as_str() };
        *by.entry(name).or_default() += 1;
        dynp += o.dynp.as_ref().map_or(0, |d| d.keys.len());
        match &o.kind {
            ObjKind::Array(a) => {
                elems += a.len();
                arrays.push(a.len());
            }
            ObjKind::Vector(a) => elems += a.items.len(),
            _ => {}
        }
        if let Some(b) = o.native::<BmpData>() {
            bmps += 1;
            let (p, h) = b.memory();
            px += p;
            hi += h;
            turns += b.turns.len();
            if let Some(l) = &b.log {
                ops += l.ops.len();
                logs.push((l.ops.len(), b.w, b.h));
            }
        }
        if let Some(f) = crate::flash::events::flash_data(o) {
            listeners += f.listeners.len();
        }
    }
    logs.sort_unstable_by(|a, b| b.cmp(a));
    logs.truncate(4);
    arrays.sort_unstable_by(|a, b| b.cmp(a));
    arrays.truncate(6);
    let mut top: Vec<_> = by.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let mib = |b: usize| b as f64 / (1 << 20) as f64;
    eprintln!(
        "[mem] frame {frame}: {} objects (gc freed {freed}, {freed_s} strings in {gc_ms:.1} ms), {} strings ({} interned), {elems} elements, {dynp} dynamic, {listeners} listeners; {bmps} bitmaps {:.0} MiB + {:.0} MiB copies, {ops} logged ops {logs:?}, {turns} turns; longest arrays {arrays:?}",
        v.heap.objects.len(),
        v.heap.strings.len(),
        v.interned.len(),
        mib(px * 4),
        mib(hi * 4),
    );
    let s: Vec<String> = top.iter().take(24).map(|(k, n)| format!("{} {n}", k.rsplit("::").next().unwrap_or(k))).collect();
    eprintln!("[mem]   {}", s.join(", "));
}
