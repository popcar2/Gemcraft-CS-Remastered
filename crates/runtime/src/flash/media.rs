//! flash.media: Sound, SoundChannel, SoundTransform, SoundMixer.
//!
//! Channels keep Flash's timing (position, soundComplete after the sound's
//! length and loops) so game logic that chains sounds works. Audio output
//! plugs into the same channel list.

use super::events::{ext, FlashData};
use super::*;
use crate::gc::Marker;
use crate::native_any;
use crate::swfdata::{lib, Char};
use crate::vm::now_ms;

pub struct SoundData {
    pub id: Option<u16>,
    pub length_ms: f64,
}

impl NativeData for SoundData {
    native_any!();
}

pub struct ChannelData {
    pub sound: Option<u16>,
    pub started: f64,
    pub start_offset: f64,
    pub length_ms: f64,
    pub loops: i32,
    pub transform: Val,
    pub stopped: bool,
    pub stop_position: f64,
    /// the mixer's voice playing it (0 when silent)
    pub voice: u64,
}

impl NativeData for ChannelData {
    fn trace(&self, m: &mut Marker) {
        m.val(self.transform);
    }
    native_any!();
}

impl ChannelData {
    fn total_ms(&self) -> f64 {
        (self.length_ms - self.start_offset).max(0.0) + self.length_ms * (self.loops.max(1) - 1) as f64
    }
    fn position(&self) -> f64 {
        if self.stopped {
            return self.stop_position;
        }
        let elapsed = now_ms() - self.started;
        if self.length_ms <= 0.0 {
            return 0.0;
        }
        let p = self.start_offset + elapsed.min(self.total_ms());
        if p > self.length_ms {
            p % self.length_ms
        } else {
            p
        }
    }
}

struct Mixer {
    channels: Vec<*mut Obj>,
    transform: Val,
}

static mut MIXER: Mixer = Mixer { channels: Vec::new(), transform: Val::NULL };

fn mixer() -> &'static mut Mixer {
    unsafe { &mut *std::ptr::addr_of_mut!(MIXER) }
}

fn trace_mixer(m: &mut Marker) {
    let x = mixer();
    for &c in &x.channels {
        m.obj(c);
    }
    m.val(x.transform);
}

pub fn sound_length_ms(id: u16) -> f64 {
    match lib().get(id) {
        Some(Char::Sound(s)) => {
            let rate = s.format.sample_rate.max(1) as f64;
            s.num_samples as f64 / rate * 1000.0
        }
        _ => 0.0,
    }
}

fn sound_of_class(c: *mut ClassRt) -> Option<u16> {
    let mut k = c;
    while !k.is_null() && unsafe { (*k).abc_index.is_some() } {
        if let Some(&id) = lib().class_symbol.get(unsafe { &(*k).full_name }) {
            return Some(id);
        }
        k = unsafe { (*k).sup };
    }
    None
}

/// Fire soundComplete for channels that have finished. Called once a frame.
pub fn tick() {
    let now = now_ms();
    let done: Vec<*mut Obj> = mixer()
        .channels
        .iter()
        .copied()
        .filter(|&c| match ext::<ChannelData>(Val::obj(c)) {
            Some(d) => !d.stopped && now - d.started >= d.total_ms(),
            None => true,
        })
        .collect();
    if done.is_empty() {
        return;
    }
    mixer().channels.retain(|c| !done.contains(c));
    for c in done {
        if let Some(d) = ext::<ChannelData>(Val::obj(c)) {
            d.stopped = true;
            d.stop_position = d.length_ms;
        }
        super::display::report(super::events::fire(Val::obj(c), "soundComplete"), "soundComplete");
    }
}

/// A SoundTransform's gains for the mixer: left-to-left, left-to-right,
/// right-to-left, right-to-right, times the volume.
fn gains(t: Val) -> [f32; 4] {
    match t.as_obj() {
        Some(o) if o.slots.len() >= 6 => {
            let v = snum(o, 0);
            [2, 3, 4, 5].map(|i| (snum(o, i) * v) as f32)
        }
        _ => [1.0, 0.0, 0.0, 1.0],
    }
}

/// A copy of a SoundTransform (a new default one for null).
pub fn sound_transform_copy(v: Val) -> R {
    let o = new_obj(cls().sound_transform);
    if let Some(src) = v.as_obj() {
        if crate::props::is_type(v, cls().sound_transform) {
            for i in 0..o.slots.len().min(src.slots.len()) {
                o.slots[i] = src.slots[i];
            }
        }
    }
    Ok(Val::obj(o))
}

fn new_channel(sound: Option<u16>, length: f64, start: f64, loops: i32, transform: Val) -> R {
    let o = vm().alloc(cls().sound_channel, ObjKind::Native(Box::new(FlashData::new())));
    let v = Val::obj(o);
    let f = super::events::fd(v)?;
    let voice = sound.map(|id| crate::audio::play(id, start, loops, gains(transform))).unwrap_or(0);
    if crate::audio::tracing() {
        eprintln!("[sound] play {sound:?} ({length:.0} ms) from {start} ms, {loops} loops, gain {:?} -> voice {voice}", gains(transform));
    }
    f.ext = Some(Box::new(ChannelData {
        sound,
        started: now_ms(),
        start_offset: start.clamp(0.0, length.max(0.0)),
        length_ms: length,
        loops,
        transform,
        stopped: false,
        stop_position: 0.0,
        voice,
    }));
    mixer().channels.push(o);
    Ok(v)
}

fn chan(t: Val) -> RF<&'static mut ChannelData> {
    ext::<ChannelData>(t).ok_or_else(|| throw_error(ErrKind::Type, "Error #1034: not a SoundChannel."))
}

pub fn install(c: &mut Classes) {
    let st = define_class("flash.media", "SoundTransform", vm().core.object);
    c.sound_transform = st;
    for (n, d) in
        [("volume", 1.0), ("pan", 0.0), ("leftToLeft", 1.0), ("leftToRight", 0.0), ("rightToLeft", 0.0), ("rightToRight", 1.0)]
    {
        field(st, n, Val::num(d), abi::K_NUMBER);
    }
    unsafe {
        (*st).native_ctor = Some(|t, a| {
            let o = this_obj(t)?;
            set_snum(o, 0, arg_num(a, 0, 1.0)?);
            let pan = arg_num(a, 1, 0.0)?;
            set_snum(o, 1, pan);
            // panning moves volume between the two sides, as Flash does
            set_snum(o, 2, (1.0 - pan).min(1.0).sqrt());
            set_snum(o, 5, (1.0 + pan).min(1.0).sqrt());
            Ok(Val::UNDEF)
        });
    }

    let s = define_class("flash.media", "Sound", c.event_dispatcher);
    c.sound = s;
    unsafe {
        (*s).native_ctor = Some(|t, _| {
            let o = this_obj(t)?;
            let id = sound_of_class(o.class);
            let length_ms = id.map(sound_length_ms).unwrap_or(0.0);
            super::events::fd(t)?.ext = Some(Box::new(SoundData { id, length_ms }));
            Ok(Val::UNDEF)
        });
    }
    method(s, "play", |t, a| {
        let (id, len) = ext::<SoundData>(t).map(|d| (d.id, d.length_ms)).unwrap_or((None, 0.0));
        let start = arg_num(a, 0, 0.0)?;
        let loops = arg_int(a, 1, 0)?;
        let tr = if arg(a, 2).is_nullish() { sound_transform_copy(Val::NULL)? } else { sound_transform_copy(arg(a, 2))? };
        new_channel(id, len, start, loops, tr)
    });
    getter(s, "length", |t, _| Ok(Val::num(ext::<SoundData>(t).map(|d| d.length_ms).unwrap_or(0.0))));
    getter(s, "bytesLoaded", |t, _| Ok(Val::int(if ext::<SoundData>(t).and_then(|d| d.id).is_some() { 1 } else { 0 })));
    getter(s, "bytesTotal", |t, _| Ok(Val::int(if ext::<SoundData>(t).and_then(|d| d.id).is_some() { 1 } else { 0 })));
    getter(s, "isBuffering", |_, _| Ok(Val::FALSE));
    method(s, "load", |_, _| {
        not_implemented("Sound.load (streaming)");
        Ok(Val::UNDEF)
    });
    method(s, "close", |_, _| Ok(Val::UNDEF));

    let ch = define_class("flash.media", "SoundChannel", c.event_dispatcher);
    c.sound_channel = ch;
    getter(ch, "position", |t, _| Ok(Val::num(chan(t)?.position())));
    getter(ch, "leftPeak", |_, _| Ok(Val::num(0.0)));
    getter(ch, "rightPeak", |_, _| Ok(Val::num(0.0)));
    accessor(
        ch,
        "soundTransform",
        |t, _| sound_transform_copy(chan(t)?.transform),
        |t, a| {
            let d = chan(t)?;
            d.transform = sound_transform_copy(arg(a, 0))?;
            crate::audio::set_gain(d.voice, gains(d.transform));
            if crate::audio::tracing() {
                eprintln!("[sound] voice {} gain {:?}", d.voice, gains(d.transform));
            }
            Ok(Val::UNDEF)
        },
    );
    method(ch, "stop", |t, _| {
        let d = chan(t)?;
        if !d.stopped {
            d.stop_position = d.position();
            d.stopped = true;
        }
        crate::audio::stop(std::mem::take(&mut d.voice));
        let o = t.obj_ptr();
        mixer().channels.retain(|&c| c != o);
        Ok(Val::UNDEF)
    });

    let m = define_class("flash.media", "SoundMixer", vm().core.object);
    saccessor(
        m,
        "soundTransform",
        |_, _| sound_transform_copy(mixer().transform),
        |_, a| {
            mixer().transform = sound_transform_copy(arg(a, 0))?;
            crate::audio::set_master(gains(mixer().transform));
            if crate::audio::tracing() {
                eprintln!("[sound] master gain {:?}", gains(mixer().transform));
            }
            Ok(Val::UNDEF)
        },
    );
    smethod(m, "stopAll", |_, _| {
        crate::audio::stop_all();
        for c in std::mem::take(&mut mixer().channels) {
            if let Some(d) = ext::<ChannelData>(Val::obj(c)) {
                d.stop_position = d.position();
                d.stopped = true;
            }
        }
        Ok(Val::UNDEF)
    });
    smethod(m, "computeSpectrum", |_, _| Ok(Val::UNDEF));
    smethod(m, "areSoundsInaccessible", |_, _| Ok(Val::FALSE));
    saccessor(m, "bufferTime", |_, _| Ok(Val::int(0)), |_, _| Ok(Val::UNDEF));
    vm().root_hooks.push(trace_mixer);
}
