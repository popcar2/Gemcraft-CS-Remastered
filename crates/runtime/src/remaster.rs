//! "Remaster Options": a section of our own at the end of the game's Options
//! screen, with a vsync switch, a frame rate limit, the Lanczos filter and
//! sharper trees.
//!
//! It is made of the game's own pieces (its section title and option panel
//! classes), added to the list the Options screen scrolls, so it looks and
//! moves like the rest. The frame rate limit opens a list of choices over
//! the panels above it, as it is the last line of the screen.

use crate::flash::display::{self, disp};
use crate::flash::events;
use crate::gc::{Marker, Val};
use crate::object::{NsSpec, NS_PUBLIC, R};
use crate::props;
use crate::settings;
use crate::vm::vm;

type RF<T> = Result<T, crate::object::Thrown>;

const GAME: &str = "com.giab.games.gccs.steam";
const PIECES: &str = "com.giab.games.gccs.steam.mcDyn";

/// The game's layout: the screen shows 435 pixels of the list below its
/// first line; a section starts 80 below the last line, lines are 40 apart.
const VIEW: f64 = 435.0;
const SECTION_GAP: f64 = 80.0;
const LINE: f64 = 40.0;
/// columns, as in the game's other sections
const TITLE_X: f64 = 127.0;
const LEFT_X: f64 = 89.0;
const RIGHT_X: f64 = 559.0;
/// an option panel's size, and its check box
const PANEL_W: f64 = 401.0;
const PANEL_H: f64 = 31.0;
const BOX_X: f64 = 374.0;
/// distance between the choices of the list (their borders overlap)
const CHOICE_H: f64 = 30.0;
const GOLD: i32 = 0xF3E8AD;

#[derive(Default)]
struct State {
    parts: Option<Parts>,
    /// adding the section failed: not tried again
    failed: bool,
    open: bool,
    /// where the limit's panel was when its list was opened
    open_y: f64,
}

/// Objects made here (the game does not hold all of them).
#[derive(Clone, Copy)]
struct Parts {
    /// the Options screen (McOptions) and its controller (ScrOptions)
    mc: Val,
    scr: Val,
    vsync: Val,
    fps: Val,
    lanczos: Val,
    trees: Val,
    /// the limit's panel: the chosen value
    value: Val,
    /// the list of choices, and its option panels in order
    list: Val,
    rows: [Val; settings::FPS_CHOICES.len()],
}

static mut STATE: State = State { parts: None, failed: false, open: false, open_y: 0.0 };

/// Only the game's thread uses it.
fn state() -> &'static mut State {
    unsafe { &mut *std::ptr::addr_of_mut!(STATE) }
}

fn trace(m: &mut Marker) {
    if let Some(p) = &state().parts {
        for v in [p.mc, p.scr, p.vsync, p.fps, p.lanczos, p.trees, p.value, p.list].into_iter().chain(p.rows) {
            m.val(v);
        }
    }
}

// ------------------------------------------------------------------ the game's objects

/// A member of an object, whatever its namespace (private ones too).
fn ns_of(v: Val, name: &str) -> NsSpec {
    let n = vm().intern(name);
    let ns = v.as_obj().filter(|o| !o.class.is_null()).and_then(|o| o.class().itraits.by_name.get(&n)?.first().map(|e| e.0));
    NsSpec::One(ns.unwrap_or(NS_PUBLIC))
}

/// Follow "a.b.c" from `v`.
fn get(v: Val, path: &str) -> R {
    path.split('.').try_fold(v, |v, name| props::get_named(v, vm().intern(name), &ns_of(v, name), None))
}

fn set(v: Val, name: &str, x: Val) -> RF<()> {
    props::set_named(v, vm().intern(name), &ns_of(v, name), x, None, false)
}

fn call(v: Val, name: &str, args: &[Val]) -> R {
    props::call_public(v, name, args)
}

fn class(pkg: &str, name: &str) -> R {
    let ns = vm().ns_public_uri(pkg);
    Ok(props::get_global(vm().intern(name), &NsSpec::One(ns))?.unwrap_or(Val::NULL))
}

fn make(pkg: &str, name: &str, args: &[Val]) -> R {
    props::construct_value(class(pkg, name)?, args)
}

fn text(s: &str) -> Val {
    vm().str_val(s)
}

fn num(v: Val, path: &str) -> RF<f64> {
    Ok(get(v, path)?.numv())
}

/// One of the game's option panels, at `x`, `y` of the list.
fn panel(label: &str, x: f64, y: f64) -> R {
    make(PIECES, "McOptPanel", &[text(label), Val::num(x), Val::num(y), Val::bool(false)])
}

fn on(target: Val, ty: &str, capture: bool, name: &'static str, f: crate::object::NativeFn) -> RF<()> {
    let ty = vm().intern(ty);
    events::add_listener(target, ty, props::native_function(name, f), capture, 0)
}

fn is_child(child: Val, parent: Val) -> bool {
    child.as_obj().is_some_and(|c| disp(c).parent == parent.obj_ptr())
}

/// Report an error once it cannot reach the game.
fn check(r: RF<()>) -> bool {
    let ok = r.is_ok();
    display::report(r, "the remaster options");
    ok
}

// ------------------------------------------------------------------ building

/// Add the section to the Options screen. None: the game has not made the
/// screen yet.
fn build() -> RF<Option<Parts>> {
    let gv = class(GAME, "GV")?;
    if gv.is_nullish() {
        return Ok(None);
    }
    let main = get(gv, "main")?;
    if main.is_nullish() {
        return Ok(None);
    }
    let (mc, scr) = (get(main, "mcOptions")?, get(main, "scrOptions")?);
    if mc.is_nullish() || scr.is_nullish() {
        return Ok(None);
    }
    let (items, cnt) = (get(mc, "arrCntContents")?, get(mc, "cnt")?);
    let mut last = 0.0f64;
    for i in 0..get(items, "length")?.numv() as u32 {
        last = last.max(num(props::get_rt(items, &NsSpec::One(NS_PUBLIC), Val::uint(i))?, "yReal")?);
    }

    let y = last + SECTION_GAP;
    let title = make(PIECES, "McOptTitle", &[text("Remaster Options"), Val::num(TITLE_X), Val::num(y)])?;
    let vsync = panel("Vertical sync", LEFT_X, y + LINE)?;
    let fps = panel("Max FPS", RIGHT_X, y + LINE)?;
    let lanczos = panel("Apply Lanczos filter", LEFT_X, y + 2.0 * LINE)?;
    let trees = panel("Sharper trees", RIGHT_X, y + 2.0 * LINE)?;

    // the chosen value: a panel's text (it brings the game's font), right
    // of the label, and an arrow in the panel's box
    let value = get(panel("", 0.0, 0.0)?, "tf")?;
    call(fps, "addChild", &[value])?;
    let arrow = make("flash.display", "Shape", &[])?;
    let g = get(arrow, "graphics")?;
    call(g, "beginFill", &[Val::int(GOLD), Val::num(1.0)])?;
    call(g, "moveTo", &[Val::num(5.0), Val::num(8.0)])?;
    call(g, "lineTo", &[Val::num(16.0), Val::num(8.0)])?;
    call(g, "lineTo", &[Val::num(10.5), Val::num(14.5)])?;
    call(g, "endFill", &[])?;
    set(arrow, "x", Val::num(BOX_X))?;
    set(arrow, "y", Val::num(5.0))?;
    call(fps, "addChild", &[arrow])?;

    for item in [title, vsync, fps, lanczos, trees] {
        call(items, "push", &[item])?;
        call(cnt, "addChild", &[item])?;
    }
    set(scr, "vpYMax", Val::num((y + 2.0 * LINE - VIEW).max(0.0)))?;
    call(scr, "renderViewport", &[])?;

    // the list of choices, over a ground that hides what is below
    let list = make("flash.display", "Sprite", &[])?;
    let ground = make("flash.display", "Shape", &[])?;
    let g = get(ground, "graphics")?;
    let h = CHOICE_H * (settings::FPS_CHOICES.len() - 1) as f64 + PANEL_H;
    call(g, "beginFill", &[Val::int(0), Val::num(1.0)])?;
    call(g, "drawRect", &[Val::num(0.0), Val::num(0.0), Val::num(PANEL_W), Val::num(h)])?;
    call(g, "endFill", &[])?;
    call(list, "addChild", &[ground])?;
    let mut rows = [Val::NULL; settings::FPS_CHOICES.len()];
    for (i, &f) in settings::FPS_CHOICES.iter().enumerate() {
        let row = panel(&settings::fps_label(f), 0.0, 0.0)?;
        set(row, "y", Val::num(i as f64 * CHOICE_H))?;
        call(list, "addChild", &[row])?;
        on(get(row, "plate")?, "click", false, "choice clicked", choice_clicked)?;
        rows[i] = row;
    }

    on(get(vsync, "plate")?, "click", false, "vsync clicked", vsync_clicked)?;
    on(get(fps, "plate")?, "click", false, "limit clicked", fps_clicked)?;
    on(get(lanczos, "plate")?, "click", false, "lanczos clicked", lanczos_clicked)?;
    on(get(trees, "plate")?, "click", false, "trees clicked", trees_clicked)?;
    // a press anywhere else closes the list (on the stage itself there is
    // no capture phase)
    let stage = Val::obj(display::player().stage);
    on(stage, "mouseDown", true, "pressed", pressed)?;
    on(stage, "mouseDown", false, "pressed", pressed)?;
    Ok(Some(Parts { mc, scr, vsync, fps, lanczos, trees, value, list, rows }))
}

/// Show the current settings.
fn show(p: &Parts) -> RF<()> {
    let frame = |on: bool| [Val::int(if on { 2 } else { 1 })];
    call(get(p.vsync, "btn")?, "gotoAndStop", &frame(settings::vsync()))?;
    call(get(p.lanczos, "btn")?, "gotoAndStop", &frame(settings::lanczos()))?;
    call(get(p.trees, "btn")?, "gotoAndStop", &frame(settings::sharp_trees()))?;
    set(p.value, "text", text(&settings::fps_label(settings::max_fps())))?;
    // text fields keep 2 pixels around their text
    let w = num(p.value, "textWidth")?;
    set(p.value, "x", Val::num(BOX_X - 12.0 - w))?;
    for (row, &f) in p.rows.iter().zip(&settings::FPS_CHOICES) {
        let b = get(*row, "btn")?;
        call(b, "gotoAndStop", &frame(true))?;
        set(b, "visible", Val::bool(f == settings::max_fps()))?;
    }
    Ok(())
}

// ------------------------------------------------------------------ clicks

fn toggle_list(p: &Parts, open: bool) -> RF<()> {
    let cnt = get(p.mc, "cnt")?;
    if open {
        let y = num(p.fps, "y")?;
        set(p.list, "x", Val::num(RIGHT_X))?;
        set(p.list, "y", Val::num(y - CHOICE_H * settings::FPS_CHOICES.len() as f64))?;
        call(cnt, "addChild", &[p.list])?;
        state().open_y = y;
    } else if is_child(p.list, cnt) {
        call(cnt, "removeChild", &[p.list])?;
    }
    state().open = open;
    Ok(())
}

fn vsync_clicked(_: Val, _: &[Val]) -> R {
    if let Some(p) = state().parts {
        settings::set_vsync(!settings::vsync());
        show(&p)?;
    }
    Ok(Val::UNDEF)
}

fn lanczos_clicked(_: Val, _: &[Val]) -> R {
    if let Some(p) = state().parts {
        settings::set_lanczos(!settings::lanczos());
        show(&p)?;
    }
    Ok(Val::UNDEF)
}

fn trees_clicked(_: Val, _: &[Val]) -> R {
    if let Some(p) = state().parts {
        settings::set_sharp_trees(!settings::sharp_trees());
        show(&p)?;
    }
    Ok(Val::UNDEF)
}

fn fps_clicked(_: Val, _: &[Val]) -> R {
    if let Some(p) = state().parts {
        toggle_list(&p, !state().open)?;
    }
    Ok(Val::UNDEF)
}

fn choice_clicked(_: Val, args: &[Val]) -> R {
    if let (Some(p), Some(&e)) = (state().parts, args.first()) {
        let target = events::ev(e)?.current_target;
        if let Some(i) = p.rows.iter().position(|&r| is_child(target, r)) {
            settings::set_max_fps(settings::FPS_CHOICES[i]);
            toggle_list(&p, false)?;
            show(&p)?;
        }
    }
    Ok(Val::UNDEF)
}

fn pressed(_: Val, args: &[Val]) -> R {
    if let (true, Some(p), Some(&e)) = (state().open, state().parts, args.first()) {
        let mut o = events::ev(e)?.target.obj_ptr();
        while !o.is_null() {
            if o == p.list.obj_ptr() || o == p.fps.obj_ptr() {
                return Ok(Val::UNDEF);
            }
            o = disp(unsafe { &*o }).parent;
        }
        toggle_list(&p, false)?;
    }
    Ok(Val::UNDEF)
}

// ------------------------------------------------------------------ every frame

/// After each game frame: add the section once the Options screen exists,
/// and do for it what the screen does for its own panels.
pub fn tick() {
    let s = state();
    if s.failed {
        return;
    }
    let Some(p) = s.parts else {
        match build() {
            Ok(None) => {}
            Ok(Some(p)) => {
                s.parts = Some(p);
                vm().root_hooks.push(trace);
                check(show(&p));
            }
            Err(_) => {
                s.failed = true;
                check(Err(crate::object::Thrown));
            }
        }
        return;
    };
    let shown = p.mc.as_obj().is_some_and(|o| !disp(o).parent.is_null());
    if shown || s.open {
        s.failed = !check(update(&p, shown));
    }
}

fn update(p: &Parts, shown: bool) -> RF<()> {
    // the list does not stay when the screen is closed or scrolled
    if state().open && (!shown || num(p.fps, "y")? != state().open_y) {
        toggle_list(p, false)?;
    }
    if !shown {
        return Ok(());
    }
    if state().open {
        let (x, y) = (num(p.list, "mouseX")?, num(p.list, "mouseY")?);
        let h = CHOICE_H * p.rows.len() as f64;
        let inside = (0.0..PANEL_W).contains(&x) && (0.0..h).contains(&y);
        let over = inside.then(|| (y / CHOICE_H) as usize);
        for (i, &row) in p.rows.iter().enumerate() {
            highlight(row, over == Some(i))?;
        }
        if inside {
            // the screen lights the panel under the pointer: not through
            // the list
            let items = get(p.mc, "arrCntContents")?;
            for i in 0..get(items, "length")?.numv() as u32 {
                let item = props::get_rt(items, &NsSpec::One(NS_PUBLIC), Val::uint(i))?;
                if props::has_property(item, vm().intern("plate")) {
                    highlight(item, false)?;
                }
            }
            hide_info(p)?;
        }
        highlight(p.fps, true)?;
        return Ok(());
    }
    let lit = |panel: Val| -> RF<bool> { Ok(num(panel, "plate.currentFrame")? == 2.0) };
    if lit(p.vsync)? {
        show_info(p, "Draws in step with the screen's refresh.\nTurning it off lowers input delay, but the picture may tear")?;
    } else if lit(p.fps)? {
        show_info(p, "Most frames drawn per second. Movement is smoothed up to this rate; the game's speed does not change.\n\nWith vertical sync on, the screen's refresh rate is the upper limit")?;
    } else if lit(p.lanczos)? {
        show_info(p, "Enlarges the game's low-resolution pictures (such as the battlefield ground) smoothly with a Lanczos filter, instead of as blocky squares.\n\nPictures already made keep their look until the game makes them again (for example, at the next battle)")?;
    } else if lit(p.trees)? {
        show_info(p, "Draws the battlefield's trees at the screen's full resolution.\n\nWhen off, trees are drawn at the game's own resolution and enlarged like the ground around them, so the whole battlefield has the same look.\n\nTakes effect at the next battle")?;
    }
    Ok(())
}

fn highlight(panel: Val, on: bool) -> RF<()> {
    let plate = get(panel, "plate")?;
    let want = if on { 2 } else { 1 };
    if num(plate, "currentFrame")? != want as f64 {
        call(plate, "gotoAndStop", &[Val::int(want)])?;
    }
    Ok(())
}

/// The game's information panel with a text of ours (the game takes it away
/// before its next frame, as it does with its own).
fn show_info(p: &Parts, s: &str) -> RF<()> {
    let info = get(class(GAME, "GV")?, "mcInfoPanel")?;
    call(info, "reset", &[Val::int(360), Val::num(0xFF00_0000u32 as f64)])?;
    call(info, "addTextfield", &[Val::int(GOLD), text(s), Val::bool(false), Val::int(12), Val::NULL, Val::int(-1)])?;
    call(p.mc, "addChild", &[info])?;
    call(info, "doEnterFrame", &[])?;
    Ok(())
}

fn hide_info(p: &Parts) -> RF<()> {
    let info = get(class(GAME, "GV")?, "mcInfoPanel")?;
    if is_child(info, p.mc) {
        call(p.mc, "removeChild", &[info])?;
    }
    Ok(())
}

// ------------------------------------------------------------------ fullscreen

/// The window's own keys (F11, Alt+Enter) changed fullscreen: the game's
/// option follows, so that it is shown (and saved) as it is.
pub fn fullscreen_changed(full: bool) {
    let Some(p) = state().parts else { return };
    let follow = || -> RF<()> {
        set(class(GAME, "Prefs")?, "fullScreen", Val::bool(full))?;
        call(p.scr, "renderBooleanOptions", &[])?;
        Ok(())
    };
    check(follow());
}
