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

/// GCCS_MEM_STATS: the process's resident memory at a point of the start.
pub fn mark(what: &str) {
    if every() != 0 {
        let rss = std::fs::read_to_string("/proc/self/statm").ok().and_then(|s| s.split_whitespace().nth(1)?.parse::<usize>().ok()).map_or(0, |p| p * 4096 >> 20);
        eprintln!("[mem] {what}: rss {rss} MiB, {:.0} ms", crate::clock::now_ms());
    }
}

/// After game frame `frame` (on the game thread).
pub fn tick(frame: u32) {
    let n = every();
    if n == 0 || frame % n != 0 {
        return;
    }
    let t0 = crate::clock::ticks();
    let (freed, freed_s) = vm().collect_now();
    let gc_ms = crate::clock::ticks_to_ms(crate::clock::ticks().wrapping_sub(t0));
    let v = vm();
    let mut by: rustc_hash::FxHashMap<&str, usize> = Default::default();
    let (mut elems, mut dynp) = (0usize, 0usize);
    let (mut bmps, mut px, mut hi, mut ops, mut turns) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut logs: Vec<(usize, u32, u32)> = Vec::new();
    let mut listeners = 0usize;
    let mut big: Vec<(usize, u32, u32, Option<(u32, u32)>, bool, bool)> = Vec::new();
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
            big.push((p + h, b.w, b.h, b.hi.as_deref().map(|h| (h.w, h.h)), b.disposed, b.log.is_some()));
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
        "[mem] frame {frame} (rss {} MiB): {} objects (gc freed {freed}, {freed_s} strings in {gc_ms:.1} ms), {} strings ({} interned), {elems} elements, {dynp} dynamic, {listeners} listeners; {bmps} bitmaps {:.0} MiB + {:.0} MiB copies ({:.0} MiB counted), {ops} logged ops {logs:?}, {turns} turns; longest arrays {arrays:?}",
        std::fs::read_to_string("/proc/self/statm").ok().and_then(|s| s.split_whitespace().nth(1)?.parse::<usize>().ok()).map_or(0, |p| p * 4096 >> 20),
        v.heap.objects.len(),
        v.heap.strings.len(),
        v.interned.len(),
        mib(px * 4),
        mib(hi * 4),
        mib(crate::flash::bitmapdata::hi_usage().1),
    );
    big.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    {
        let mut g: rustc_hash::FxHashMap<(u32, u32, bool, bool), (usize, usize)> = Default::default();
        for &(n, w, h, hi, d, l) in &big {
            let e = g.entry((w, h, hi.is_some(), d || l)).or_default();
            e.0 += 1;
            e.1 += n;
        }
        let mut g: Vec<_> = g.into_iter().collect();
        g.sort_by(|a, b| b.1.1.cmp(&a.1.1));
        let s: Vec<String> = g.iter().take(14).map(|((w, h, hi, dl), (c, n))| format!("{c}x {w}x{h}{}{} = {:.0}M", if *hi { " hi" } else { "" }, if *dl { " disp/log" } else { "" }, mib(n * 4))).collect();
        eprintln!("[mem]   bitmap groups: {}", s.join(", "));
    }
    let s: Vec<String> = big.iter().take(16).map(|(n, w, h, hi, lazy, log)| format!("{:.1}M {w}x{h}{}{}{}", mib(n * 4), hi.map_or(String::new(), |(a, b)| format!(" hi {a}x{b}")), if *lazy { " disposed" } else { "" }, if *log { " log" } else { "" })).collect();
    let (sn, sb) = crate::flash::bitmapdata::sym_cache_bytes();
    let (spare, scratch) = crate::render::work::spare_bytes();
    eprintln!("[mem]   caches: {sn} decoded library bitmaps {:.0} MiB, their smaller copies {:.0} MiB, filter memo {:.0} MiB, spare planes {:.0} MiB, scratch {:.0} MiB", mib(sb), mib(crate::render::paint::mip_kept_bytes()), mib(crate::render::fcache::bytes()), mib(spare), mib(scratch));
    eprintln!("[mem]   biggest bitmaps: {}", s.join(", "));
    let s: Vec<String> = top.iter().take(24).map(|(k, n)| format!("{} {n}", k.rsplit("::").next().unwrap_or(k))).collect();
    eprintln!("[mem]   {}", s.join(", "));
}
