//! Varios X11 keycode to event mappings
//! for keyboard, mouse, basically any long table of keycode->enum belongs here
//!
//! All the data entries in this file came from sokol_app.h

use super::libx11::{KeySym, ShiftMask, XKeyEvent};
use super::LibX11;
use crate::event::{KeyCode, KeyMods, MouseButton};
use crate::native::linux_x11::libx11::LibXkbCommon;

/// The key of a KeyPress or KeyRelease: what the active layout has there.
///
/// The game's keys are Latin letters, digits and a few more, and some layouts
/// do not have them on a plain press. As on Windows, a key is then the digit
/// it types with Shift (AZERTY), or what is there on a US keyboard, unless
/// some other key of the layout is that one (Cyrillic, Greek and others).
pub unsafe fn translate_key(libx11: &mut LibX11, event: &XKeyEvent) -> KeyCode {
    // the keysym, with nothing held but the layout's group (bits 13 and 14)
    let group = event.state & 0x6000;
    let mut typed = |keycode: u32, held: u32| {
        let mut e = *event;
        e.keycode = keycode;
        e.state = group | held;
        let mut keysym: KeySym = 0;
        (libx11.XLookupString)(&mut e, std::ptr::null_mut(), 0, &mut keysym, std::ptr::null_mut());
        keysym
    };
    key_of(event.keycode, |k| typed(k, 0), |k| typed(k, ShiftMask as u32))
}

/// See `translate_key`. `plain` and `shifted`: the keysym a keycode types.
fn key_of(keycode: u32, mut plain: impl FnMut(u32) -> KeySym, mut shifted: impl FnMut(u32) -> KeySym) -> KeyCode {
    let digit = |c: KeySym| (48..=57).contains(&c);
    let letter_or_digit = |c: KeySym| digit(c) || (97..=122).contains(&c);
    let here = plain(keycode);
    // (0xFF00 and up: the numpad, Enter, Shift, the arrows and so on)
    if letter_or_digit(here) || here >= 0xFF00 && here <= 0xFFFF {
        return keycode_of(here);
    }
    // (AZERTY's period is with Shift too)
    let with_shift = shifted(keycode);
    if digit(with_shift) || with_shift == '.' as KeySym {
        return keycode_of(with_shift);
    }
    let us = us_keysym(keycode);
    let mut only_there = |c: KeySym| {
        let on_shift = digit(c) || c == '.' as KeySym;
        !(8..=255).any(|k| plain(k) == c || on_shift && shifted(k) == c)
    };
    // a letter or digit goes before the punctuation some layouts have there
    match us {
        Some(us) if letter_or_digit(us) && only_there(us) => keycode_of(us),
        _ => match (keycode_of(here), us) {
            (KeyCode::Unknown, Some(us)) if only_there(us) => keycode_of(us),
            (key, _) => key,
        },
    }
}

/// What a US keyboard types with a key, by its place (X11's keycodes are the
/// kernel's, plus 8): letters, digits and what is between them.
fn us_keysym(keycode: u32) -> Option<KeySym> {
    let row = |first: u32, keys: &[u8]| keycode.checked_sub(first).and_then(|i| keys.get(i as usize)).map(|&c| c as KeySym);
    row(10, b"1234567890-=").or_else(|| row(24, b"qwertyuiop[]")).or_else(|| row(38, b"asdfghjkl;'`")).or_else(|| row(51, b"\\zxcvbnm,./"))
}

fn keycode_of(keysym: KeySym) -> KeyCode {
    match keysym {
        65307 => KeyCode::Escape,
        65289 => KeyCode::Tab,
        65505 => KeyCode::LeftShift,
        65506 => KeyCode::RightShift,
        65507 => KeyCode::LeftControl,
        65508 => KeyCode::RightControl,
        65511 | 65513 => KeyCode::LeftAlt,
        65406 | 65027 | 65512 | 65514 => KeyCode::RightAlt,
        65515 => KeyCode::LeftSuper,
        65516 => KeyCode::RightSuper,
        65383 => KeyCode::Menu,
        65407 => KeyCode::NumLock,
        65509 => KeyCode::CapsLock,
        65377 => KeyCode::PrintScreen,
        65300 => KeyCode::ScrollLock,
        65299 => KeyCode::Pause,
        65535 => KeyCode::Delete,
        65288 => KeyCode::Backspace,
        65293 => KeyCode::Enter,
        65360 => KeyCode::Home,
        65367 => KeyCode::End,
        65365 => KeyCode::PageUp,
        65366 => KeyCode::PageDown,
        65379 => KeyCode::Insert,
        65361 => KeyCode::Left,
        65363 => KeyCode::Right,
        65364 => KeyCode::Down,
        65362 => KeyCode::Up,
        65470 => KeyCode::F1,
        65471 => KeyCode::F2,
        65472 => KeyCode::F3,
        65473 => KeyCode::F4,
        65474 => KeyCode::F5,
        65475 => KeyCode::F6,
        65476 => KeyCode::F7,
        65477 => KeyCode::F8,
        65478 => KeyCode::F9,
        65479 => KeyCode::F10,
        65480 => KeyCode::F11,
        65481 => KeyCode::F12,
        65482 => KeyCode::F13,
        65483 => KeyCode::F14,
        65484 => KeyCode::F15,
        65485 => KeyCode::F16,
        65486 => KeyCode::F17,
        65487 => KeyCode::F18,
        65488 => KeyCode::F19,
        65489 => KeyCode::F20,
        65490 => KeyCode::F21,
        65491 => KeyCode::F22,
        65492 => KeyCode::F23,
        65493 => KeyCode::F24,
        65494 => KeyCode::F25,
        65455 => KeyCode::KpDivide,
        65450 => KeyCode::KpMultiply,
        65453 => KeyCode::KpSubtract,
        65451 => KeyCode::KpAdd,
        65438 => KeyCode::Kp0,
        65436 => KeyCode::Kp1,
        65433 => KeyCode::Kp2,
        65435 => KeyCode::Kp3,
        65430 => KeyCode::Kp4,
        65437 => KeyCode::Kp5,
        65432 => KeyCode::Kp6,
        65429 => KeyCode::Kp7,
        65431 => KeyCode::Kp8,
        65434 => KeyCode::Kp9,
        65439 => KeyCode::KpDecimal,
        65469 => KeyCode::KpEqual,
        65421 => KeyCode::KpEnter,
        97 => KeyCode::A,
        98 => KeyCode::B,
        99 => KeyCode::C,
        100 => KeyCode::D,
        101 => KeyCode::E,
        102 => KeyCode::F,
        103 => KeyCode::G,
        104 => KeyCode::H,
        105 => KeyCode::I,
        106 => KeyCode::J,
        107 => KeyCode::K,
        108 => KeyCode::L,
        109 => KeyCode::M,
        110 => KeyCode::N,
        111 => KeyCode::O,
        112 => KeyCode::P,
        113 => KeyCode::Q,
        114 => KeyCode::R,
        115 => KeyCode::S,
        116 => KeyCode::T,
        117 => KeyCode::U,
        118 => KeyCode::V,
        119 => KeyCode::W,
        120 => KeyCode::X,
        121 => KeyCode::Y,
        122 => KeyCode::Z,
        49 => KeyCode::Key1,
        50 => KeyCode::Key2,
        51 => KeyCode::Key3,
        52 => KeyCode::Key4,
        53 => KeyCode::Key5,
        54 => KeyCode::Key6,
        55 => KeyCode::Key7,
        56 => KeyCode::Key8,
        57 => KeyCode::Key9,
        48 => KeyCode::Key0,
        32 => KeyCode::Space,
        45 => KeyCode::Minus,
        61 => KeyCode::Equal,
        91 => KeyCode::LeftBracket,
        93 => KeyCode::RightBracket,
        92 => KeyCode::Backslash,
        59 => KeyCode::Semicolon,
        39 => KeyCode::Apostrophe,
        96 => KeyCode::GraveAccent,
        44 => KeyCode::Comma,
        46 => KeyCode::Period,
        47 => KeyCode::Slash,
        60 => KeyCode::World1,
        _ => KeyCode::Unknown,
    }
}

pub unsafe fn translate_mod(x11_mods: i32) -> KeyMods {
    let mut mods = KeyMods::default();
    if x11_mods & super::libx11::ShiftMask != 0 {
        mods.shift = true;
    }
    if x11_mods & super::libx11::ControlMask != 0 {
        mods.ctrl = true;
    }
    if x11_mods & super::libx11::Mod1Mask != 0 {
        mods.alt = true;
    }
    if x11_mods & super::libx11::Mod4Mask != 0 {
        mods.logo = true;
    }
    mods
}

pub unsafe fn translate_mouse_button(button: i32) -> MouseButton {
    match button {
        1 => MouseButton::Left,
        2 => MouseButton::Middle,
        3 => MouseButton::Right,
        _ => MouseButton::Unknown,
    }
}

pub unsafe extern "C" fn keysym_to_unicode(
    libxkbcommon: &mut LibXkbCommon,
    keysym: super::libx11::KeySym,
) -> i32 {
    (libxkbcommon.xkb_keysym_to_utf32)(keysym as u32) as i32
}
