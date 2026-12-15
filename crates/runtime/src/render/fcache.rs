//! A memo of filtered layers between frames.
//!
//! Flash caches a filtered display object as a bitmap and filters it again
//! only when it changes. Here the unfiltered layer is still drawn every
//! frame (drawing is cheap next to blurring), but the filters themselves
//! are a pure function of the layer's pixels, its size and the filter
//! parameters: a layer that hashes the same as one filtered recently gets
//! that result back. Nothing has to track what changed, and the output is
//! the same as filtering again (up to a 128-bit hash collision).
//!
//! Entries not used for a few frames are dropped; the memo has a size cap.

use super::filters::Filter;
use std::sync::Mutex;

/// Layers smaller than this are filtered directly (hashing and copying
/// would cost about as much).
const MIN_PIXELS: usize = 4096;
/// Frames an entry may go unused before it is dropped.
const KEEP_FRAMES: u64 = 3;
/// Most bytes of filtered pixels kept.
const MAX_BYTES: usize = 96 << 20;

struct Entry {
    key: (u64, u64),
    used: u64,
    out: Vec<u32>,
}

struct Memo {
    frame: u64,
    bytes: usize,
    entries: Vec<Entry>,
}

static MEMO: Mutex<Memo> = Mutex::new(Memo { frame: 0, bytes: 0, entries: Vec::new() });

pub fn bytes() -> usize {
    MEMO.lock().unwrap().bytes
}

/// 128-bit hash of the layer, its width and the filters.
fn key(px: &[u32], w: usize, filters: &[Filter]) -> (u64, u64) {
    const K1: u64 = 0x9E37_79B9_7F4A_7C15;
    const K2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    let mix = |h: u64, v: u64, k: u64| (h ^ v).wrapping_mul(k).rotate_left(29);
    let mut a = 0x243F_6A88_85A3_08D3u64 ^ (w as u64) ^ ((px.len() as u64) << 32);
    let mut b = 0x1319_8A2E_0370_7344u64 ^ (px.len() as u64);
    let (pairs, rest) = px.as_chunks::<2>();
    for p in pairs {
        let v = (p[0] as u64) | ((p[1] as u64) << 32);
        a = mix(a, v, K1);
        b = mix(b, v.rotate_left(17), K2);
    }
    for &p in rest {
        a = mix(a, p as u64, K1);
        b = mix(b, p as u64, K2);
    }
    // the filters' parameters, through their exact debug form
    for byte in format!("{filters:?}").bytes() {
        a = mix(a, byte as u64, K1);
        b = mix(b, byte as u64 ^ 0xFF, K2);
    }
    (a ^ (a >> 31), b ^ (b >> 33))
}

/// Apply `filters` to the layer in place, reusing an earlier result for the
/// same input when there is one.
pub fn apply(filters: &[Filter], buf: &mut [u32], w: usize, h: usize) {
    let run = |buf: &mut [u32]| {
        for f in filters {
            super::filters::apply(f, buf, w, h);
        }
    };
    if filters.is_empty() {
        return;
    }
    if buf.len() < MIN_PIXELS || !enabled() {
        run(buf);
        return;
    }
    let k = key(buf, w, filters);
    {
        let mut m = MEMO.lock().unwrap();
        let frame = m.frame;
        if let Some(e) = m.entries.iter_mut().find(|e| e.key == k && e.out.len() == buf.len()) {
            e.used = frame;
            buf.copy_from_slice(&e.out);
            return;
        }
    }
    run(buf);
    let mut m = MEMO.lock().unwrap();
    let bytes = buf.len() * 4;
    if bytes > MAX_BYTES / 4 {
        return;
    }
    // make room: drop the least recently used entries
    while m.bytes + bytes > MAX_BYTES && !m.entries.is_empty() {
        let i = (0..m.entries.len()).min_by_key(|&i| m.entries[i].used).unwrap();
        let e = m.entries.swap_remove(i);
        m.bytes -= e.out.len() * 4;
    }
    let frame = m.frame;
    m.bytes += bytes;
    m.entries.push(Entry { key: k, used: frame, out: buf.to_vec() });
}

/// Start a frame of the stage: forget entries unused for a while.
pub fn next_frame() {
    let mut m = MEMO.lock().unwrap();
    m.frame += 1;
    let frame = m.frame;
    let before = m.entries.len();
    m.entries.retain(|e| frame - e.used <= KEEP_FRAMES);
    if m.entries.len() != before {
        m.bytes = m.entries.iter().map(|e| e.out.len() * 4).sum();
    }
}

/// GCCS_NO_FILTER_CACHE=1 filters every layer every frame (for checks).
fn enabled() -> bool {
    !crate::log::env_flag!("GCCS_NO_FILTER_CACHE")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_result_equals_fresh_filtering() {
        let (w, h) = (80usize, 70usize);
        let mut src = vec![0u32; w * h];
        for y in 20..50 {
            for x in 10..60 {
                src[y * w + x] = 0xFF30_6090;
            }
        }
        let f = [Filter::Blur { bx: 6.0, by: 6.0, q: 2 }];
        let mut fresh = src.clone();
        super::super::filters::apply(&f[0], &mut fresh, w, h);
        let mut a = src.clone();
        apply(&f, &mut a, w, h);
        let mut b = src.clone();
        apply(&f, &mut b, w, h);
        assert_eq!(a, fresh);
        assert_eq!(b, fresh);
        // a different filter on the same pixels is not confused with it
        let g = [Filter::Blur { bx: 7.0, by: 6.0, q: 2 }];
        let mut c = src.clone();
        apply(&g, &mut c, w, h);
        assert_ne!(c, fresh);
    }
}
