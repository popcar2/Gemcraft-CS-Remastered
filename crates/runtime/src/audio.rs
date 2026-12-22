//! Sound output: decodes the game's MP3 sounds and mixes the playing
//! channels on the audio thread.
//!
//! The game side (flash/media.rs) keeps Flash's channel timing on the game
//! clock; this module only makes the sound. Short sounds are decoded once
//! and kept; long ones (music) are decoded as they play.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::swfdata::{lib, Char};

/// Sounds up to this long are decoded once and kept in memory.
const CACHE_SECONDS: f64 = 12.0;

/// Decoded audio: interleaved stereo frames.
pub struct Pcm {
    rate: u32,
    frames: Vec<[i16; 2]>,
}

/// The MP3 data of a library sound (after the SWF's 2-byte seek field), the
/// samples to skip at its start and how many it has (Flash plays exactly
/// that many: MP3 frames carry padding past the end).
fn mp3_of(id: u16) -> Option<(&'static [u8], usize, usize)> {
    let Some(Char::Sound(s)) = lib().get(id) else { return None };
    if s.format.compression != swf::AudioCompression::Mp3 || s.data.len() < 2 {
        return None;
    }
    let seek = i16::from_le_bytes([s.data[0], s.data[1]]).max(0) as usize;
    Some((&s.data[2..], seek, s.num_samples as usize))
}

/// Decodes MP3 frames one at a time.
struct Mp3 {
    data: &'static [u8],
    at: usize,
    dec: nanomp3::Decoder,
    buf: Vec<i16>,
    rate: u32,
}

impl Mp3 {
    fn new(data: &'static [u8]) -> Mp3 {
        Mp3 { data, at: 0, dec: nanomp3::Decoder::new(), buf: vec![0; nanomp3::MAX_SAMPLES_PER_FRAME], rate: 44100 }
    }

    /// The next frame's samples as stereo frames, or None at the end.
    fn next(&mut self, out: &mut Vec<[i16; 2]>) -> bool {
        while self.at < self.data.len() {
            let (used, r) = self.dec.decode(&self.data[self.at..], &mut self.buf);
            self.at += used.max(1);
            if let Ok(info) = r {
                if info.samples_produced == 0 {
                    continue;
                }
                self.rate = info.sample_rate;
                let n = info.samples_produced;
                if info.channels.num() == 2 {
                    out.extend(self.buf[..n * 2].chunks_exact(2).map(|c| [c[0], c[1]]));
                } else {
                    out.extend(self.buf[..n].iter().map(|&s| [s, s]));
                }
                return true;
            }
        }
        false
    }
}

fn decode_all(id: u16) -> Option<Pcm> {
    let (data, seek, len) = mp3_of(id)?;
    let mut m = Mp3::new(data);
    let mut frames = Vec::new();
    while frames.len() < seek + len && m.next(&mut frames) {}
    frames.truncate(seek + len);
    frames.drain(..seek.min(frames.len()));
    Some(Pcm { rate: m.rate, frames })
}

fn length_seconds(id: u16) -> f64 {
    match lib().get(id) {
        Some(Char::Sound(s)) => s.num_samples as f64 / 44100.0,
        _ => 0.0,
    }
}

/// Decoded short sounds.
fn cached(id: u16) -> Option<Arc<Pcm>> {
    static CACHE: OnceLock<Mutex<rustc_hash::FxHashMap<u16, Arc<Pcm>>>> = OnceLock::new();
    let c = CACHE.get_or_init(Default::default);
    if let Some(p) = c.lock().unwrap().get(&id) {
        return Some(p.clone());
    }
    let p = Arc::new(decode_all(id)?);
    c.lock().unwrap().insert(id, p.clone());
    Some(p)
}

// ------------------------------------------------------------------ voices

enum Source {
    Memory { pcm: Arc<Pcm>, at: usize },
    /// `left`: frames still to play before the declared end
    Stream { mp3: Box<Mp3>, buf: Vec<[i16; 2]>, at: usize, skip: usize, seek: usize, len: usize, left: usize },
}

impl Source {
    fn rate(&self) -> u32 {
        match self {
            Source::Memory { pcm, .. } => pcm.rate,
            Source::Stream { mp3, .. } => mp3.rate,
        }
    }

    /// The next stereo frame, or None at the end of the sound.
    fn next(&mut self) -> Option<[i16; 2]> {
        match self {
            Source::Memory { pcm, at } => {
                let f = pcm.frames.get(*at).copied();
                *at += 1;
                f
            }
            Source::Stream { mp3, buf, at, skip, left, .. } => loop {
                if *at < buf.len() {
                    *at += 1;
                    if *skip > 0 {
                        *skip -= 1;
                        continue;
                    }
                    if *left == 0 {
                        return None;
                    }
                    *left -= 1;
                    return Some(buf[*at - 1]);
                }
                buf.clear();
                *at = 0;
                if !mp3.next(buf) {
                    return None;
                }
            },
        }
    }

    /// Back to the start, `offset` frames in (for loops and start times).
    fn rewind(&mut self, offset: usize) {
        match self {
            Source::Memory { at, .. } => *at = offset,
            Source::Stream { mp3, buf, at, skip, seek, len, left } => {
                **mp3 = Mp3::new(mp3.data);
                buf.clear();
                *at = 0;
                *skip = *seek + offset;
                *left = len.saturating_sub(offset);
            }
        }
    }
}

struct Voice {
    id: u64,
    src: Source,
    /// frames skipped at the start of each play
    offset: usize,
    loops_left: i32,
    /// left-to-left, left-to-right, right-to-left, right-to-right, with the
    /// channel's volume applied
    gain: [f32; 4],
    /// resampling: position between `a` and `b`, in source frames
    frac: f64,
    a: [f32; 2],
    b: [f32; 2],
    started: bool,
    done: bool,
}

impl Voice {
    fn pull(&mut self) -> [f32; 2] {
        let mut f = self.src.next();
        if f.is_none() && self.loops_left > 1 {
            self.loops_left -= 1;
            self.src.rewind(self.offset);
            // (nothing even now: it starts past its end, as every loop would)
            f = self.src.next();
        }
        match f {
            Some(f) => [f[0] as f32 / 32768.0, f[1] as f32 / 32768.0],
            None => {
                self.done = true;
                [0.0, 0.0]
            }
        }
    }

    /// The next output frame at `step` source frames per output frame.
    fn sample(&mut self, step: f64) -> [f32; 2] {
        if !self.started {
            self.started = true;
            self.a = self.pull();
            self.b = self.pull();
        }
        while self.frac >= 1.0 {
            self.frac -= 1.0;
            self.a = self.b;
            self.b = self.pull();
        }
        let t = self.frac as f32;
        self.frac += step;
        let l = self.a[0] + (self.b[0] - self.a[0]) * t;
        let r = self.a[1] + (self.b[1] - self.a[1]) * t;
        let g = &self.gain;
        [l * g[0] + r * g[2], l * g[1] + r * g[3]]
    }
}

struct Mixer {
    voices: Vec<Voice>,
    master: [f32; 4],
    rate: u32,
}

static MIXER: Mutex<Mixer> = Mutex::new(Mixer { voices: Vec::new(), master: [1.0, 0.0, 0.0, 1.0], rate: 44100 });
static ON: AtomicBool = AtomicBool::new(false);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn mix(out: &mut [f32], channels: usize) {
    let mut m = MIXER.lock().unwrap();
    out.fill(0.0);
    let rate = m.rate as f64;
    let master = m.master;
    for v in m.voices.iter_mut() {
        let step = v.src.rate() as f64 / rate;
        for f in out.chunks_exact_mut(channels) {
            if v.done {
                break;
            }
            let [l, r] = v.sample(step);
            let (l, r) = (l * master[0] + r * master[2], l * master[1] + r * master[3]);
            if channels == 1 {
                f[0] += (l + r) * 0.5;
            } else {
                f[0] += l;
                f[1] += r;
            }
        }
    }
    m.voices.retain(|v| !v.done);
    for s in out.iter_mut() {
        *s = s.clamp(-1.0, 1.0);
    }
}

// ------------------------------------------------------------------ the game's side

/// The output stream on the default device, playing. `lost` is told when
/// the device goes away.
fn open(lost: std::sync::mpsc::Sender<()>) -> Result<cpal::Stream, String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::SampleFormat as F;

    /// Mixed as f32, given to the device as its own type.
    fn build<T: cpal::SizedSample + cpal::FromSample<f32>>(
        dev: &cpal::Device,
        config: &cpal::StreamConfig,
        err: impl FnMut(cpal::StreamError) + Send + 'static,
    ) -> Result<cpal::Stream, cpal::BuildStreamError> {
        let channels = config.channels as usize;
        let mut tmp = Vec::new();
        dev.build_output_stream(
            config,
            move |d: &mut [T], _| {
                tmp.resize(d.len(), 0.0);
                mix(&mut tmp, channels);
                for (o, s) in d.iter_mut().zip(&tmp) {
                    *o = T::from_sample(*s);
                }
            },
            err,
            None,
        )
    }

    let host = cpal::default_host();
    let dev = host.default_output_device().ok_or("no audio output device")?;
    let cfg = dev.default_output_config().map_err(|e| e.to_string())?;
    let mut said = 0;
    let err = move |e: cpal::StreamError| {
        // (a device in trouble may report on every buffer)
        said += 1;
        if said <= 5 {
            eprintln!("audio: {e}");
        }
        if matches!(e, cpal::StreamError::DeviceNotAvailable) {
            let _ = lost.send(());
        }
    };
    let config: cpal::StreamConfig = cfg.clone().into();
    let channels = config.channels as usize;
    let stream = match cfg.sample_format() {
        F::F32 => dev.build_output_stream(&config, move |d: &mut [f32], _| mix(d, channels), err, None),
        F::I8 => build::<i8>(&dev, &config, err),
        F::I16 => build::<i16>(&dev, &config, err),
        F::I32 => build::<i32>(&dev, &config, err),
        F::U8 => build::<u8>(&dev, &config, err),
        F::U16 => build::<u16>(&dev, &config, err),
        F::U32 => build::<u32>(&dev, &config, err),
        F::F64 => build::<f64>(&dev, &config, err),
        f => return Err(format!("unsupported sample format {f:?}")),
    }
    .map_err(|e| e.to_string())?;
    // (before it plays: the first buffer is mixed at this rate)
    MIXER.lock().unwrap().rate = config.sample_rate.0;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

/// Start sound output on the default device. Without one the game runs
/// silently. A thread keeps the stream: when its device goes away
/// (unplugged headphones), sound goes on on the new default device.
pub fn start() {
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};
    if std::env::var_os("GCCS_NO_AUDIO").is_some() {
        return;
    }
    let (ready, started) = channel();
    let keep = move || {
        let (tx, lost) = channel();
        // GCCS_AUDIO_LOSE=N: as if the device went away N seconds in (a test)
        if let Some(n) = std::env::var("GCCS_AUDIO_LOSE").ok().and_then(|v| v.parse().ok()) {
            let tx = tx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(n));
                let _ = tx.send(());
            });
        }
        let mut stream = match open(tx.clone()) {
            Ok(s) => s,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let _ = ready.send(Ok(()));
        while lost.recv().is_ok() {
            drop(stream);
            // the sounds go on unheard meanwhile, so that they end in time
            let (mut quiet, mut last, mut tried) = (Vec::new(), Instant::now(), Instant::now());
            stream = loop {
                std::thread::sleep(Duration::from_millis(50));
                let dt = last.elapsed();
                last = Instant::now();
                let rate = MIXER.lock().unwrap().rate;
                quiet.resize((dt.as_secs_f64().min(1.0) * rate as f64) as usize * 2, 0.0);
                mix(&mut quiet, 2);
                if tried.elapsed() >= Duration::from_secs(1) {
                    if let Ok(s) = open(tx.clone()) {
                        break s;
                    }
                    tried = Instant::now();
                }
            };
            // (what the old stream said more than once)
            while lost.try_recv().is_ok() {}
            eprintln!("audio: playing on the new output device");
        }
    };
    let up = std::thread::Builder::new().name("audio-out".into()).spawn(keep).map_err(|e| e.to_string());
    match up.and_then(|_| started.recv().unwrap_or_else(|e| Err(e.to_string()))) {
        Ok(()) => {
            ON.store(true, Ordering::Relaxed);
            if tracing() {
                eprintln!("[sound] output at {} Hz", MIXER.lock().unwrap().rate);
            }
        }
        Err(e) => eprintln!("note: no sound ({e})"),
    }
}

/// Decode the short sounds in the background, so that the first play of
/// each does not stall a frame. Called once the library is loaded.
pub fn predecode() {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let ids: Vec<u16> = lib().chars.iter().filter_map(|(id, c)| matches!(c, Char::Sound(_)).then_some(*id)).collect();
    std::thread::Builder::new()
        .name("sound-decode".into())
        .spawn(move || {
            for id in ids {
                if length_seconds(id) <= CACHE_SECONDS {
                    cached(id);
                }
            }
        })
        .ok();
}

/// GCCS_TRACE_SOUND: print each sound the game plays.
pub fn tracing() -> bool {
    static TRACE: OnceLock<bool> = OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("GCCS_TRACE_SOUND").is_some())
}

/// Play library sound `id` from `start_ms`, `loops` times. Returns the
/// voice id (0 when nothing plays).
pub fn play(id: u16, start_ms: f64, loops: i32, gain: [f32; 4]) -> u64 {
    if !ON.load(Ordering::Relaxed) {
        return 0;
    }
    let secs = length_seconds(id);
    let src = if secs <= CACHE_SECONDS {
        match cached(id) {
            Some(pcm) => Source::Memory { pcm, at: 0 },
            None => return 0,
        }
    } else {
        let Some((data, seek, len)) = mp3_of(id) else { return 0 };
        Source::Stream { mp3: Box::new(Mp3::new(data)), buf: Vec::new(), at: 0, skip: seek, seek, len, left: len }
    };
    let offset = (start_ms.max(0.0) / 1000.0 * src.rate() as f64) as usize;
    let vid = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut v = Voice { id: vid, src, offset, loops_left: loops.max(1), gain, frac: 0.0, a: [0.0; 2], b: [0.0; 2], started: false, done: false };
    v.src.rewind(offset);
    MIXER.lock().unwrap().voices.push(v);
    vid
}

pub fn stop(voice: u64) {
    if voice != 0 {
        MIXER.lock().unwrap().voices.retain(|v| v.id != voice);
    }
}

pub fn stop_all() {
    MIXER.lock().unwrap().voices.clear();
}

pub fn set_gain(voice: u64, gain: [f32; 4]) {
    if voice == 0 {
        return;
    }
    if let Some(v) = MIXER.lock().unwrap().voices.iter_mut().find(|v| v.id == voice) {
        v.gain = gain;
    }
}

pub fn set_master(gain: [f32; 4]) {
    MIXER.lock().unwrap().master = gain;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(n: usize) -> Arc<Pcm> {
        Arc::new(Pcm { rate: 22050, frames: (0..n).map(|i| [i as i16, -(i as i16)]).collect() })
    }

    #[test]
    fn voice_resamples_and_loops() {
        let mut v = Voice {
            id: 1,
            src: Source::Memory { pcm: tone(4), at: 0 },
            offset: 0,
            loops_left: 2,
            gain: [1.0, 0.0, 0.0, 1.0],
            frac: 0.0,
            a: [0.0; 2],
            b: [0.0; 2],
            started: false,
            done: false,
        };
        // 22050 -> 44100: every source frame twice, halfway values between
        let got: Vec<f32> = (0..6).map(|_| v.sample(0.5)[0] * 32768.0).collect();
        assert_eq!(got, vec![0.0, 0.5, 1.0, 1.5, 2.0, 2.5]);
        // two loops of four frames, then silence
        for _ in 0..12 {
            v.sample(0.5);
        }
        assert!(v.done);
    }

    #[test]
    fn a_start_past_the_end_is_silent_and_over() {
        // (once spun through every loop, holding the mixer)
        let mut v = Voice {
            id: 1,
            src: Source::Memory { pcm: tone(4), at: 9 },
            offset: 9,
            loops_left: i32::MAX,
            gain: [1.0, 0.0, 0.0, 1.0],
            frac: 0.0,
            a: [0.0; 2],
            b: [0.0; 2],
            started: false,
            done: false,
        };
        assert_eq!(v.sample(0.5), [0.0, 0.0]);
        assert!(v.done);
        assert!(v.loops_left >= i32::MAX - 2);
    }
}

/// GCCS_AUDIO_CHECK: decode every library sound and compare its length with
/// the sample count the SWF declares.
pub fn check() {
    let t0 = std::time::Instant::now();
    let (mut n, mut bad, mut secs) = (0, 0, 0.0);
    let mut ids: Vec<u16> = lib().chars.iter().filter_map(|(id, c)| matches!(c, Char::Sound(_)).then_some(*id)).collect();
    ids.sort();
    for id in ids {
        let Some(Char::Sound(s)) = lib().get(id) else { continue };
        n += 1;
        match decode_all(id) {
            Some(p) => {
                secs += p.frames.len() as f64 / p.rate as f64;
                let want = s.num_samples as usize;
                if p.frames.len() != want {
                    bad += 1;
                    eprintln!("sound {id}: {} frames decoded, {want} declared", p.frames.len());
                }
            }
            None => {
                bad += 1;
                eprintln!("sound {id}: not decoded ({:?})", s.format.compression);
            }
        }
    }
    eprintln!("{n} sounds, {secs:.0} s of audio decoded in {:.2} s; {bad} problems", t0.elapsed().as_secs_f64());
}
