//! Keyboard shortcuts: the table of actions and their default keys, the user's bindings and how
//! they're kept, dispatch from the main window's keys, and the Keyboard Shortcuts dialog where
//! they're rebound (React: lib/shortcuts.ts, hooks/useShortcuts.ts, the AppInitializer dispatch
//! and the UserMenu shortcuts modal).
//!
//! A combo names the physical key as the web's `KeyboardEvent.code` does ("KeyS", "ArrowRight",
//! "Equal"), which is what Rune's `Tx::physical_key` reports (winit's `KeyCode` spells its
//! variants the same way), so a binding saved here reads exactly as the React app's did, and a
//! shortcut stays on its key whatever the keyboard layout.

use crate::controller::{self, Cmd};
use crate::glyph::{G, glyph};
use crate::interact::{self, Fav, Kind, Say};
use crate::ui::{t, white};
use crate::views::Dialog;
use crate::{App, shell, theme};
use rune::{El, Key, KeyEvent, Mods, PhysicalKeyCode, Shortcut, ShortcutError, Tx, col, el, row, text};
use rune_kit::{ShortcutRecorder, ShortcutRecorderState, shortcut_error_message};
use serde_json::{Map, Value, json};
use std::cell::{Cell, UnsafeCell};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    PlayPause,
    NextTrack,
    PrevTrack,
    VolumeUp,
    VolumeDown,
    MuteToggle,
    LikeToggle,
    ToggleShuffle,
    ToggleRepeat,
    FocusSearch,
    RefreshData,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ToggleExclusive,
    ToggleBitPerfect,
    ToggleShortcuts,
    CloseWindow,
    QuitApp,
}

/// A key and the modifiers held with it. `mod` is Ctrl (or the logo key), as the React combo's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Combo {
    pub code: String,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

const fn c(code: &'static str, ctrl: bool, shift: bool, alt: bool) -> (&'static str, bool, bool, bool) {
    (code, ctrl, shift, alt)
}

pub struct Meta {
    pub id: Action,
    /// The id the React app stores the binding under.
    pub key: &'static str,
    pub label: &'static str,
    default: (&'static str, bool, bool, bool),
    /// False: a held key's auto-repeat doesn't run it again.
    pub repeatable: bool,
    /// Not rebindable: always on its default, shown read-only, its combo reserved.
    pub fixed: bool,
}

impl Meta {
    pub fn default_combo(&self) -> Combo {
        let (code, ctrl, shift, alt) = self.default;
        Combo { code: code.to_string(), ctrl, shift, alt }
    }
}

const fn m(id: Action, key: &'static str, label: &'static str, default: (&'static str, bool, bool, bool), repeatable: bool, fixed: bool) -> Meta {
    Meta { id, key, label, default, repeatable, fixed }
}

/// The React ACTION_REGISTRY, in its order (the dialog lists them so).
pub static REGISTRY: [Meta; 19] = [
    m(Action::PlayPause, "playPause", "Play / Pause", c("Space", false, false, false), true, false),
    m(Action::NextTrack, "nextTrack", "Next track", c("ArrowRight", true, false, false), false, false),
    m(Action::PrevTrack, "prevTrack", "Previous track", c("ArrowLeft", true, false, false), false, false),
    m(Action::VolumeUp, "volumeUp", "Volume up", c("ArrowUp", true, false, false), true, false),
    m(Action::VolumeDown, "volumeDown", "Volume down", c("ArrowDown", true, false, false), true, false),
    m(Action::MuteToggle, "muteToggle", "Mute / Unmute", c("KeyM", false, false, false), false, false),
    m(Action::LikeToggle, "likeToggle", "Like / Unlike current track", c("KeyL", false, false, false), false, false),
    m(Action::ToggleShuffle, "toggleShuffle", "Shuffle on / off", c("KeyS", false, false, true), false, false),
    m(Action::ToggleRepeat, "toggleRepeat", "Repeat off / all / one", c("KeyR", false, false, true), false, false),
    m(Action::FocusSearch, "focusSearch", "Focus search bar", c("KeyK", true, false, false), true, false),
    m(Action::RefreshData, "refreshData", "Refresh app data", c("KeyR", true, true, false), true, true),
    m(Action::ZoomIn, "zoomIn", "Zoom in", c("Equal", true, false, false), true, false),
    m(Action::ZoomOut, "zoomOut", "Zoom out", c("Minus", true, false, false), true, false),
    m(Action::ZoomReset, "zoomReset", "Reset zoom to 100%", c("Digit0", true, false, false), true, false),
    m(Action::ToggleExclusive, "toggleExclusive", "Toggle exclusive output", c("KeyE", true, false, false), false, false),
    m(Action::ToggleBitPerfect, "toggleBitPerfect", "Toggle bit-perfect mode", c("KeyB", true, false, false), false, false),
    m(Action::ToggleShortcuts, "toggleShortcuts", "Show keyboard shortcuts", c("Slash", false, true, false), true, false),
    m(Action::CloseWindow, "closeWindow", "Close window", c("KeyW", true, false, false), false, false),
    m(Action::QuitApp, "quitApp", "Quit SONE", c("KeyQ", true, false, false), false, false),
];

/// Keys the dismissal stack owns: listed so they stay discoverable, never bindable.
pub const FIXED_KEY_DOCS: [(&str, &str); 1] = [("Escape", "Dismiss topmost overlay")];

pub fn meta(id: Action) -> &'static Meta {
    REGISTRY.iter().find(|a| a.id == id).expect("every action is registered")
}

/// Combos no action may take: Ctrl+R (the webview's reload in the original), the fixed
/// actions' and Escape.
fn reserved() -> Vec<Combo> {
    let mut r = vec![Combo { code: "KeyR".into(), ctrl: true, shift: false, alt: false }];
    r.extend(REGISTRY.iter().filter(|a| a.fixed).map(Meta::default_combo));
    r.extend(FIXED_KEY_DOCS.iter().map(|(code, _)| Combo { code: (*code).into(), ctrl: false, shift: false, alt: false }));
    r
}

pub fn is_reserved(c: &Combo) -> bool {
    reserved().contains(c)
}

// ------------------------------------------------------------------ bindings

/// Each action's combo, None when unbound. Indexed as `REGISTRY`.
pub type Bindings = Vec<Option<Combo>>;

/// The localStorage key the React app keeps them under (`sone.shortcuts.v2`), here a key of the
/// shell's store (shell.rs), with the same JSON: `{ actionId: {code, mod, shift, alt} | null }`.
pub const STORAGE_KEY: &str = "sone.shortcuts.v2";

pub fn defaults() -> Bindings {
    REGISTRY.iter().map(|a| Some(a.default_combo())).collect()
}

fn combo_json(c: &Option<Combo>) -> Value {
    match c {
        Some(c) => json!({"code": c.code, "mod": c.ctrl, "shift": c.shift, "alt": c.alt}),
        None => Value::Null,
    }
}

fn combo_of(v: &Value) -> Option<Combo> {
    Some(Combo { code: v["code"].as_str()?.to_string(), ctrl: v["mod"].as_bool()?, shift: v["shift"].as_bool()?, alt: v["alt"].as_bool()? })
}

pub fn to_json(b: &Bindings) -> Value {
    Value::Object(REGISTRY.iter().zip(b).map(|(a, c)| (a.key.to_string(), combo_json(c))).collect::<Map<_, _>>())
}

/// What a stored map binds: its well-formed combos, an explicit `null` unbound, and for an id it
/// lacks (an action added since it was saved) the default, unless that combo is taken or
/// reserved (React `fillMissingBindings`). A fixed action always has its default.
pub fn from_json(stored: &Value) -> Bindings {
    let Some(obj) = stored.as_object() else { return defaults() };
    let mut claimed: Vec<Combo> = obj.values().filter_map(combo_of).collect();
    claimed.extend(REGISTRY.iter().filter(|a| a.fixed).map(Meta::default_combo));
    REGISTRY
        .iter()
        .map(|a| {
            if a.fixed {
                return Some(a.default_combo());
            }
            match obj.get(a.key) {
                Some(v) => combo_of(v),
                None => {
                    let d = a.default_combo();
                    if claimed.contains(&d) || is_reserved(&d) {
                        None
                    } else {
                        claimed.push(d.clone());
                        Some(d)
                    }
                }
            }
        })
        .collect()
}

static BINDINGS: Mutex<Option<Bindings>> = Mutex::new(None);
static BINDINGS_GEN: AtomicU64 = AtomicU64::new(1);

/// The bindings in force: what's saved, else the defaults.
pub fn bindings() -> Bindings {
    let mut b = BINDINGS.lock().unwrap();
    b.get_or_insert_with(|| {
        let stored = shell::store_get(STORAGE_KEY);
        let b = stored.as_ref().map(from_json).unwrap_or_else(defaults);
        // React writes the filled map back at startup, so a later default can't steal a key.
        if stored.is_some_and(|s| to_json(&b) != s) {
            shell::store_set(STORAGE_KEY, to_json(&b));
        }
        b
    })
    .clone()
}

fn set_bindings(b: Bindings) {
    shell::store_set(STORAGE_KEY, to_json(&b));
    *BINDINGS.lock().unwrap() = Some(b);
    BINDINGS_GEN.fetch_add(1, Ordering::Relaxed);
}

/// Bind `id` to `combo`, taking it from any other action that held it (the dialog's capture).
pub fn rebind(mut b: Bindings, id: Action, combo: Combo) -> Bindings {
    for (a, slot) in REGISTRY.iter().zip(b.iter_mut()) {
        if a.id != id && slot.as_ref() == Some(&combo) {
            *slot = None;
        }
    }
    if let Some(i) = REGISTRY.iter().position(|a| a.id == id) {
        b[i] = Some(combo);
    }
    b
}

/// Clear `id`'s binding (`null` in `sone.shortcuts.v2`).
pub fn unbind(mut b: Bindings, id: Action) -> Bindings {
    if let Some(i) = REGISTRY.iter().position(|a| a.id == id) {
        b[i] = None;
    }
    b
}

// ------------------------------------------------------------------ Combo <-> rune::Shortcut

/// Maps a W3C `KeyboardEvent.code` / `PhysicalKeyCode` `Debug` name to a `PhysicalKeyCode`
/// accepted by [`rune::Shortcut`].
pub fn physical_key_from_code(code: &str) -> Option<PhysicalKeyCode> {
    use PhysicalKeyCode::*;
    Some(match code {
        "KeyA" => KeyA, "KeyB" => KeyB, "KeyC" => KeyC, "KeyD" => KeyD, "KeyE" => KeyE,
        "KeyF" => KeyF, "KeyG" => KeyG, "KeyH" => KeyH, "KeyI" => KeyI, "KeyJ" => KeyJ,
        "KeyK" => KeyK, "KeyL" => KeyL, "KeyM" => KeyM, "KeyN" => KeyN, "KeyO" => KeyO,
        "KeyP" => KeyP, "KeyQ" => KeyQ, "KeyR" => KeyR, "KeyS" => KeyS, "KeyT" => KeyT,
        "KeyU" => KeyU, "KeyV" => KeyV, "KeyW" => KeyW, "KeyX" => KeyX, "KeyY" => KeyY,
        "KeyZ" => KeyZ,
        "Digit0" => Digit0, "Digit1" => Digit1, "Digit2" => Digit2, "Digit3" => Digit3, "Digit4" => Digit4,
        "Digit5" => Digit5, "Digit6" => Digit6, "Digit7" => Digit7, "Digit8" => Digit8, "Digit9" => Digit9,
        "F1" => F1, "F2" => F2, "F3" => F3, "F4" => F4, "F5" => F5, "F6" => F6,
        "F7" => F7, "F8" => F8, "F9" => F9, "F10" => F10, "F11" => F11, "F12" => F12,
        "F13" => F13, "F14" => F14, "F15" => F15, "F16" => F16, "F17" => F17, "F18" => F18,
        "F19" => F19, "F20" => F20, "F21" => F21, "F22" => F22, "F23" => F23, "F24" => F24,
        "Escape" => Escape, "Enter" => Enter, "Space" => Space, "Tab" => Tab,
        "Backspace" => Backspace, "Delete" => Delete, "Insert" => Insert,
        "Home" => Home, "End" => End, "PageUp" => PageUp, "PageDown" => PageDown,
        "ArrowLeft" => ArrowLeft, "ArrowRight" => ArrowRight, "ArrowUp" => ArrowUp, "ArrowDown" => ArrowDown,
        "PrintScreen" => PrintScreen,
        "Minus" => Minus, "Equal" => Equal, "Comma" => Comma, "Period" => Period,
        "Slash" => Slash, "Semicolon" => Semicolon, "Quote" => Quote,
        "BracketLeft" => BracketLeft, "BracketRight" => BracketRight,
        "Backslash" => Backslash, "Backquote" => Backquote,
        _ => return None,
    })
}

/// Converts a SONE [`Combo`] (from `sone.shortcuts.v2`) into a [`rune::Shortcut`] for
/// [`rune_kit::ShortcutRecorder`]. Returns `None` for legacy key codes outside `Shortcut`'s
/// supported physical key set.
pub fn combo_to_shortcut(c: &Combo) -> Option<Shortcut> {
    let key = physical_key_from_code(&c.code)?;
    let mods = Mods { ctrl: c.ctrl, alt: c.alt, shift: c.shift, cmd: false, logo: false };
    Shortcut::from_physical_key(key, mods).ok()
}

/// Converts a [`rune::Shortcut`] recorded by [`rune_kit::ShortcutRecorder`] back into SONE's
/// `sone.shortcuts.v2` [`Combo`] format (normalizing `ctrl`/`cmd`/`logo` into `Combo::ctrl`).
pub fn shortcut_to_combo(s: &Shortcut) -> Combo {
    let m = s.modifiers();
    Combo {
        code: format!("{:?}", s.physical_key()),
        ctrl: m.ctrl || m.cmd || m.logo,
        shift: m.shift,
        alt: m.alt,
    }
}

/// Validates and applies a proposed [`ShortcutRecorder`] change against `b`, rejecting reserved
/// combos with [`ShortcutError::Conflict`].
fn apply_recorded(b: Bindings, id: Action, proposed: Option<&Shortcut>) -> Result<Bindings, ShortcutError> {
    match proposed {
        None => Ok(unbind(b, id)),
        Some(sc) => {
            let combo = shortcut_to_combo(sc);
            if is_reserved(&combo) {
                return Err(ShortcutError::Conflict);
            }
            Ok(rebind(b, id, combo))
        }
    }
}

/// The action `combo` runs, if any. A fixed action wins a collision, as its combo is reserved.
pub fn action_for(b: &Bindings, combo: &Combo) -> Option<Action> {
    let hit = |fixed: bool| REGISTRY.iter().zip(b).find(|(a, c)| a.fixed == fixed && c.as_ref() == Some(combo)).map(|(a, _)| a.id);
    hit(true).or_else(|| hit(false))
}

// ------------------------------------------------------------------ reading keys

const MODIFIER_CODES: [&str; 8] = ["ControlLeft", "ControlRight", "SuperLeft", "SuperRight", "ShiftLeft", "ShiftRight", "AltLeft", "AltRight"];

/// The combo a key press makes, as the React `keyFromEvent` reads it; None for a modifier alone.
/// The physical key names it; without one (a synthetic key), it's derived from the logical key.
pub fn combo_from(e: &KeyEvent, tx: &Tx) -> Option<Combo> {
    let code = match tx.physical_key() {
        Some(k) => format!("{k:?}"),
        None => code_of(&e.key)?,
    };
    if MODIFIER_CODES.contains(&code.as_str()) || matches!(e.key, Key::Modifier { .. }) {
        return None;
    }
    let m = e.mods;
    Some(Combo { code, ctrl: m.ctrl || m.cmd || m.logo, shift: m.shift, alt: m.alt })
}

/// The `code` of a logical key on a US layout, for keys with no physical origin.
fn code_of(k: &Key) -> Option<String> {
    let ch = |c: char| -> Option<String> {
        Some(match c.to_ascii_lowercase() {
            ' ' => "Space".into(),
            l @ 'a'..='z' => format!("Key{}", l.to_ascii_uppercase()),
            d @ '0'..='9' => format!("Digit{d}"),
            '=' | '+' => "Equal".into(),
            '-' | '_' => "Minus".into(),
            '/' | '?' => "Slash".into(),
            '\\' | '|' => "Backslash".into(),
            '[' | '{' => "BracketLeft".into(),
            ']' | '}' => "BracketRight".into(),
            ',' | '<' => "Comma".into(),
            '.' | '>' => "Period".into(),
            ';' | ':' => "Semicolon".into(),
            '\'' | '"' => "Quote".into(),
            '`' | '~' => "Backquote".into(),
            _ => return None,
        })
    };
    Some(match k {
        Key::Text(t) => ch(t.chars().next()?)?,
        Key::Command(c) => ch(*c)?,
        Key::Enter => "Enter".into(),
        Key::Backspace => "Backspace".into(),
        Key::Delete => "Delete".into(),
        Key::Left => "ArrowLeft".into(),
        Key::Right => "ArrowRight".into(),
        Key::Up => "ArrowUp".into(),
        Key::Down => "ArrowDown".into(),
        Key::Home => "Home".into(),
        Key::End => "End".into(),
        Key::PageUp => "PageUp".into(),
        Key::PageDown => "PageDown".into(),
        Key::Insert => "Insert".into(),
        Key::Escape => "Escape".into(),
        Key::Tab => "Tab".into(),
        Key::Function(n) => format!("F{n}"),
        _ => return None,
    })
}

fn code_display(code: &str) -> String {
    let named = match code {
        "Space" => "Space",
        "ArrowUp" => "↑",
        "ArrowDown" => "↓",
        "ArrowLeft" => "←",
        "ArrowRight" => "→",
        "Escape" => "Esc",
        "Delete" => "Del",
        "PageUp" => "PgUp",
        "PageDown" => "PgDn",
        "Equal" => "=",
        "Minus" => "-",
        "Slash" => "/",
        "Backslash" => "\\",
        "BracketLeft" => "[",
        "BracketRight" => "]",
        "Comma" => ",",
        "Period" => ".",
        "Semicolon" => ";",
        "Quote" => "'",
        "Backquote" => "`",
        _ => "",
    };
    if !named.is_empty() {
        return named.into();
    }
    if let Some(k) = code.strip_prefix("Key") {
        return k.into();
    }
    if let Some(d) = code.strip_prefix("Digit") {
        return d.into();
    }
    if let Some(n) = code.strip_prefix("Numpad") {
        return format!("Num{n}");
    }
    code.into()
}

/// "Ctrl + Alt + Shift + K", or "—" unbound (React `formatCombo`).
pub fn format(c: Option<&Combo>) -> String {
    let Some(c) = c else { return "—".into() };
    let mut parts: Vec<String> = Vec::new();
    if c.ctrl {
        parts.push("Ctrl".into());
    }
    if c.alt {
        parts.push("Alt".into());
    }
    if c.shift {
        parts.push("Shift".into());
    }
    parts.push(code_display(&c.code));
    parts.join(" + ")
}

// ------------------------------------------------------------------ dispatch

/// The main window's keys: active [`ShortcutRecorder`] capture takes precedence (physical input
/// routes straight to the focused recorder; logical keys arriving while capturing are swallowed
/// so app shortcuts never fire behind it), then the bound actions. Escape's layers stay
/// `main.rs`'s (they run before this, unless capturing).
pub fn on_key(s: &mut App, e: &KeyEvent, tx: &mut Tx) -> bool {
    if editing().is_some() {
        if s.nav.dialog != Some(Dialog::Shortcuts) {
            stop_editing();
        } else {
            if matches!(e.key, Key::Escape) {
                stop_editing();
            }
            return true;
        }
    }
    let Some(combo) = combo_from(e, tx) else { return false };
    let Some(id) = action_for(&bindings(), &combo) else { return false };
    let meta = meta(id);
    if !meta.repeatable && tx.key_repeat() {
        return true;
    }
    // In a text field only Ctrl and Alt chords stay live (Alt chords type nothing).
    let typing = s.nav.search.focused || s.nav.filter.focused;
    if typing && !combo.ctrl && !combo.alt {
        return false;
    }
    run(s, id, tx);
    true
}

/// A key in the search field, before its editor sees it: Ctrl and Alt chords that are bound run
/// their action there too (the React handler listens on the window, so Ctrl+→ skips a track even
/// from the search box instead of moving the caret by a word).
pub fn field_key(s: &mut App, e: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(combo) = combo_from(e, tx).filter(|c| c.ctrl || c.alt) else { return false };
    let Some(id) = action_for(&bindings(), &combo) else { return false };
    if !meta(id).repeatable && tx.key_repeat() {
        return true;
    }
    run(s, id, tx);
    true
}

/// The volume Mute put away, for Unmute (React preMuteVolumeAtom, in memory only).
static PRE_MUTE: Mutex<f32> = Mutex::new(0.0);

pub fn run(s: &mut App, id: Action, tx: &mut Tx) {
    let v = controller::view();
    match id {
        Action::PlayPause => {
            crate::fx::key_toggled();
            controller::send(Cmd::TogglePlay);
        }
        Action::NextTrack => controller::send(Cmd::Next),
        Action::PrevTrack => controller::send(Cmd::Previous),
        Action::VolumeUp => controller::send(Cmd::SetVolume((v.volume + 0.1).min(1.0))),
        Action::VolumeDown => controller::send(Cmd::SetVolume((v.volume - 0.1).max(0.0))),
        Action::MuteToggle => {
            if v.volume > 0.0 {
                *PRE_MUTE.lock().unwrap() = v.volume;
                controller::send(Cmd::SetVolume(0.0));
            } else {
                let back = *PRE_MUTE.lock().unwrap();
                controller::send(Cmd::SetVolume(if back > 0.0 { back } else { 0.5 }));
            }
        }
        Action::LikeToggle => {
            // (React likes the item by its track id even when it's a video; a video's heart is
            // its video favourite, as the video player's heart is.)
            if let Some(cur) = &v.current {
                let kind = if v.video.is_some() { Fav::Video } else { Fav::Track };
                interact::toggle_fav(kind, cur.id.to_string(), cur.title.clone(), Say::Nothing);
            }
        }
        Action::ToggleShuffle => controller::send(Cmd::ToggleShuffle),
        Action::ToggleRepeat => controller::send(Cmd::CycleRepeat),
        Action::FocusSearch => {
            s.nav.search.focused = true;
            s.nav.search_open = !s.nav.search.text.trim().is_empty();
        }
        Action::RefreshData => shell::refresh_app(s),
        Action::ZoomIn => shell::zoom_step(1),
        Action::ZoomOut => shell::zoom_step(-1),
        Action::ZoomReset => shell::zoom_step(0),
        Action::ToggleExclusive => {
            if v.exclusive {
                controller::send(Cmd::SetExclusive(false));
                interact::toast("Exclusive output off — takes effect next track".into(), Kind::Info);
            } else {
                exclusive_on();
                interact::toast("Exclusive output on — takes effect next track".into(), Kind::Info);
            }
        }
        Action::ToggleBitPerfect => {
            if v.bit_perfect {
                controller::send(Cmd::SetBitPerfect(false));
                interact::toast("Bit-perfect off — takes effect next track".into(), Kind::Info);
            } else {
                if !v.exclusive {
                    exclusive_on();
                }
                controller::send(Cmd::SetBitPerfect(true));
                interact::toast("Bit-perfect on — takes effect next track".into(), Kind::Info);
            }
        }
        Action::ToggleShortcuts => {
            // The account menu closes too: left open it would sit over the dialog.
            s.nav.menu_open = false;
            s.nav.dialog = if s.nav.dialog == Some(Dialog::Shortcuts) { None } else { Some(Dialog::Shortcuts) };
            stop_editing();
        }
        Action::CloseWindow => tx.close_window(),
        Action::QuitApp => shell::quit(tx),
    }
}

/// Exclusive output on, choosing the first output device when none is chosen yet (React's
/// shortcut does the same).
fn exclusive_on() {
    controller::send(Cmd::SetExclusive(true));
    // (Off the UI thread: listing the devices may probe GStreamer when nothing is cached yet.)
    sone_core::host::async_runtime::spawn_blocking(|| {
        use sone_core::host::Manager;
        use sone_core::commands::utility;
        let h = crate::host();
        let st = h.state::<sone_core::AppState>();
        if st.exclusive_device.lock().unwrap().is_some() {
            return;
        }
        if let Ok(devices) = utility::list_audio_devices(h.state::<sone_core::AppState>()) {
            if let Some(first) = devices.first() {
                let _ = utility::set_exclusive_device(h.state::<sone_core::AppState>(), first.id.clone());
            }
        }
    });
}

// ------------------------------------------------------------------ the dialog

const RECORDER_SLOTS: usize = REGISTRY.len() + FIXED_KEY_DOCS.len();

/// UI-thread storage for the Shortcuts dialog's [`ShortcutRecorderState`] slots (one per
/// `REGISTRY` action plus read-only entries for `FIXED_KEY_DOCS`).
struct RecorderStore {
    slots: UnsafeCell<[ShortcutRecorderState; RECORDER_SLOTS]>,
    synced_gen: Cell<u64>,
}

impl RecorderStore {
    fn new() -> Self {
        Self {
            slots: UnsafeCell::new(std::array::from_fn(|i| {
                if let Some((code, _)) = i.checked_sub(REGISTRY.len()).and_then(|j| FIXED_KEY_DOCS.get(j)) {
                    let combo = Combo { code: (*code).into(), ctrl: false, shift: false, alt: false };
                    ShortcutRecorderState::new(combo_to_shortcut(&combo))
                } else {
                    ShortcutRecorderState::default()
                }
            })),
            synced_gen: Cell::new(0),
        }
    }
}

thread_local! {
    static RECORDERS: RecorderStore = RecorderStore::new();
}

/// Exclusive mutable access to recorder slot `idx`, gated by `&mut App`.
///
/// Only one `App` exists on the UI thread, and Rune never constructs overlapping `&App` /
/// `&mut App` borrows; tying the returned lifetime to `_app: &mut App` ensures no aliasing
/// references to `RECORDERS` exist while the borrow is live.
fn recorder_slot_mut(_app: &mut App, idx: usize) -> &mut ShortcutRecorderState {
    RECORDERS.with(|store| {
        // SAFETY: Single-threaded `thread_local!`; exclusive `&'a mut App` guarantees unique
        // access on the UI thread for the duration of `'a`.
        unsafe { &mut (*store.slots.get())[idx] }
    })
}

/// Syncs idle recorder slots from `b` (never clobbering `skip_idx` so a just-committed
/// recorder preserves its `Swallowing` key-release state).
fn sync_recorders_from(b: &Bindings, skip_idx: Option<usize>) {
    let generation = BINDINGS_GEN.load(Ordering::Relaxed);
    RECORDERS.with(|store| {
        // SAFETY: Called only on the UI thread outside any live `recorder_slot_mut` borrow.
        let slots = unsafe { &mut *store.slots.get() };
        for (i, (a, combo)) in REGISTRY.iter().zip(b).enumerate() {
            if skip_idx == Some(i) || slots[i].is_recording() {
                continue;
            }
            let shown = if a.fixed { Some(a.default_combo()) } else { combo.clone() };
            let target = shown.as_ref().and_then(combo_to_shortcut);
            if slots[i].shortcut() != target.as_ref() {
                slots[i] = ShortcutRecorderState::new(target);
            }
        }
        store.synced_gen.set(generation);
    });
}

fn ensure_recorders_synced(b: &Bindings) {
    let generation = BINDINGS_GEN.load(Ordering::Relaxed);
    let stale = RECORDERS.with(|store| store.synced_gen.get() != generation);
    if stale {
        sync_recorders_from(b, None);
    }
}

pub fn editing() -> Option<Action> {
    RECORDERS.with(|store| {
        // SAFETY: Called on the UI thread while no `recorder_slot_mut` borrow is active.
        let slots = unsafe { &*store.slots.get() };
        REGISTRY.iter().enumerate().find(|(i, _)| slots[*i].is_recording()).map(|(_, a)| a.id)
    })
}

pub fn stop_editing() {
    RECORDERS.with(|store| {
        // SAFETY: Called on the UI thread while no `recorder_slot_mut` borrow is active.
        let slots = unsafe { &mut *store.slots.get() };
        for slot in slots.iter_mut() {
            if slot.is_recording() {
                slot.cancel();
            }
        }
    });
    sync_recorders_from(&bindings(), None);
}

fn refusal_message(err: &ShortcutError, chord: Option<&Shortcut>) -> String {
    if matches!(err, ShortcutError::Conflict) {
        if let Some(sc) = chord {
            return format!("{} is reserved — pick another.", format(Some(&shortcut_to_combo(sc))));
        }
        return "Reserved — pick another.".into();
    }
    shortcut_error_message(err, chord)
}

/// The Keyboard Shortcuts dialog's body: every action with a [`rune_kit::ShortcutRecorder`]
/// (themed with [`theme::current_kit`]), fixed keys shown disabled, and Restore defaults.
/// Mounted by `views::dialog` for `Dialog::Shortcuts`.
pub fn dialog_body() -> El {
    let b = bindings();
    ensure_recorders_synced(&b);
    let kit = theme::current_kit();
    let snapshots: [ShortcutRecorderState; RECORDER_SLOTS] = RECORDERS.with(|store| {
        // SAFETY: `view` runs on the UI thread while no `recorder_slot_mut` borrow is active.
        unsafe { (*store.slots.get()).clone() }
    });
    let mut rows = col().key("sc-rows").role("grid").label("Keyboard shortcuts").w_full().gap(4.0).focus_group();
    for (i, a) in REGISTRY.iter().enumerate() {
        let id = a.id;
        let recorder = ShortcutRecorder::new(format!("sc-{}", a.key), &snapshots[i], move |s: &mut App| recorder_slot_mut(s, i))
            .label(a.label)
            .width(196.0)
            .allow_unmodified()
            .disabled(a.fixed)
            .error_message(refusal_message)
            .on_change(move |_: &mut App, proposed: Option<&Shortcut>, _| {
                let next = apply_recorded(bindings(), id, proposed)?;
                set_bindings(next.clone());
                sync_recorders_from(&next, Some(i));
                Ok(())
            })
            .build(&kit);
        let mut r = row()
            .key(format!("sc-row-{}", a.key))
            .role("row")
            .w_full()
            .min_h(38.0)
            .px(8.0)
            .py(3.0)
            .gap(12.0)
            .radius(6.0)
            .items_center()
            .child(text(a.label).font(t(13.0, 500.0)).color(white(0.75)).grow(1.0).min_w(0.0).truncate().a11y_hidden())
            .child(recorder);
        if a.fixed {
            r = r.opacity(0.6).help("Not rebindable");
        }
        rows = rows.child(r);
    }
    for (j, (_, label)) in FIXED_KEY_DOCS.iter().enumerate() {
        let slot_idx = REGISTRY.len() + j;
        let recorder = ShortcutRecorder::new(format!("sc-fixed-{j}"), &snapshots[slot_idx], move |s: &mut App| recorder_slot_mut(s, slot_idx))
            .label(*label)
            .width(196.0)
            .disabled(true)
            .build(&kit);
        rows = rows.child(
            row()
                .key(format!("sc-fixed-row-{j}"))
                .role("row")
                .w_full()
                .min_h(38.0)
                .px(8.0)
                .py(3.0)
                .gap(12.0)
                .radius(6.0)
                .items_center()
                .opacity(0.6)
                .help("Not rebindable")
                .child(text(*label).font(t(13.0, 500.0)).color(white(0.75)).grow(1.0).min_w(0.0).truncate().a11y_hidden())
                .child(recorder),
        );
    }
    let restore = crate::ui::pill("sc-restore", "Restore defaults", None, crate::ui::Pill::Secondary).on_press(|_: &mut App| {
        set_bindings(defaults());
        stop_editing();
    });
    let foot = row().w_full().pt(10.0).items_center().gap(12.0)
        .child(row().gap(6.0).items_center().grow(1.0).min_w(0.0)
            .child(glyph(G::Keyboard, 14.0, white(0.4)))
            .child(text("Click to record · Esc to cancel · Backspace to clear").font(t(11.0, 500.0)).color(white(0.45)).a11y_hidden()))
        .child(restore);
    col().w_full().gap(8.0).child(rows).child(el().w_full().h(1.0).fill(white(0.08))).child(foot)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn combo(code: &str, ctrl: bool, shift: bool, alt: bool) -> Combo {
        Combo { code: code.into(), ctrl, shift, alt }
    }

    #[test]
    fn defaults_match_the_react_registry() {
        let b = defaults();
        let of = |id| b[REGISTRY.iter().position(|a| a.id == id).unwrap()].clone().unwrap();
        assert_eq!(format(Some(&of(Action::ToggleShuffle))), "Alt + S");
        assert_eq!(format(Some(&of(Action::ToggleRepeat))), "Alt + R");
        assert_eq!(format(Some(&of(Action::NextTrack))), "Ctrl + →");
        assert_eq!(format(Some(&of(Action::RefreshData))), "Ctrl + Shift + R");
        assert_eq!(format(Some(&of(Action::ToggleShortcuts))), "Shift + /");
        assert_eq!(format(Some(&of(Action::ZoomIn))), "Ctrl + =");
        assert_eq!(format(None), "—");
    }

    #[test]
    fn dispatch_finds_the_bound_action() {
        let b = defaults();
        assert_eq!(action_for(&b, &combo("KeyS", false, false, true)), Some(Action::ToggleShuffle));
        assert_eq!(action_for(&b, &combo("KeyS", true, false, false)), None);
        assert_eq!(action_for(&b, &combo("Space", false, false, false)), Some(Action::PlayPause));
    }

    #[test]
    fn rebinding_takes_the_combo_from_its_holder() {
        let b = rebind(defaults(), Action::ToggleShuffle, combo("KeyM", false, false, false));
        assert_eq!(action_for(&b, &combo("KeyM", false, false, false)), Some(Action::ToggleShuffle));
        let mute = REGISTRY.iter().position(|a| a.id == Action::MuteToggle).unwrap();
        assert_eq!(b[mute], None);
    }

    #[test]
    fn reserved_combos() {
        assert!(is_reserved(&combo("KeyR", true, false, false)));
        assert!(is_reserved(&combo("KeyR", true, true, false)));
        assert!(is_reserved(&combo("Escape", false, false, false)));
        assert!(!is_reserved(&combo("KeyR", false, false, true)));
    }

    #[test]
    fn stored_maps_round_trip_and_fill_missing_ids() {
        let b = rebind(defaults(), Action::LikeToggle, combo("KeyF", false, false, false));
        assert_eq!(from_json(&to_json(&b)), b);
        // An old map without toggleShuffle, whose Alt+S another action already took.
        let mut old = to_json(&defaults());
        let o = old.as_object_mut().unwrap();
        o.remove("toggleShuffle");
        o.remove("quitApp");
        o.insert("muteToggle".into(), json!({"code": "KeyS", "mod": false, "shift": false, "alt": true}));
        let filled = from_json(&old);
        let at = |id| REGISTRY.iter().position(|a| a.id == id).unwrap();
        assert_eq!(filled[at(Action::ToggleShuffle)], None);
        assert_eq!(filled[at(Action::QuitApp)], Some(combo("KeyQ", true, false, false)));
        // An explicit null stays unbound; a fixed action keeps its key whatever was stored.
        let mut nulled = to_json(&defaults());
        nulled["playPause"] = Value::Null;
        nulled["refreshData"] = json!({"code": "KeyX", "mod": false, "shift": false, "alt": false});
        let n = from_json(&nulled);
        assert_eq!(n[at(Action::PlayPause)], None);
        assert_eq!(n[at(Action::RefreshData)], Some(combo("KeyR", true, true, false)));
    }

    #[test]
    fn logical_keys_map_to_codes() {
        assert_eq!(code_of(&Key::Text(" ".into())).as_deref(), Some("Space"));
        assert_eq!(code_of(&Key::Command('k')).as_deref(), Some("KeyK"));
        assert_eq!(code_of(&Key::Text("?".into())).as_deref(), Some("Slash"));
        assert_eq!(code_of(&Key::Right).as_deref(), Some("ArrowRight"));
        assert_eq!(code_of(&Key::Command('=')).as_deref(), Some("Equal"));
    }

    #[test]
    fn combo_and_shortcut_round_trip_for_all_registry_defaults() {
        for a in &REGISTRY {
            let c = a.default_combo();
            let sc = combo_to_shortcut(&c).unwrap_or_else(|| panic!("default {} should convert", a.key));
            assert_eq!(shortcut_to_combo(&sc), c, "round-trip failed for {}", a.key);
        }
        // Unmodified keys (Space/L/M) preserve zero modifiers.
        for code in ["Space", "KeyL", "KeyM"] {
            let c = combo(code, false, false, false);
            let sc = combo_to_shortcut(&c).unwrap();
            assert_eq!(sc.modifiers(), Mods::default());
            assert_eq!(shortcut_to_combo(&sc), c);
        }
    }

    #[test]
    fn combo_and_shortcut_round_trip_for_punctuation_navigation_and_function_keys() {
        let cases = [
            combo("Escape", false, false, false),
            combo("Enter", true, false, false),
            combo("Tab", false, true, false),
            combo("Backspace", true, false, true),
            combo("Delete", true, true, false),
            combo("Insert", false, false, true),
            combo("Home", true, false, false),
            combo("End", true, false, false),
            combo("PageUp", false, true, true),
            combo("PageDown", true, true, true),
            combo("PrintScreen", false, false, false),
            combo("F1", false, false, false),
            combo("F12", true, false, false),
            combo("F24", true, true, true),
            combo("BracketLeft", true, false, false),
            combo("BracketRight", false, false, true),
            combo("Backslash", true, true, false),
            combo("Backquote", false, true, false),
            combo("Semicolon", true, false, false),
            combo("Quote", false, false, true),
            combo("Comma", true, false, false),
            combo("Period", true, false, false),
        ];
        for c in cases {
            let sc = combo_to_shortcut(&c).unwrap_or_else(|| panic!("should convert {c:?}"));
            assert_eq!(shortcut_to_combo(&sc), c);
        }
        // Super/logo normalizes into `Combo.ctrl` (`mod` in sone.shortcuts.v2).
        let super_k: Shortcut = "super+k".parse().unwrap();
        assert_eq!(shortcut_to_combo(&super_k), combo("KeyK", true, false, false));
        // Modifier-only or unsupported codes return None cleanly.
        assert_eq!(combo_to_shortcut(&combo("ControlLeft", false, false, false)), None);
        assert_eq!(combo_to_shortcut(&combo("Numpad0", true, false, false)), None);
        assert_eq!(combo_to_shortcut(&combo("", false, false, false)), None);
    }

    #[test]
    fn recorded_proposals_reject_reserved_allow_unmodified_and_support_clear() {
        let base = defaults();
        // Reserved chords are rejected with ShortcutError::Conflict.
        for reserved_accel in ["ctrl+r", "ctrl+shift+r", "escape"] {
            let sc: Shortcut = reserved_accel.parse().unwrap();
            assert_eq!(apply_recorded(base.clone(), Action::LikeToggle, Some(&sc)), Err(ShortcutError::Conflict));
            assert!(refusal_message(&ShortcutError::Conflict, Some(&sc)).contains("reserved"));
        }
        // Unmodified keys are accepted and steal cleanly from previous holder.
        let space: Shortcut = "space".parse().unwrap();
        let next = apply_recorded(base.clone(), Action::LikeToggle, Some(&space)).unwrap();
        assert_eq!(action_for(&next, &combo("Space", false, false, false)), Some(Action::LikeToggle));
        let play = REGISTRY.iter().position(|a| a.id == Action::PlayPause).unwrap();
        assert_eq!(next[play], None);
        // Backspace clears a binding to None and persists as JSON null.
        let cleared = apply_recorded(base, Action::MuteToggle, None).unwrap();
        let mute = REGISTRY.iter().position(|a| a.id == Action::MuteToggle).unwrap();
        assert_eq!(cleared[mute], None);
        let json = to_json(&cleared);
        assert_eq!(json["muteToggle"], Value::Null);
        assert_eq!(from_json(&json)[mute], None);
    }

    #[test]
    fn shortcut_recorder_widget_handles_unmodified_escape_backspace_and_reserved_rejection() {
        use rune::{Cx, Env, PhysicalInput, Runtime};

        struct Harness {
            recorder: ShortcutRecorderState,
            bindings: Bindings,
        }
        fn view(h: &Harness, _: &mut Cx<Harness>) -> El {
            let kit = theme::current_kit();
            let rec = ShortcutRecorder::new("sc-like", &h.recorder, |h: &mut Harness| &mut h.recorder)
                .label("Like / Unlike current track")
                .width(196.0)
                .allow_unmodified()
                .error_message(refusal_message)
                .on_change(|h: &mut Harness, proposed: Option<&Shortcut>, _| {
                    h.bindings = apply_recorded(h.bindings.clone(), Action::LikeToggle, proposed)?;
                    Ok(())
                })
                .build(&kit);
            col().size(300.0, 120.0).child(rec)
        }
        let like_idx = REGISTRY.iter().position(|a| a.id == Action::LikeToggle).unwrap();
        let init = defaults();
        let init_sc = init[like_idx].as_ref().and_then(combo_to_shortcut);
        let mut rt = Runtime::new(
            Harness { recorder: ShortcutRecorderState::new(init_sc), bindings: init },
            view,
            (300.0, 120.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let click_rec = |rt: &mut Runtime<Harness>| {
            let (x, y) = rt.find("sc-like").expect("recorder element");
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.016);
        };
        let press = |rt: &mut Runtime<Harness>, key: PhysicalKeyCode, mods: Mods| {
            rt.physical_input(PhysicalInput::Key { key, mods, pressed: true, repeat: false, text: None, consumed_mods: Default::default() });
            rt.frame(0.016);
            rt.physical_input(PhysicalInput::Key { key, mods, pressed: false, repeat: false, text: None, consumed_mods: Default::default() });
            rt.frame(0.016);
        };

        // Click -> record unmodified Space -> succeeds and converts to Combo("Space").
        click_rec(&mut rt);
        assert!(rt.state.recorder.is_recording());
        press(&mut rt, PhysicalKeyCode::Space, Mods::default());
        assert!(!rt.state.recorder.is_recording());
        assert_eq!(rt.state.bindings[like_idx], Some(combo("Space", false, false, false)));

        // Click -> attempt reserved Ctrl+R -> rejected, stays recording, old binding kept.
        click_rec(&mut rt);
        press(&mut rt, PhysicalKeyCode::KeyR, Mods { ctrl: true, ..Mods::default() });
        assert!(rt.state.recorder.is_recording());
        assert_eq!(rt.state.recorder.error(), Some(&ShortcutError::Conflict));
        assert_eq!(rt.state.bindings[like_idx], Some(combo("Space", false, false, false)));

        // Escape cancels recording and keeps Space.
        press(&mut rt, PhysicalKeyCode::Escape, Mods::default());
        assert!(!rt.state.recorder.is_recording());
        assert_eq!(rt.state.recorder.error(), None);
        assert_eq!(rt.state.bindings[like_idx], Some(combo("Space", false, false, false)));

        // Click -> Backspace clears binding to None.
        click_rec(&mut rt);
        press(&mut rt, PhysicalKeyCode::Backspace, Mods::default());
        assert!(!rt.state.recorder.is_recording());
        assert_eq!(rt.state.bindings[like_idx], None);

        // Click -> record unmodified KeyL -> restores KeyL.
        click_rec(&mut rt);
        press(&mut rt, PhysicalKeyCode::KeyL, Mods::default());
        assert_eq!(rt.state.bindings[like_idx], Some(combo("KeyL", false, false, false)));
    }
}
