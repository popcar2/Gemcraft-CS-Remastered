//! "Remaster Options": a section of our own at the end of the game's Options
//! screen, with a vsync switch, a frame rate limit, the Lanczos filter,
//! sharper trees, a Tab key that enrages waves, battles that load without
//! waiting for their tip to be read, the size of tooltips and the kind of
//! fullscreen.
//!
//! It is made of the game's own pieces (its section title and option panel
//! classes), added to the list the Options screen scrolls, so it looks and
//! moves like the rest. The frame rate limit and the kind of fullscreen open
//! a list of choices over the panels above them, as they are at the end of
//! the screen.

use crate::conv;
use crate::flash::display::{self, disp};
use crate::flash::events;
use crate::flash::input;
use crate::gc::{Marker, Val};
use crate::object::{NsSpec, ObjKind, NS_PUBLIC, R};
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
    /// GV.projectorZoom could not be set: not tried again
    zoom_failed: bool,
    /// the panel whose list of choices is open
    open: Option<Dropdown>,
    /// where that panel was when its list was opened
    open_y: f64,
    /// Tab is held (its repeats do nothing)
    tab_down: bool,
}

/// An option panel that opens a list of choices.
#[derive(Clone, Copy)]
struct Dropdown {
    panel: Val,
    /// on the panel: the chosen value
    value: Val,
    /// the list of choices, and its option panels in order (the first `n`)
    list: Val,
    rows: [Val; MOST_CHOICES],
    n: usize,
}

const MOST_CHOICES: usize = settings::FPS_CHOICES.len();

impl Dropdown {
    fn rows(&self) -> &[Val] {
        &self.rows[..self.n]
    }
}

/// The kinds of fullscreen listed: is it the exclusive one, and its name.
const FULLSCREENS: [(bool, &str); 2] = [(true, "Exclusive"), (false, "Borderless")];

/// Objects made here (the game does not hold all of them).
#[derive(Clone, Copy)]
struct Parts {
    /// the Options screen (McOptions) and its controller (ScrOptions)
    mc: Val,
    scr: Val,
    vsync: Val,
    fps: Dropdown,
    lanczos: Val,
    trees: Val,
    tab: Val,
    hints: Val,
    tooltips: Val,
    fullscreen: Dropdown,
}

static mut STATE: State = State { parts: None, failed: false, zoom_failed: false, open: None, open_y: 0.0, tab_down: false };

/// Only the game's thread uses it.
fn state() -> &'static mut State {
    unsafe { &mut *std::ptr::addr_of_mut!(STATE) }
}

fn trace(m: &mut Marker) {
    if let Some(p) = &state().parts {
        for v in [p.mc, p.scr, p.vsync, p.lanczos, p.trees, p.tab, p.hints, p.tooltips] {
            m.val(v);
        }
        for d in [p.fps, p.fullscreen] {
            for v in [d.panel, d.value, d.list].into_iter().chain(d.rows) {
                m.val(v);
            }
        }
    }
}

// ------------------------------------------------------------------ the game's objects

/// A member of an object, whatever its namespace (private ones too).
fn ns_of(v: Val, name: &str) -> NsSpec {
    let n = vm().intern(name);
    let ns = v.as_obj().filter(|o| !o.class.is_null()).and_then(|o| {
        let traits = match o.kind {
            // (a class: its statics)
            ObjKind::Class(c) => unsafe { &(*c).ctraits },
            _ => &o.class().itraits,
        };
        traits.by_name.get(&n)?.first().map(|e| e.0)
    });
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

/// An option panel that opens a list of `labels` when clicked.
fn dropdown(label: &str, x: f64, y: f64, labels: &[String]) -> RF<Dropdown> {
    let main = panel(label, x, y)?;
    // the chosen value: a panel's text (it brings the game's font), right
    // of the label, and an arrow in the panel's box
    let value = get(panel("", 0.0, 0.0)?, "tf")?;
    call(main, "addChild", &[value])?;
    let arrow = make("flash.display", "Shape", &[])?;
    let g = get(arrow, "graphics")?;
    call(g, "beginFill", &[Val::int(GOLD), Val::num(1.0)])?;
    call(g, "moveTo", &[Val::num(5.0), Val::num(8.0)])?;
    call(g, "lineTo", &[Val::num(16.0), Val::num(8.0)])?;
    call(g, "lineTo", &[Val::num(10.5), Val::num(14.5)])?;
    call(g, "endFill", &[])?;
    set(arrow, "x", Val::num(BOX_X))?;
    set(arrow, "y", Val::num(5.0))?;
    call(main, "addChild", &[arrow])?;

    // the list of choices, over a ground that hides what is below
    let list = make("flash.display", "Sprite", &[])?;
    let ground = make("flash.display", "Shape", &[])?;
    let g = get(ground, "graphics")?;
    let h = CHOICE_H * (labels.len() - 1) as f64 + PANEL_H;
    call(g, "beginFill", &[Val::int(0), Val::num(1.0)])?;
    call(g, "drawRect", &[Val::num(0.0), Val::num(0.0), Val::num(PANEL_W), Val::num(h)])?;
    call(g, "endFill", &[])?;
    call(list, "addChild", &[ground])?;
    let mut rows = [Val::NULL; MOST_CHOICES];
    for (i, l) in labels.iter().enumerate() {
        let row = panel(l, 0.0, 0.0)?;
        set(row, "y", Val::num(i as f64 * CHOICE_H))?;
        call(list, "addChild", &[row])?;
        on(get(row, "plate")?, "click", false, "choice clicked", choice_clicked)?;
        rows[i] = row;
    }
    on(get(main, "plate")?, "click", false, "dropdown clicked", dropdown_clicked)?;
    Ok(Dropdown { panel: main, value, list, rows, n: labels.len() })
}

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
    let fps = dropdown("Max FPS", RIGHT_X, y + LINE, &settings::FPS_CHOICES.map(settings::fps_label))?;
    let lanczos = panel("Apply Lanczos filter", LEFT_X, y + 2.0 * LINE)?;
    let trees = panel("Sharper trees", RIGHT_X, y + 2.0 * LINE)?;
    let tab = panel("Tab to enrage wave", LEFT_X, y + 3.0 * LINE)?;
    let fullscreen = dropdown("Fullscreen Type", RIGHT_X, y + 3.0 * LINE, &FULLSCREENS.map(|f| f.1.to_string()))?;
    let hints = panel("Skip loading hints", LEFT_X, y + 4.0 * LINE)?;
    let tooltips = panel("Scale tooltip size", RIGHT_X, y + 4.0 * LINE)?;

    for item in [title, vsync, fps.panel, lanczos, trees, tab, fullscreen.panel, hints, tooltips] {
        call(items, "push", &[item])?;
        call(cnt, "addChild", &[item])?;
    }
    set(scr, "vpYMax", Val::num((y + 4.0 * LINE - VIEW).max(0.0)))?;
    call(scr, "renderViewport", &[])?;

    on(get(vsync, "plate")?, "click", false, "vsync clicked", vsync_clicked)?;
    on(get(lanczos, "plate")?, "click", false, "lanczos clicked", lanczos_clicked)?;
    on(get(trees, "plate")?, "click", false, "trees clicked", trees_clicked)?;
    on(get(tab, "plate")?, "click", false, "tab clicked", tab_clicked)?;
    on(get(hints, "plate")?, "click", false, "hints clicked", hints_clicked)?;
    on(get(tooltips, "plate")?, "click", false, "tooltips clicked", tooltips_clicked)?;
    // a press anywhere else closes the list (on the stage itself there is
    // no capture phase)
    let stage = Val::obj(display::player().stage);
    on(stage, "mouseDown", true, "pressed", pressed)?;
    on(stage, "mouseDown", false, "pressed", pressed)?;
    on(stage, "keyDown", false, "key down", key_down)?;
    on(stage, "keyUp", false, "key up", key_up)?;
    Ok(Some(Parts { mc, scr, vsync, fps, lanczos, trees, tab, hints, tooltips, fullscreen }))
}

/// Show the current settings.
fn show(p: &Parts) -> RF<()> {
    let frame = |on: bool| [Val::int(if on { 2 } else { 1 })];
    call(get(p.vsync, "btn")?, "gotoAndStop", &frame(settings::vsync()))?;
    call(get(p.lanczos, "btn")?, "gotoAndStop", &frame(settings::lanczos()))?;
    call(get(p.trees, "btn")?, "gotoAndStop", &frame(settings::sharp_trees()))?;
    call(get(p.tab, "btn")?, "gotoAndStop", &frame(settings::tab_enrage()))?;
    call(get(p.hints, "btn")?, "gotoAndStop", &frame(settings::skip_hints()))?;
    call(get(p.tooltips, "btn")?, "gotoAndStop", &frame(settings::scale_tooltips()))?;
    show_choice(&p.fps, settings::FPS_CHOICES.iter().position(|&f| f == settings::max_fps()))?;
    show_choice(&p.fullscreen, FULLSCREENS.iter().position(|f| f.0 == settings::exclusive_fullscreen()))
}

/// Show choice number `chosen` on the panel and in its list.
fn show_choice(d: &Dropdown, chosen: Option<usize>) -> RF<()> {
    for (i, &row) in d.rows().iter().enumerate() {
        let b = get(row, "btn")?;
        call(b, "gotoAndStop", &[Val::int(2)])?;
        set(b, "visible", Val::bool(chosen == Some(i)))?;
        if chosen == Some(i) {
            set(d.value, "text", get(row, "tf.text")?)?;
        }
    }
    // text fields keep 2 pixels around their text
    let w = num(d.value, "textWidth")?;
    set(d.value, "x", Val::num(BOX_X - 12.0 - w))
}

// ------------------------------------------------------------------ clicks

/// Open the list of `d`, or none; one that is open closes.
fn open_list(p: &Parts, d: Option<Dropdown>) -> RF<()> {
    let cnt = get(p.mc, "cnt")?;
    if let Some(old) = state().open.take() {
        if is_child(old.list, cnt) {
            call(cnt, "removeChild", &[old.list])?;
        }
    }
    if let Some(d) = d {
        let y = num(d.panel, "y")?;
        set(d.list, "x", Val::num(RIGHT_X))?;
        set(d.list, "y", Val::num(y - CHOICE_H * d.n as f64))?;
        call(cnt, "addChild", &[d.list])?;
        state().open_y = y;
    }
    state().open = d;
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

fn tab_clicked(_: Val, _: &[Val]) -> R {
    if let Some(p) = state().parts {
        settings::set_tab_enrage(!settings::tab_enrage());
        show(&p)?;
    }
    Ok(Val::UNDEF)
}

fn hints_clicked(_: Val, _: &[Val]) -> R {
    if let Some(p) = state().parts {
        settings::set_skip_hints(!settings::skip_hints());
        show(&p)?;
    }
    Ok(Val::UNDEF)
}

fn tooltips_clicked(_: Val, _: &[Val]) -> R {
    if let Some(p) = state().parts {
        settings::set_scale_tooltips(!settings::scale_tooltips());
        // (this option's own tooltip is drawn before the next frame)
        sync_projector_zoom();
        show(&p)?;
    }
    Ok(Val::UNDEF)
}

fn dropdown_clicked(_: Val, args: &[Val]) -> R {
    if let (Some(p), Some(&e)) = (state().parts, args.first()) {
        let target = events::ev(e)?.current_target;
        let clicked = [p.fps, p.fullscreen].into_iter().find(|d| is_child(target, d.panel));
        let was = state().open.map(|d| d.panel.obj_ptr());
        open_list(&p, clicked.filter(|d| was != Some(d.panel.obj_ptr())))?;
    }
    Ok(Val::UNDEF)
}

fn choice_clicked(_: Val, args: &[Val]) -> R {
    if let (Some(p), Some(&e)) = (state().parts, args.first()) {
        let target = events::ev(e)?.current_target;
        let choice = |d: &Dropdown| d.rows().iter().position(|&r| is_child(target, r));
        if let Some(i) = choice(&p.fps) {
            settings::set_max_fps(settings::FPS_CHOICES[i]);
        } else if let Some(i) = choice(&p.fullscreen) {
            // (the window follows at its next drawing if it is fullscreen)
            settings::set_exclusive_fullscreen(FULLSCREENS[i].0);
        }
        open_list(&p, None)?;
        show(&p)?;
    }
    Ok(Val::UNDEF)
}

fn pressed(_: Val, args: &[Val]) -> R {
    if let (Some(d), Some(p), Some(&e)) = (state().open, state().parts, args.first()) {
        let mut o = events::ev(e)?.target.obj_ptr();
        while !o.is_null() {
            if o == d.list.obj_ptr() || o == d.panel.obj_ptr() {
                return Ok(Val::UNDEF);
            }
            o = disp(unsafe { &*o }).parent;
        }
        open_list(&p, None)?;
    }
    Ok(Val::UNDEF)
}

// ------------------------------------------------------------------ loading

/// The game has just begun to load a battle (GroundTextureBuilder.
/// startCreatingGroundTexture has run): its first `extraWaitingForHints`
/// frames only give time to read the tip on the loading screen. Take them
/// out, unless the screen shows the compass's gems: they are the clue to
/// a puzzle, shown nowhere else (the game waits longer for them too).
pub fn battle_loading() {
    if settings::skip_hints() {
        check(skip_wait());
    }
}

fn skip_wait() -> RF<()> {
    let gv = class(GAME, "GV")?;
    if get(gv, "main.mcAsyncThreadProgressBar.compassMarker0.visible")? != Val::bool(false) {
        return Ok(());
    }
    let builder = class(&format!("{GAME}.utils"), "GroundTextureBuilder")?;
    let wait = num(builder, "extraWaitingForHints")?;
    set(builder, "extraWaitingForHints", Val::int(0))?;
    // the percentage shown counts them
    let left = Val::num((num(gv, "progressWaiting")? - wait).max(0.0));
    set(gv, "progressWaiting", left)?;
    set(gv, "progressWaitingMax", left)
}

// ------------------------------------------------------------------ Tab on a wave stone

const TAB: u32 = 9;

fn key_down(_: Val, args: &[Val]) -> R {
    let Some(&e) = args.first() else { return Ok(Val::UNDEF) };
    if num(e, "keyCode")? as u32 != TAB || std::mem::replace(&mut state().tab_down, true) {
        return Ok(Val::UNDEF);
    }
    // Alt+Tab and the like belong to the system
    let held = |name| -> RF<bool> { Ok(get(e, name)? == Val::bool(true)) };
    if settings::tab_enrage() && !held("altKey")? && !held("ctrlKey")? {
        check(enrage_hovered());
    }
    Ok(Val::UNDEF)
}

fn key_up(_: Val, args: &[Val]) -> R {
    if let Some(&e) = args.first() {
        if num(e, "keyCode")? as u32 == TAB {
            state().tab_down = false;
        }
    }
    Ok(Val::UNDEF)
}

fn index(array: Val, i: u32) -> R {
    props::get_rt(array, &NsSpec::One(NS_PUBLIC), Val::uint(i))
}

/// The wave stone under the pointer (their place in the list on screen).
fn hovered_stone(stones: Val) -> RF<Option<u32>> {
    let p = display::player();
    let mut o = input::pick(p.mouse_x, p.mouse_y);
    let n = num(stones, "length")? as u32;
    while !o.is_null() {
        for i in 0..n {
            if index(stones, i)?.obj_ptr() == o {
                return Ok(Some(i));
            }
        }
        o = disp(unsafe { &*o }).parent;
    }
    Ok(None)
}

/// Enrage the wave under the pointer as Shift-dropped grade 1 gem bombs
/// would, as many as the gem bomb counter says, for their mana. No gem of
/// the player's is used. The game's own code does the enraging.
fn enrage_hovered() -> RF<()> {
    let core = get(class(GAME, "GV")?, "ingameCore")?;
    if core.is_nullish() || get(core, "isGuiLocked")? == Val::bool(true) || get(core, "isFirstStageTutorialRunning")? == Val::bool(true) {
        return Ok(());
    }
    // the game takes no gem bombs outside a running battle, nor while a
    // shrine is active or a scripted scene runs
    let playing = get(class(&format!("{GAME}.constants"), "IngameStatus")?, "PLAYING")?;
    if !conv::strict_equals(get(core, "ingameStatus")?, playing) {
        return Ok(());
    }
    // the gem bomb is not available on every field
    if index(get(core, "arrIsSpellBtnVisible")?, 12)? != Val::bool(true) {
        return Ok(());
    }
    let Some(stone) = hovered_stone(get(core, "cnt.mcIngameFrame.warkStones")?)? else { return Ok(()) };
    let wave = stone as f64 + call(get(core, "currentWark")?, "g", &[])?.numv() + 1.0;
    // the stones also stand for sparks, which are not enraged
    let target = index(get(core, "warks")?, wave as u32)?;
    let wave_class = class(&format!("{GAME}.entity"), "Wave")?;
    let Some(&ObjKind::Class(wave_class)) = wave_class.as_obj().map(|o| &o.kind) else { return Ok(()) };
    if !props::is_type(target, wave_class) {
        return Ok(());
    }

    // grade 1 is the game's grade 0
    let price = index(get(core, "gemCreatingBaseManaCosts")?, 0)?.numv();
    let count = num(core, "gemBombPrototypeModeAmount")?;
    if call(core, "getMana", &[])?.numv() < price * count {
        return not_enough_mana(count > 1.0);
    }
    // its colour only tints the flash
    let kind = get(class(&format!("{GAME}.constants"), "GemComponentType")?, "CRITHIT")?;
    let gem = call(get(class(GAME, "GV")?, "ingameCreator")?, "createGem", &[Val::num(0.0), kind, Val::bool(false)])?;

    // a click with Shift held
    let (yes, no, zero) = (Val::bool(true), Val::bool(false), Val::num(0.0));
    let click = make("flash.events", "MouseEvent", &[text("click"), yes, no, zero, zero, Val::NULL, no, no, yes])?;
    let button = get(core, "cnt.mcIngameFrame.btnCastThrow.frameSelected")?;
    let look = get(button, "currentFrame")?;
    let status = get(core, "actionStatus")?;
    let slot = get(core, "selectedSlotNum")?;
    let slots = get(core, "inventorySlots")?;
    let public = NsSpec::One(NS_PUBLIC);
    // the game bombs with the gem in the selected slot: ours stands there
    // for the length of the call
    let kept = index(slots, 0)?;
    props::set_rt(slots, &public, Val::uint(0), gem, false)?;
    let cast = (|| -> RF<()> {
        set(core, "actionStatus", get(class(&format!("{GAME}.constants"), "ActionStatus")?, "CAST_GEMBOMB_INITIATED")?)?;
        set(core, "selectedSlotNum", Val::num(0.0))?;
        // frame 2: the gem is copied, not thrown away
        call(button, "gotoAndStop", &[Val::int(2)])?;
        call(get(core, "spellCaster")?, "castEnrageWave", &[Val::num(wave), click])?;
        Ok(())
    })();
    props::set_rt(slots, &public, Val::uint(0), kept, false)?;
    set(core, "actionStatus", status)?;
    set(core, "selectedSlotNum", slot)?;
    call(button, "gotoAndStop", &[look])?;
    // our gem's picture must not stay on the screen
    let mc = get(gem, "mc")?;
    if !mc.is_nullish() {
        let parent = get(mc, "parent")?;
        if !parent.is_nullish() {
            call(parent, "removeChild", &[mc])?;
        }
    }
    // the wave's panel was drawn naming our gem as the selected one
    set(core, "lastShownWarkId", Val::num(f64::NAN))?;
    call(get(core, "infoPanelRenderer")?, "renderInfoPanel", &[])?;
    cast
}

/// The game's own complaint, at the pointer.
fn not_enough_mana(several: bool) -> RF<()> {
    let gv = class(GAME, "GV")?;
    call(class(GAME, "SB")?, "playSound", &[text("sndalert")])?;
    let main = get(gv, "main")?;
    let (x, y) = (num(main, "mouseX")?, num(main, "mouseY")?);
    let y = if y < 60.0 { y + 30.0 } else { y - 20.0 };
    let random = || -> RF<f64> { Ok(call(class("", "Math")?, "random", &[])?.numv() * 3.0) };
    let words = if several { "Not enough mana for multidrop" } else { "Not enough mana" };
    let n = Val::num;
    call(
        get(gv, "vfxEngine")?,
        "createFloatingText",
        &[n(x), n(y), text(words), Val::int(16768392), n(12.0), text("center"), n(random()? - 1.5), n(-4.0 - random()?), n(0.0), n(0.55), n(12.0), n(0.0), n(1000.0)],
    )?;
    Ok(())
}

// ------------------------------------------------------------------ panel size

/// Before each game frame: tell the game how large the window is.
///
/// The original's stage has the window's size, and Main.onResize keeps the
/// scale in GV.projectorZoom. The game draws its info and floater panels for
/// it, at the output's own pixels, and lets them grow half as fast as the
/// rest. Here the stage stays 1088x612, so onResize only ever finds 1.
/// That is left so for panels that grow like the rest (the "Scale tooltip
/// size" option).
pub fn sync_projector_zoom() {
    // (GV once the game has made its Main: not before the game would)
    let s = state();
    if (s.parts.is_none() && !s.failed) || s.zoom_failed {
        return;
    }
    let zoom = if settings::scale_tooltips() { 1.0 } else { crate::render::output_scale() };
    let sync = || -> RF<()> {
        let gv = class(GAME, "GV")?;
        if num(gv, "projectorZoom")? != zoom {
            set(gv, "projectorZoom", Val::num(zoom))?;
        }
        Ok(())
    };
    s.zoom_failed = !check(sync());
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
    if shown || s.open.is_some() {
        s.failed = !check(update(&p, shown));
    }
}

fn update(p: &Parts, shown: bool) -> RF<()> {
    // the list does not stay when the screen is closed or scrolled
    if let Some(d) = state().open {
        if !shown || num(d.panel, "y")? != state().open_y {
            open_list(p, None)?;
        }
    }
    if !shown {
        return Ok(());
    }
    if let Some(d) = state().open {
        let (x, y) = (num(d.list, "mouseX")?, num(d.list, "mouseY")?);
        let h = CHOICE_H * d.n as f64;
        let inside = (0.0..PANEL_W).contains(&x) && (0.0..h).contains(&y);
        let over = inside.then(|| (y / CHOICE_H) as usize);
        for (i, &row) in d.rows().iter().enumerate() {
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
        highlight(d.panel, true)?;
        return Ok(());
    }
    let lit = |panel: Val| -> RF<bool> { Ok(num(panel, "plate.currentFrame")? == 2.0) };
    if lit(p.vsync)? {
        show_info(p, "Draws in step with the screen's refresh.\nTurning it off lowers input delay, but the picture may tear")?;
    } else if lit(p.fps.panel)? {
        show_info(p, "Most frames drawn per second. Movement is smoothed up to this rate; the game's speed does not change.\n\nWith vertical sync on, the screen's refresh rate is the upper limit")?;
    } else if lit(p.lanczos)? {
        show_info(p, "Enlarges the game's low-resolution pictures (such as the battlefield ground) smoothly with a Lanczos filter, instead of as blocky squares.\n\nPictures already made keep their look until the game makes them again (for example, at the next battle)")?;
    } else if lit(p.trees)? {
        show_info(p, "Draws the battlefield's trees at the screen's full resolution.\n\nWhen off, trees are drawn at the game's own resolution and enlarged like the ground around them, so the whole battlefield has the same look.\n\nTakes effect at the next battle")?;
    } else if lit(p.tab)? {
        show_info(p, "Press tab to enrage a wave. The amount enraged is based on the gem bomb counter.")?;
    } else if lit(p.hints)? {
        show_info(p, "Loads levels as fast as possible instead of waiting the obligatory 2 second timer for viewing a loading hint.\n\nStill waits for important loading hints and puzzles.")?;
    } else if lit(p.tooltips)? {
        show_info(p, "Scales the size of tooltips to grow with higher resolution.\n\nTurning this off follows the original game's logic of making the tooltips smaller as the game's resolution increases.")?;
    } else if lit(p.fullscreen.panel)? {
        show_info(p, "Change the default fullscreen type when turning on fullscreen.")?;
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
