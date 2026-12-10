//! flash.utils.ByteArray.

use std::io::{Read, Write};

use super::*;
use crate::errors::{throw_error, ErrKind};

#[derive(Default)]
pub struct ByteArrayData {
    pub data: Vec<u8>,
    pub pos: usize,
    pub little: bool,
    /// set for a FileStream: the open file, written back on close
    pub file: Option<Box<FileBinding>>,
}

pub struct FileBinding {
    pub path: std::path::PathBuf,
    pub writable: bool,
}

pub fn ba(this: Val) -> RF<&'static mut ByteArrayData> {
    match this.as_obj().map(|o| &mut o.kind) {
        Some(ObjKind::ByteArray(b)) => Ok(b),
        _ => Err(throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not a ByteArray.")),
    }
}

impl ByteArrayData {
    fn take(&mut self, n: usize) -> RF<&[u8]> {
        if self.pos + n > self.data.len() {
            return Err(throw_error(ErrKind::Eof, "Error #2030: End of file was encountered."));
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn get<const N: usize>(&mut self) -> RF<[u8; N]> {
        let little = self.little;
        let mut b: [u8; N] = self.take(N)?.try_into().unwrap();
        if !little {
            b.reverse();
        }
        Ok(b) // little-endian order
    }
    pub fn put(&mut self, bytes: &[u8]) {
        let end = self.pos + bytes.len();
        if end > self.data.len() {
            self.data.resize(end, 0);
        }
        self.data[self.pos..end].copy_from_slice(bytes);
        self.pos = end;
    }
    fn put_n<const N: usize>(&mut self, mut le: [u8; N]) {
        if !self.little {
            le.reverse();
        }
        self.put(&le);
    }
}

fn read_utf_bytes(b: &mut ByteArrayData, n: usize) -> R {
    let bytes = b.take(n)?;
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    // Flash stops at the first NUL
    let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
    let s = String::from_utf8_lossy(&bytes[..end]).into_owned();
    ok_str(&s)
}

fn compress_algo(a: &[Val]) -> RF<String> {
    Ok(if arg(a, 0).is_undef() { "zlib".into() } else { arg_string(a, 0)? })
}

fn compress(this: Val, algo: &str) -> R {
    let b = ba(this)?;
    let out = match algo {
        "deflate" => {
            let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(&b.data).ok();
            e.finish().unwrap_or_default()
        }
        _ => {
            let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(&b.data).ok();
            e.finish().unwrap_or_default()
        }
    };
    b.pos = out.len();
    b.data = out;
    Ok(Val::UNDEF)
}

fn uncompress(this: Val, algo: &str) -> R {
    let b = ba(this)?;
    let mut out = Vec::new();
    let ok = match algo {
        "deflate" => flate2::read::DeflateDecoder::new(&b.data[..]).read_to_end(&mut out).is_ok(),
        _ => flate2::read::ZlibDecoder::new(&b.data[..]).read_to_end(&mut out).is_ok(),
    };
    if !ok {
        return Err(throw_error(ErrKind::Io, "Error #2058: There was an error decompressing the data."));
    }
    b.data = out;
    b.pos = 0;
    Ok(Val::UNDEF)
}

pub fn install() {
    let c = define_class("flash.utils", "ByteArray", vm().core.object);
    unsafe { (*c).alloc = Some(|_| ObjKind::ByteArray(ByteArrayData::default())) };
    accessor(
        c,
        "length",
        |t, _| Ok(Val::uint(ba(t)?.data.len() as u32)),
        |t, a| {
            let n = conv::to_uint32(arg(a, 0))? as usize;
            let b = ba(t)?;
            b.data.resize(n, 0);
            b.pos = b.pos.min(n);
            Ok(Val::UNDEF)
        },
    );
    accessor(
        c,
        "position",
        |t, _| Ok(Val::uint(ba(t)?.pos as u32)),
        |t, a| {
            ba(t)?.pos = conv::to_uint32(arg(a, 0))? as usize;
            Ok(Val::UNDEF)
        },
    );
    getter(c, "bytesAvailable", |t, _| {
        let b = ba(t)?;
        Ok(Val::uint(b.data.len().saturating_sub(b.pos) as u32))
    });
    accessor(
        c,
        "endian",
        |t, _| ok_str(if ba(t)?.little { "littleEndian" } else { "bigEndian" }),
        |t, a| {
            ba(t)?.little = arg_string(a, 0)? == "littleEndian";
            Ok(Val::UNDEF)
        },
    );
    accessor(c, "objectEncoding", |_, _| Ok(Val::int(3)), |_, _| Ok(Val::UNDEF));
    method(c, "clear", |t, _| {
        let b = ba(t)?;
        b.data.clear();
        b.pos = 0;
        Ok(Val::UNDEF)
    });
    method(c, "readBoolean", |t, _| Ok(Val::bool(ba(t)?.take(1)?[0] != 0)));
    method(c, "readByte", |t, _| Ok(Val::int(ba(t)?.take(1)?[0] as i8 as i32)));
    method(c, "readUnsignedByte", |t, _| Ok(Val::int(ba(t)?.take(1)?[0] as i32)));
    method(c, "readShort", |t, _| Ok(Val::int(i16::from_le_bytes(ba(t)?.get::<2>()?) as i32)));
    method(c, "readUnsignedShort", |t, _| Ok(Val::int(u16::from_le_bytes(ba(t)?.get::<2>()?) as i32)));
    method(c, "readInt", |t, _| Ok(Val::int(i32::from_le_bytes(ba(t)?.get::<4>()?))));
    method(c, "readUnsignedInt", |t, _| Ok(Val::uint(u32::from_le_bytes(ba(t)?.get::<4>()?))));
    method(c, "readFloat", |t, _| Ok(Val::num(f32::from_le_bytes(ba(t)?.get::<4>()?) as f64)));
    method(c, "readDouble", |t, _| Ok(Val::num(f64::from_le_bytes(ba(t)?.get::<8>()?))));
    method(c, "readUTF", |t, _| {
        let b = ba(t)?;
        let n = u16::from_le_bytes(b.get::<2>()?) as usize;
        read_utf_bytes(b, n)
    });
    method(c, "readUTFBytes", |t, a| {
        let n = conv::to_uint32(arg(a, 0))? as usize;
        read_utf_bytes(ba(t)?, n)
    });
    method(c, "readMultiByte", |t, a| {
        let n = conv::to_uint32(arg(a, 0))? as usize;
        read_utf_bytes(ba(t)?, n)
    });
    method(c, "readBytes", |t, a| {
        let dst = arg(a, 0);
        let off = arg_int(a, 1, 0)? as usize;
        let len = arg_int(a, 2, 0)? as usize;
        let src = ba(t)?;
        let n = if len == 0 { src.data.len().saturating_sub(src.pos) } else { len };
        let bytes = src.take(n)?.to_vec();
        let d = ba(dst)?;
        let saved = d.pos;
        d.pos = off;
        d.put(&bytes);
        d.pos = saved;
        Ok(Val::UNDEF)
    });
    method(c, "writeBoolean", |t, a| {
        ba(t)?.put(&[arg_bool(a, 0, false) as u8]);
        Ok(Val::UNDEF)
    });
    method(c, "writeByte", |t, a| {
        ba(t)?.put(&[arg_int(a, 0, 0)? as u8]);
        Ok(Val::UNDEF)
    });
    method(c, "writeShort", |t, a| {
        let v = arg_int(a, 0, 0)? as i16;
        ba(t)?.put_n(v.to_le_bytes());
        Ok(Val::UNDEF)
    });
    method(c, "writeInt", |t, a| {
        let v = arg_int(a, 0, 0)?;
        ba(t)?.put_n(v.to_le_bytes());
        Ok(Val::UNDEF)
    });
    method(c, "writeUnsignedInt", |t, a| {
        let v = conv::to_uint32(arg(a, 0))?;
        ba(t)?.put_n(v.to_le_bytes());
        Ok(Val::UNDEF)
    });
    method(c, "writeFloat", |t, a| {
        let v = arg_num(a, 0, f64::NAN)? as f32;
        ba(t)?.put_n(v.to_le_bytes());
        Ok(Val::UNDEF)
    });
    method(c, "writeDouble", |t, a| {
        let v = arg_num(a, 0, f64::NAN)?;
        ba(t)?.put_n(v.to_le_bytes());
        Ok(Val::UNDEF)
    });
    method(c, "writeUTF", |t, a| {
        let s = arg_string(a, 0)?;
        if s.len() > 65535 {
            return Err(throw_error(ErrKind::Range, "Error #2006: The supplied index is out of bounds."));
        }
        let b = ba(t)?;
        b.put_n((s.len() as u16).to_le_bytes());
        b.put(s.as_bytes());
        Ok(Val::UNDEF)
    });
    method(c, "writeUTFBytes", |t, a| {
        let s = arg_string(a, 0)?;
        ba(t)?.put(s.as_bytes());
        Ok(Val::UNDEF)
    });
    method(c, "writeMultiByte", |t, a| {
        let s = arg_string(a, 0)?;
        ba(t)?.put(s.as_bytes());
        Ok(Val::UNDEF)
    });
    method(c, "writeBytes", |t, a| {
        let src = ba(arg(a, 0))?;
        let off = (arg_int(a, 1, 0)? as usize).min(src.data.len());
        let len = arg_int(a, 2, 0)? as usize;
        let end = if len == 0 { src.data.len() } else { (off + len).min(src.data.len()) };
        let bytes = src.data[off..end].to_vec();
        ba(t)?.put(&bytes);
        Ok(Val::UNDEF)
    });
    method(c, "compress", |t, a| compress(t, &compress_algo(a)?));
    method(c, "uncompress", |t, a| uncompress(t, &compress_algo(a)?));
    method(c, "deflate", |t, _| compress(t, "deflate"));
    method(c, "inflate", |t, _| uncompress(t, "deflate"));
    method(c, "toString", |t, _| {
        let b = ba(t)?;
        let d = b.data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&b.data);
        ok_str(&String::from_utf8_lossy(d))
    });
    method(c, "readObject", |_, _| {
        vm().note_missing("ByteArray.readObject (AMF)".into());
        Ok(Val::UNDEF)
    });
    method(c, "writeObject", |_, _| {
        vm().note_missing("ByteArray.writeObject (AMF)".into());
        Ok(Val::UNDEF)
    });
}
