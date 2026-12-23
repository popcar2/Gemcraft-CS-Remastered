//! Unpacks the game file (one deflate stream) on several threads.
//!
//! A deflate stream can only be read from its start, unless one knows a
//! place where a block begins and the 32 KiB of output before it. The first
//! launch notes such places while it unpacks, in an index kept next to the
//! translated code; later launches unpack the pieces between them at once.
//!
//! The index is not trusted: a piece must end exactly where the next one
//! begins, and leave exactly the 32 KiB the next one was given. The first
//! piece starts at the start of the stream, so the pieces then hold what
//! reading it from start to end gives. The index also names the file it is
//! for by a hash of its contents.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;

use miniz_oxide::inflate::core::{decompress, inflate_flags::*, BlockBoundaryState, DecompressorOxide};
use miniz_oxide::inflate::TINFLStatus;

const WINDOW: usize = 32 << 10;
/// Bytes of output per piece, at least.
const PIECE: usize = 2 << 20;
/// "FWS" or "CWS", the version and the unpacked length.
const HEADER: usize = 8;
/// The zlib header in front of the stream and the checksum after it.
const ZLIB: (usize, usize) = (2, 4);
const MAGIC: &[u8; 8] = b"gccsidx1";

const FLAGS: u32 = TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF | TINFL_FLAG_STOP_ON_BLOCK_BOUNDARY | TINFL_FLAG_IGNORE_ADLER32;

/// Where a block begins.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
struct Place {
    /// the next byte of the stream, and the bits left of the one before it
    at: usize,
    bits: u8,
    bit_buf: u8,
    /// bytes of output so far
    out: usize,
}

/// Places to start from, each with the output before it.
#[derive(PartialEq, Debug)]
pub struct Index {
    sha: [u8; 32],
    len: usize,
    places: Vec<(Place, Vec<u8>)>,
}

/// The deflate stream of a zlib-packed SWF and its unpacked length.
fn stream(file: &[u8]) -> Option<(&[u8], usize)> {
    let len = u32::from_le_bytes(file.get(4..HEADER)?.try_into().ok()?) as usize;
    let z = file.get(HEADER..)?;
    let zlib = z.len() > ZLIB.0 + ZLIB.1 && z[0] & 15 == 8 && z[1] & 0x20 == 0 && (z[0] as u32 * 256 + z[1] as u32) % 31 == 0;
    // (deflate packs at most about 1 to 1032: do not trust a length beyond)
    if !file.starts_with(b"CWS") || !zlib || len <= HEADER || len / 1100 > z.len() {
        return None;
    }
    Some((&z[ZLIB.0..], len - HEADER))
}

/// Go on from `p` to the next place `stop` accepts, or to the end of the
/// stream (None) if it comes first. `base`: output bytes before `out`.
fn run(z: &[u8], p: Place, out: &mut [u8], base: usize, mut stop: impl FnMut(&Place, &[u8]) -> bool) -> Result<Option<Place>, ()> {
    let mut d = DecompressorOxide::from_block_boundary_state(&BlockBoundaryState { num_bits: p.bits, bit_buf: p.bit_buf, ..Default::default() });
    let mut p = p;
    loop {
        let (status, read, written) = decompress(&mut d, z.get(p.at..).ok_or(())?, out, p.out - base, FLAGS);
        p.at += read;
        p.out += written;
        match status {
            TINFLStatus::BlockBoundary => {
                let b = d.block_boundary_state().ok_or(())?;
                (p.bits, p.bit_buf) = (b.num_bits, b.bit_buf);
                if stop(&p, out) {
                    return Ok(Some(p));
                }
            }
            TINFLStatus::Done if p.out - base == out.len() => return Ok(None),
            _ => return Err(()),
        }
    }
}

/// Unpack from start to end, noting places to start from.
pub fn whole(file: &[u8], sha: [u8; 32]) -> Option<(Vec<u8>, Index)> {
    let (z, len) = stream(file)?;
    let mut out = vec![0u8; len];
    let mut places = Vec::new();
    let mut last = 0;
    run(z, Place::default(), &mut out, 0, |p, out| {
        if p.out >= last + PIECE {
            last = p.out;
            places.push((*p, out[p.out - WINDOW..p.out].to_vec()));
        }
        false
    })
    .ok()?;
    let sum = u32::from_be_bytes(file[file.len() - ZLIB.1..].try_into().ok()?);
    let good = adler32(&out) == sum;
    good.then_some((out, Index { sha, len, places }))
}

fn adler32(b: &[u8]) -> u32 {
    let (mut a, mut s) = (1u32, 0u32);
    // (as many as fit before the sums could overflow)
    for part in b.chunks(5552) {
        for &x in part {
            a += x as u32;
            s += a;
        }
        (a, s) = (a % 65521, s % 65521);
    }
    s << 16 | a
}

/// Unpack with an index, on up to `threads` threads. None if it does not fit
/// the file.
pub fn pieces(file: &[u8], index: &Index, threads: usize) -> Option<Vec<u8>> {
    let (z, len) = stream(file)?;
    let n = index.places.len() + 1;
    let start = |i: usize| if i == 0 { Place::default() } else { index.places[i - 1].0 };
    let end = |i: usize| if i + 1 < n { index.places[i].0.out } else { len };
    if index.len != len || !(1..n).all(|i| start(i).out >= start(i - 1).out + WINDOW) || start(n - 1).out > len {
        return None;
    }
    let mut out = vec![0u8; len];
    let mut todo = Vec::with_capacity(n);
    let mut rest = &mut out[..];
    for i in 0..n {
        let (a, b) = rest.split_at_mut(end(i) - start(i).out);
        todo.push(Mutex::new(a));
        rest = b;
    }
    let (next, bad) = (AtomicUsize::new(0), AtomicBool::new(false));
    let work = || {
        let mut buf = Vec::new();
        loop {
            let i = next.fetch_add(1, Relaxed);
            if i >= n || bad.load(Relaxed) {
                break;
            }
            let mut to = todo[i].lock().unwrap();
            let (from, before) = (start(i), if i == 0 { &[][..] } else { &index.places[i - 1].1[..] });
            // the output before it, then its own
            buf.resize(before.len() + to.len(), 0);
            buf[..before.len()].copy_from_slice(before);
            let goal = (i + 1 < n).then(|| start(i + 1));
            let got = run(z, from, &mut buf, from.out - before.len(), |p, _| Some(*p) == goal);
            if got != Ok(goal) {
                bad.store(true, Relaxed);
                break;
            }
            to.copy_from_slice(&buf[before.len()..]);
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads.min(n) {
            // (without the thread the others do its part)
            let _ = std::thread::Builder::new().name("unpack".into()).spawn_scoped(s, work);
        }
        work();
    });
    drop(todo);
    let joined = index.places.iter().all(|(p, w)| out[p.out - WINDOW..p.out] == w[..]);
    (!bad.into_inner() && joined).then_some(out)
}

impl Index {
    pub fn is_for(&self, sha: &[u8]) -> bool {
        self.sha == sha
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = MAGIC.to_vec();
        v.extend_from_slice(&self.sha);
        v.extend_from_slice(&(self.len as u64).to_le_bytes());
        for (p, w) in &self.places {
            v.extend_from_slice(&(p.at as u64).to_le_bytes());
            v.extend_from_slice(&(p.out as u64).to_le_bytes());
            v.extend_from_slice(&[p.bits, p.bit_buf]);
            v.extend_from_slice(w);
        }
        v
    }

    pub fn from_bytes(b: &[u8]) -> Option<Index> {
        let num = |b: &[u8]| usize::try_from(u64::from_le_bytes(b.try_into().ok()?)).ok();
        let (head, rest) = b.split_at_checked(48)?;
        let parts = rest.chunks_exact(18 + WINDOW);
        if &head[..8] != MAGIC || !parts.remainder().is_empty() {
            return None;
        }
        let place = |b: &[u8]| {
            let p = Place { at: num(&b[..8])?, out: num(&b[8..16])?, bits: b[16], bit_buf: b[17] };
            (p.bits < 8).then(|| (p, b[18..].to_vec()))
        };
        Some(Index { sha: head[8..40].try_into().ok()?, len: num(&head[40..])?, places: parts.map(place).collect::<Option<_>>()? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn packed(n: usize) -> (Vec<u8>, Vec<u8>) {
        // text-like, noisy and empty stretches
        let mut seed = 1u32;
        let data: Vec<u8> = (0..n)
            .map(|i| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                match (i >> 16) % 3 {
                    0 => b"some words again "[(i + (seed >> 28) as usize) % 17],
                    1 => (seed >> 16) as u8,
                    _ => 0,
                }
            })
            .collect();
        let mut file = b"CWS\x1c".to_vec();
        file.extend_from_slice(&((n + 8) as u32).to_le_bytes());
        let mut e = flate2::write::ZlibEncoder::new(file, flate2::Compression::default());
        e.write_all(&data).unwrap();
        (e.finish().unwrap(), data)
    }

    #[test]
    fn pieces_give_the_whole() {
        let (file, data) = packed(9 << 20);
        let (out, index) = whole(&file, [7; 32]).unwrap();
        assert!(out == data && index.places.len() >= 3);
        let index = Index::from_bytes(&index.to_bytes()).unwrap();
        assert!(index.is_for(&[7; 32]) && !index.is_for(&[8; 32]));
        for threads in [1, 3, 16] {
            assert!(pieces(&file, &index, threads).unwrap() == data);
        }
    }

    #[test]
    fn a_wrong_index_or_file_is_refused() {
        let (file, data) = packed(5 << 20);
        let (_, index) = whole(&file, [0; 32]).unwrap();
        let bytes = index.to_bytes();
        assert!(Index::from_bytes(&bytes[..bytes.len() - 1]).is_none());
        // a change anywhere: refused, or without effect
        for at in (48..bytes.len()).step_by(3001).chain(48..66) {
            let mut b = bytes.clone();
            b[at] ^= 5;
            if let Some(out) = Index::from_bytes(&b).and_then(|i| pieces(&file, &i, 4)) {
                assert!(out == data, "changed byte {at}");
            }
        }
        for cut in [0, 5, 9, 20, file.len() / 2, file.len() - 10] {
            assert!(whole(&file[..cut], [0; 32]).is_none());
            assert!(pieces(&file[..cut], &index, 4).is_none());
        }
        let mut bad = file.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(whole(&bad, [0; 32]).is_none());
    }
}
