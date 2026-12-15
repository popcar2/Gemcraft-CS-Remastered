//! Minimal PNG writer for screenshots (RGBA, zlib from flate2).

use std::io::Write;

fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut crc = flate2::Crc::new();
    crc.update(ty);
    crc.update(data);
    out.extend_from_slice(ty);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

/// Encode premultiplied 0xAARRGGBB pixels as an RGBA PNG.
pub fn encode(px: &[u32], w: u32, h: u32) -> Vec<u8> {
    let mut raw = Vec::with_capacity((w as usize * 4 + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0);
        for &p in &px[y * w as usize..(y + 1) * w as usize] {
            let c = crate::flash::bitmapdata::unmul(p);
            raw.extend_from_slice(&[(c >> 16) as u8, (c >> 8) as u8, c as u8, (c >> 24) as u8]);
        }
    }
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    let _ = z.write_all(&raw);
    let data = z.finish().unwrap_or_default();
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &data);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// Decode an 8-bit RGB or RGBA, non-interlaced PNG to straight RGBA bytes
/// (the kind AIR application icons are). Anything else gives None.
pub fn decode(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    use std::io::Read;
    let data = data.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    let (mut w, mut h, mut bpp, mut idat) = (0usize, 0usize, 0usize, Vec::new());
    let mut i = 0;
    while i + 8 <= data.len() {
        let len = u32::from_be_bytes(data[i..i + 4].try_into().ok()?) as usize;
        let body = data.get(i + 8..i + 8 + len)?;
        match &data[i + 4..i + 8] {
            b"IHDR" => {
                let (depth, color, interlace) = (*body.get(8)?, *body.get(9)?, *body.get(12)?);
                bpp = match (depth, color, interlace) {
                    (8, 6, 0) => 4,
                    (8, 2, 0) => 3,
                    _ => return None,
                };
                w = u32::from_be_bytes(body[0..4].try_into().ok()?) as usize;
                h = u32::from_be_bytes(body[4..8].try_into().ok()?) as usize;
            }
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        i += 12 + len;
    }
    if bpp == 0 || w == 0 || h == 0 || w > 4096 || h > 4096 {
        return None;
    }
    let stride = w * bpp;
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(&idat[..]).read_to_end(&mut raw).ok()?;
    if raw.len() < (stride + 1) * h {
        return None;
    }
    let mut prev = vec![0u8; stride];
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let filter = raw[y * (stride + 1)];
        let mut line = raw[y * (stride + 1) + 1..(y + 1) * (stride + 1)].to_vec();
        for x in 0..stride {
            let a = if x >= bpp { line[x - bpp] as i16 } else { 0 };
            let b = prev[x] as i16;
            let c = if x >= bpp { prev[x - bpp] as i16 } else { 0 };
            let add = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => (a + b) / 2,
                4 => {
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c }
                }
                _ => return None,
            };
            line[x] = line[x].wrapping_add(add as u8);
        }
        for px in line.chunks_exact(bpp) {
            out.extend_from_slice(&[px[0], px[1], px[2], if bpp == 4 { px[3] } else { 255 }]);
        }
        prev = line;
    }
    Some((w as u32, h as u32, out))
}
