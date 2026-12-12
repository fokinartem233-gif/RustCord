//! Keys read system-wide (also while RustCord isn't the focused window):
//! Push-to-Talk's shortcut, and the Toggle Mute / Toggle Deafen keybinds.
//! One small thread looks at the keys without grabbing them (every app still
//! gets key presses, as with Discord's keybinds). Windows uses
//! GetAsyncKeyState; Linux uses XQueryKeymap in X11 (Wayland doesn't expose
//! global key state). While Push to Talk is on it looks every 8 ms and tells
//! the voice engine whether to send; with only a toggle keybind set, every 20
//! ms. With neither, Windows parks the thread; Linux keeps its key snapshot
//! current so a new shortcut can be recorded.

use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The Push-to-Talk key (stored as a Windows-style virtual-key code); 0 = voice activity.
static PTT_KEY: AtomicU32 = AtomicU32::new(0);
/// On Linux/X11, the watcher refreshes this snapshot from XQueryKeymap. It
/// deliberately reads rather than grabs keys, so other apps still receive them.
#[cfg(target_os = "linux")]
static LINUX_KEYS: [AtomicU8; 256] = [const { AtomicU8::new(0) }; 256];
/// The key thread, once started (`None` if it couldn't start).
static WATCHER: OnceLock<Option<std::thread::Thread>> = OnceLock::new();

/// Custom Keybinds' toggles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle {
    Mute,
    Deafen,
}

impl Toggle {
    fn bit(self) -> u8 {
        match self {
            Toggle::Mute => 1,
            Toggle::Deafen => 2,
        }
    }
}

/// The toggle keybinds, Mute then Deafen: the virtual key with the modifier
/// bits (`overlay::MOD_*`) shifted above it; 0 = not set.
static TOGGLE_KEYS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
/// Toggle keybinds pressed since RustCord's frame last looked ([`Toggle::bit`]s).
static PRESSED: AtomicU8 = AtomicU8::new(0);
/// RustCord's window, woken when a toggle keybind is pressed.
static CTX: OnceLock<eframe::egui::Context> = OnceLock::new();

/// Lets a toggle keybind wake RustCord's window (called once at start).
pub fn install(ctx: &eframe::egui::Context) {
    let _ = CTX.set(ctx.clone());
    // Linux needs a snapshot even while the user is recording a shortcut and
    // no bind is active yet. Keep the lightweight X11 key-state poller alive.
    #[cfg(target_os = "linux")]
    wake_watcher();
}

/// The toggle keybinds pressed since the last call: (mute, deafen).
pub fn take_toggles() -> (bool, bool) {
    let bits = PRESSED.swap(0, Ordering::AcqRel);
    (bits & Toggle::Mute.bit() != 0, bits & Toggle::Deafen.bit() != 0)
}

/// System → Custom Keybinds: the Toggle Mute and Toggle Deafen shortcuts, as
/// (virtual key, `overlay::MOD_*` modifier bits); `None` for one not set.
/// Cheap when nothing changed (it's called with every settings change).
#[cfg(any(windows, target_os = "linux"))]
pub fn set_toggle_keys(mute: Option<(u32, u32)>, deafen: Option<(u32, u32)>) {
    let pack = |combo: Option<(u32, u32)>| combo.map_or(0, |(key, mods)| (key & 0xffff) | mods << 16);
    let mut changed = false;
    for (slot, combo) in TOGGLE_KEYS.iter().zip([mute, deafen]) {
        changed |= slot.swap(pack(combo), Ordering::AcqRel) != pack(combo);
    }
    if changed && (mute.is_some() || deafen.is_some()) {
        wake_watcher();
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn set_toggle_keys(_: Option<(u32, u32)>, _: Option<(u32, u32)>) {}

/// The toggle keybinds as (which, (key, modifiers)) while set.
fn toggle_keys() -> [(Toggle, Option<(u32, u32)>); 2] {
    let unpack = |slot: &AtomicU32| {
        let v = slot.load(Ordering::Acquire);
        (v != 0).then_some((v & 0xffff, v >> 16))
    };
    [(Toggle::Mute, unpack(&TOGGLE_KEYS[0])), (Toggle::Deafen, unpack(&TOGGLE_KEYS[1]))]
}

/// The modifiers held right now, as `overlay::MOD_*` bits (Alt, Ctrl, Shift).
#[cfg(any(windows, target_os = "linux"))]
fn held_modifiers() -> u32 {
    use crate::overlay::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};
    [(0x12, MOD_ALT), (0x11, MOD_CONTROL), (0x10, MOD_SHIFT)].into_iter().filter(|(vk, _)| pressed(*vk)).fold(0, |m, (_, bit)| m | bit)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn held_modifiers() -> u32 {
    0
}

/// How long you keep sending after letting go (Discord's default release delay).
const RELEASE_MS: u64 = 20;
/// How often the keys are looked at: with Push to Talk on, and with only a
/// toggle keybind set (a key press lasts far longer).
const PTT_POLL: Duration = Duration::from_millis(8);
const TOGGLE_POLL: Duration = Duration::from_millis(20);

#[cfg(windows)]
pub fn pressed(vk: u32) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    vk != 0 && unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0
}

#[cfg(target_os = "linux")]
pub fn pressed(vk: u32) -> bool {
    LINUX_KEYS.get(vk as usize).is_some_and(|down| down.load(Ordering::Acquire) != 0)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn pressed(_: u32) -> bool {
    false
}

/// A key or extra mouse button that is down right now (for recording a
/// shortcut). The left and right mouse buttons don't count: they're how you
/// click the button that records.
pub fn any_pressed() -> Option<u32> {
    // 4 middle button, 5/6 side buttons, 8.. keyboard. The generic Shift /
    // Ctrl / Alt codes (0x10–0x12) are skipped for their left/right ones.
    (4..=254u32).filter(|vk| !matches!(vk, 7 | 0x10..=0x12)).find(|vk| pressed(*vk))
}

/// The middle mouse button's code.
pub const MIDDLE_BUTTON: u32 = 4;

/// Whether `vk` is the Push-to-Talk key right now.
pub fn is_push_to_talk(vk: u32) -> bool {
    vk != 0 && PTT_KEY.load(Ordering::Acquire) == vk
}

/// What to call a key in the settings.
pub fn name(vk: u32) -> String {
    match vk {
        0 => crate::i18n::tr("None").into(),
        MIDDLE_BUTTON => crate::i18n::tr("Middle Mouse").into(),
        5 => crate::i18n::tr("Mouse 4").into(),
        6 => crate::i18n::tr("Mouse 5").into(),
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0d => "Enter".into(),
        0x13 => "Pause".into(),
        0x14 => "Caps Lock".into(),
        0x1b => "Esc".into(),
        0x20 => crate::i18n::tr("Space").into(),
        0x21 => "Page Up".into(),
        0x22 => "Page Down".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x2d => "Insert".into(),
        0x2e => "Delete".into(),
        0x30..=0x39 | 0x41..=0x5a => char::from_u32(vk).map(String::from).unwrap_or_default(),
        0x60..=0x69 => crate::i18n::trf("Numpad {n}", &[("n", &(vk - 0x60))]),
        0x6a => "Numpad *".into(),
        0x6b => "Numpad +".into(),
        0x6d => "Numpad -".into(),
        0x6e => "Numpad .".into(),
        0x6f => "Numpad /".into(),
        0x70..=0x87 => format!("F{}", vk - 0x6f),
        0x90 => "Num Lock".into(),
        0x91 => "Scroll Lock".into(),
        0xa0 => "Left Shift".into(),
        0xa1 => "Right Shift".into(),
        0xa2 => "Left Ctrl".into(),
        0xa3 => "Right Ctrl".into(),
        0xa4 => "Left Alt".into(),
        0xa5 => "Right Alt".into(),
        0xba => ";".into(),
        0xbb => "=".into(),
        0xbc => ",".into(),
        0xbd => "-".into(),
        0xbe => ".".into(),
        0xbf => "/".into(),
        0xc0 => "`".into(),
        0xdb => "[".into(),
        0xdc => "\\".into(),
        0xdd => "]".into(),
        0xde => "'".into(),
        other => crate::i18n::trf("Key {code}", &[("code", &format_args!("{other:#04x}"))]),
    }
}

/// Voice & Video → Input Mode: `Some(key)` sends your microphone only while
/// that key is held; `None` goes back to voice activity.
pub fn set_push_to_talk(key: Option<u32>) {
    let key = key.filter(|k| *k != 0);
    let before = PTT_KEY.swap(key.unwrap_or(0), Ordering::AcqRel);
    if key.is_none() {
        voice::set_push_to_talk(None);
        return;
    }
    // (Called again with the same key, e.g. while a volume slider moves: a
    // held key must stay held, and the thread is already looking.)
    if before == 0 {
        voice::set_push_to_talk(Some(false));
        wake_watcher();
    }
}

/// Starts the key thread the first time; wakes it if it is parked.
fn wake_watcher() {
    let watcher = WATCHER.get_or_init(|| match std::thread::Builder::new().name("rustcord-keys".into()).spawn(watch) {
        Ok(handle) => Some(handle.thread().clone()),
        Err(e) => {
            log::warn!("keys: couldn't start: {e}");
            None
        }
    });
    if let Some(thread) = watcher {
        thread.unpark();
    }
}

/// Translate the active X11 keyboard map into the virtual-key values used by
/// the settings and persisted voice preferences. The mapping is built once;
/// the key-state snapshot itself is refreshed by the watcher.
#[cfg(target_os = "linux")]
fn linux_key_map<C: x11rb::connection::Connection>(conn: &C) -> Result<Vec<(u8, u32)>, String> {
    use x11rb::protocol::xproto::ConnectionExt;
    let setup = conn.setup();
    let count = setup.max_keycode.saturating_sub(setup.min_keycode).saturating_add(1);
    let reply = conn
        .get_keyboard_mapping(setup.min_keycode, count)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    let per_key = usize::from(reply.keysyms_per_keycode);
    Ok(reply
        .keysyms
        .chunks(per_key.max(1))
        .enumerate()
        .filter_map(|(i, syms)| {
            let keycode = setup.min_keycode.saturating_add(i as u8);
            syms.iter().find_map(|sym| keysym_to_vk(*sym)).map(|vk| (keycode, vk))
        })
        .collect())
}

#[cfg(target_os = "linux")]
fn keysym_to_vk(sym: u32) -> Option<u32> {
    Some(match sym {
        0x08 => 0x08, // Backspace
        0x09 => 0x09, // Tab
        0x0d => 0x0d, // Enter
        0x13 => 0x13, // Pause
        0x14 => 0x14, // Caps Lock
        0x1b => 0x1b, // Escape
        0x20 => 0x20, // Space
        0x30..=0x39 => sym,
        0x41..=0x5a => sym,
        0x61..=0x7a => sym - 0x20,
        0x3b => 0xba, // ;
        0x3d => 0xbb, // =
        0x2c => 0xbc, // ,
        0x2d => 0xbd, // -
        0x2e => 0xbe, // .
        0x2f => 0xbf, // /
        0x60 => 0xc0, // `
        0x5b => 0xdb, // [
        0x5c => 0xdc, // \\
        0x5d => 0xdd, // ]
        0x27 => 0xde, // '
        0xff08 => 0x08,
        0xff09 => 0x09,
        0xff0d => 0x0d,
        0xff13 => 0x13,
        0xff14 => 0x14,
        0xff1b => 0x1b,
        0xff50 => 0x24,
        0xff51 => 0x25,
        0xff52 => 0x26,
        0xff53 => 0x27,
        0xff54 => 0x28,
        0xff55 => 0x21,
        0xff56 => 0x22,
        0xff57 => 0x23,
        0xff63 => 0x2d,
        0xffff => 0x2e,
        0xffbe..=0xffc9 => 0x70 + (sym - 0xffbe),
        0xffb0..=0xffb9 => 0x60 + (sym - 0xffb0),
        0xffaa => 0x6a,
        0xffab => 0x6b,
        0xffad => 0x6d,
        0xffae => 0x6e,
        0xffaf => 0x6f,
        0xffe1 | 0xffe2 => 0x10,
        0xffe3 | 0xffe4 => 0x11,
        0xffe9 | 0xffea => 0x12,
        _ => return None,
    })
}

/// Refresh key state without grabbing it: key presses continue to reach the
/// focused application, while this process can react when hidden in the tray.
#[cfg(target_os = "linux")]
fn refresh_linux_keys<C: x11rb::connection::Connection>(conn: &C, map: &[(u8, u32)]) -> Result<(), String> {
    use x11rb::protocol::xproto::ConnectionExt;
    let state = conn.query_keymap().map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
    for key in &LINUX_KEYS {
        key.store(0, Ordering::Release);
    }
    for &(keycode, vk) in map {
        let i = usize::from(keycode);
        if state.keys.get(i / 8).is_some_and(|byte| *byte & (1u8 << (i % 8)) != 0) {
            if let Some(key) = LINUX_KEYS.get(vk as usize) {
                key.store(1, Ordering::Release);
            }
        }
    }
    Ok(())
}

/// The key thread: Push to Talk's key held or not, and toggle keybinds
/// pressed. A toggle counts once per press, when its key goes down while
/// exactly its modifiers are held (holding it doesn't repeat).
fn watch() {
    #[cfg(target_os = "linux")]
    let x11 = x11rb::connect(None)
        .map_err(|e| format!("couldn't connect to X11: {e}"))
        .and_then(|(conn, _)| linux_key_map(&conn).map(|map| (conn, map)));
    #[cfg(target_os = "linux")]
    if let Err(e) = &x11 {
        log::warn!("global keybinds: {e}; they need an X11 session");
    }
    let mut released_at: Option<Instant> = None;
    let mut sending = false;
    // Toggle keys that were down at the last look ([`Toggle::bit`]s).
    let mut down = 0u8;
    loop {
        #[cfg(target_os = "linux")]
        if let Ok((conn, map)) = &x11 {
            if let Err(e) = refresh_linux_keys(conn, map) {
                log::debug!("global keybind poll failed: {e}");
            }
        }
        let ptt = PTT_KEY.load(Ordering::Acquire);
        let toggles = toggle_keys();
        if ptt == 0 && toggles.iter().all(|(_, combo)| combo.is_none()) {
            (sending, released_at, down) = (false, None, 0);
            // Linux also polls while no bind is configured: the settings UI
            // uses the same key snapshot to record the first shortcut.
            #[cfg(target_os = "linux")]
            {
                std::thread::sleep(TOGGLE_POLL);
                continue;
            }
            #[cfg(not(target_os = "linux"))]
            {
                // Unparked by set_push_to_talk / set_toggle_keys.
                std::thread::park();
                continue;
            }
        }
        if ptt == 0 {
            sending = false;
        } else {
            let want = if pressed(ptt) {
                released_at = None;
                true
            } else {
                let since = *released_at.get_or_insert_with(Instant::now);
                sending && since.elapsed() < Duration::from_millis(RELEASE_MS)
            };
            if want != sending {
                sending = want;
                // (Checked again: the mode may have changed while RustCord looked.)
                if PTT_KEY.load(Ordering::Acquire) != 0 {
                    voice::set_push_to_talk(Some(sending));
                }
            }
        }
        let hit = toggle_hits(toggles, &mut down, pressed, held_modifiers);
        if hit != 0 {
            PRESSED.fetch_or(hit, Ordering::AcqRel);
            if let Some(ctx) = CTX.get() {
                ctx.request_repaint();
            }
        }
        std::thread::sleep(if ptt != 0 { PTT_POLL } else { TOGGLE_POLL });
    }
}

/// One look at the toggle keybinds: the ones ([`Toggle::bit`]s) whose key
/// went down since the last look while exactly their modifiers are held.
/// `down` keeps which of their keys are down between looks.
fn toggle_hits(toggles: [(Toggle, Option<(u32, u32)>); 2], down: &mut u8, key_down: impl Fn(u32) -> bool, modifiers: impl Fn() -> u32) -> u8 {
    let mut hit = 0;
    for (which, combo) in toggles {
        match combo {
            Some((key, mods)) if key_down(key) => {
                if *down & which.bit() == 0 && modifiers() == mods {
                    hit |= which.bit();
                }
                *down |= which.bit();
            }
            _ => *down &= !which.bit(),
        }
    }
    hit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_keysyms_use_the_same_codes_as_saved_shortcuts() {
        assert_eq!(keysym_to_vk(u32::from(b'a')), Some(0x41));
        assert_eq!(keysym_to_vk(0xffbe), Some(0x70)); // F1
        assert_eq!(keysym_to_vk(0xff53), Some(0x27)); // Right arrow
        assert_eq!(keysym_to_vk(0xffe1), Some(0x10)); // Shift
        assert_eq!(keysym_to_vk(0xffe9), Some(0x12)); // Alt
    }

    #[test]
    fn unmodified_page_keys_can_toggle_voice_state() {
        let keys = [(Toggle::Mute, Some((0x21, 0))), (Toggle::Deafen, Some((0x22, 0)))];
        let mut down = 0;
        assert_eq!(toggle_hits(keys, &mut down, |vk| vk == 0x21, || 0), Toggle::Mute.bit());
        assert_eq!(toggle_hits(keys, &mut down, |vk| vk == 0x21, || 0), 0);
        assert_eq!(toggle_hits(keys, &mut down, |_| false, || 0), 0);
        assert_eq!(toggle_hits(keys, &mut down, |vk| vk == 0x22, || 0), Toggle::Deafen.bit());
    }

    #[test]
    fn a_toggle_counts_once_per_press_and_only_with_its_modifiers() {
        // Toggle Mute on Shift+M (0x4d), Toggle Deafen not set.
        let keys = [(Toggle::Mute, Some((0x4d, 4))), (Toggle::Deafen, None)];
        let mut down = 0;
        let look = |down: &mut u8, m: bool, mods: u32| toggle_hits(keys, down, |vk| m && vk == 0x4d, || mods);
        assert_eq!(look(&mut down, true, 4), Toggle::Mute.bit());
        // Held down: no repeat.
        assert_eq!(look(&mut down, true, 4), 0);
        assert_eq!(look(&mut down, false, 4), 0);
        // M alone, or with Ctrl too, is just typing.
        assert_eq!(look(&mut down, true, 0), 0);
        assert_eq!(look(&mut down, false, 0), 0);
        assert_eq!(look(&mut down, true, 4 | 2), 0);
        // Shift pressed after M went down doesn't count either.
        assert_eq!(look(&mut down, true, 4), 0);
        assert_eq!(look(&mut down, false, 0), 0);
        assert_eq!(look(&mut down, true, 4), Toggle::Mute.bit());
    }
}
