// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! OpenHarmony backend for the global-shortcut plugin.
//!
//! OHOS has no `global-hotkey` crate. This backend registers hotkeys through
//! `ohos-multi-modal-input-binding`'s native monitor API
//! (`OH_Input_AddHotkeyMonitor`, `@since 14`) directly from Rust. The
//! openharmony-ability `plugin-global-shortcut` facade this crate used to call
//! was removed upstream; its migration note directs Rust callers to this
//! binding, so no ArkTS bridge round-trip is needed anymore.
//!
//! This module holds:
//! - drop-in replacements for the `global_hotkey` types re-exported by the
//!   crate root on desktop (`Shortcut`, `Modifiers`, `Code`, `ShortcutEvent`,
//!   `ShortcutState`)
//! - the native monitor wrapper and the shortcut-event dispatcher
//! - the plugin setup (`ohos_setup`) invoked by `Builder::build`

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use ohos_multi_modal_input_binding::sys::{self, Input_Hotkey};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime};

use crate::{GlobalShortcut, HandlerFn, HotKeyId, RegisteredShortcut};

// ─── Shortcut types (drop-in for the global_hotkey re-exports) ──────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ShortcutState {
    Pressed,
    Released,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShortcutEvent {
    pub id: u32,
    pub state: ShortcutState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Modifiers {
    CONTROL,
    ALT,
    SHIFT,
    SUPER,
}

impl Modifiers {
    /// OHOS `Input_KeyCode` for the left-hand key of this modifier.
    fn key_code(&self) -> i32 {
        match self {
            Modifiers::CONTROL => 2072, // KEYCODE_CTRL_LEFT
            Modifiers::ALT => 2045,     // KEYCODE_ALT_LEFT
            Modifiers::SHIFT => 2047,   // KEYCODE_SHIFT_LEFT
            Modifiers::SUPER => 2076,   // KEYCODE_META_LEFT
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            // Note: "cmd"/"command" maps to CONTROL on OHOS (no macOS ⌘ key).
            // On desktop these map to SUPER.
            "ctrl" | "control" | "commandorcontrol" | "cmdorctrl"
                | "commandorctrl" | "cmdorcontrol" | "command" | "cmd" => {
                Some(Modifiers::CONTROL)
            }
            "alt" | "option" => Some(Modifiers::ALT),
            "shift" => Some(Modifiers::SHIFT),
            "super" | "meta" | "win" | "windows" => Some(Modifiers::SUPER),
            _ => None,
        }
    }
}

/// A single non-modifier key: the canonical OHOS key name plus its
/// `Input_KeyCode`. Parsing validates the name against [`key_code_for_name`],
/// so an unknown key fails the shortcut string like desktop `global-hotkey`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Code {
    name: String,
    key_code: i32,
}

impl Code {
    pub fn to_ohos_name(&self) -> &str {
        &self.name
    }

    fn key_code(&self) -> i32 {
        self.key_code
    }

    pub fn from_name(name: &str) -> Option<Self> {
        if name.is_empty() {
            return None;
        }
        // Normalize desktop `global-hotkey` Code variant names so that
        // shortcuts authored as "Ctrl+KeyA" / "Ctrl+Digit1" / "Ctrl+a"
        // (valid on desktop) resolve to the OHOS-accepted "A" / "1" / "A".
        let normalized = normalize_key_name(name);
        let key_code = key_code_for_name(&normalized)?;
        Some(Code {
            name: normalized,
            key_code,
        })
    }
}

/// Maps a canonical key name to its OHOS `Input_KeyCode`.
///
/// Mirrors the ArkTS `KEY_MAP` the removed bridge plugin used, so shortcut
/// strings keep resolving to the same physical keys.
fn key_code_for_name(name: &str) -> Option<i32> {
    let code = match name {
        // Letters: KEYCODE_A (2017) through KEYCODE_Z (2042)
        "A" => 2017,
        "B" => 2018,
        "C" => 2019,
        "D" => 2020,
        "E" => 2021,
        "F" => 2022,
        "G" => 2023,
        "H" => 2024,
        "I" => 2025,
        "J" => 2026,
        "K" => 2027,
        "L" => 2028,
        "M" => 2029,
        "N" => 2030,
        "O" => 2031,
        "P" => 2032,
        "Q" => 2033,
        "R" => 2034,
        "S" => 2035,
        "T" => 2036,
        "U" => 2037,
        "V" => 2038,
        "W" => 2039,
        "X" => 2040,
        "Y" => 2041,
        "Z" => 2042,
        // Digits: KEYCODE_0 (2000) through KEYCODE_9 (2009)
        "0" => 2000,
        "1" => 2001,
        "2" => 2002,
        "3" => 2003,
        "4" => 2004,
        "5" => 2005,
        "6" => 2006,
        "7" => 2007,
        "8" => 2008,
        "9" => 2009,
        // Function keys F1-F24
        "F1" => 2090,
        "F2" => 2091,
        "F3" => 2092,
        "F4" => 2093,
        "F5" => 2094,
        "F6" => 2095,
        "F7" => 2096,
        "F8" => 2097,
        "F9" => 2098,
        "F10" => 2099,
        "F11" => 2100,
        "F12" => 2101,
        "F13" => 2816,
        "F14" => 2817,
        "F15" => 2818,
        "F16" => 2819,
        "F17" => 2820,
        "F18" => 2821,
        "F19" => 2822,
        "F20" => 2823,
        "F21" => 2824,
        "F22" => 2825,
        "F23" => 2826,
        "F24" => 2827,
        // Special keys
        // NOTE: "Home" maps to 1 (KEYCODE_HOME) — the system Home button, not
        // the keyboard Home key (OHOS has no independent keyboard Home code).
        // Inherited from the removed ArkTS backend for compatibility.
        "Space" => 2050,      // KEYCODE_SPACE
        "Enter" => 2054,      // KEYCODE_ENTER
        "Escape" => 2070,     // KEYCODE_ESCAPE
        "Tab" => 2049,        // KEYCODE_TAB
        "Backspace" => 2055,  // KEYCODE_DEL
        "Delete" => 2071,     // KEYCODE_FORWARD_DEL
        "Insert" => 2083,     // KEYCODE_INSERT
        "Home" => 1,          // KEYCODE_HOME — system Home button
        "End" => 2082,        // KEYCODE_MOVE_END
        "PageUp" => 2068,     // KEYCODE_PAGE_UP
        "PageDown" => 2069,   // KEYCODE_PAGE_DOWN
        "ArrowUp" => 2012,    // KEYCODE_DPAD_UP
        "ArrowDown" => 2013,  // KEYCODE_DPAD_DOWN
        "ArrowLeft" => 2014,  // KEYCODE_DPAD_LEFT
        "ArrowRight" => 2015, // KEYCODE_DPAD_RIGHT
        _ => return None,
    };
    Some(code)
}

/// Normalize a desktop `global-hotkey` key name to the OHOS-accepted form.
///
/// Desktop accepts `KeyA`, `Digit1`, `a`, `A` interchangeably; OHOS only
/// matches the canonical `A`, `1`, `F5`, `Space`, ... form. This strips
/// the `Key`/`Digit` prefixes and uppercases single letters so a shortcut
/// authored on desktop keeps working on OHOS.
fn normalize_key_name(name: &str) -> String {
    if let Some(rest) = name.strip_prefix("Key") {
        // KeyA -> A
        rest.to_string()
    } else if let Some(rest) = name.strip_prefix("Digit") {
        // Digit1 -> 1
        rest.to_string()
    } else if name.len() == 1 {
        // a -> A (single char keys are case-insensitive on desktop)
        name.to_uppercase()
    } else {
        // F1, Space, Enter, ... already canonical
        name.to_string()
    }
}

/// OHOS-compatible Shortcut type.
/// Parses the same string format as global-hotkey: "CmdOrCtrl+Shift+A"
#[derive(Debug, Clone)]
pub struct Shortcut {
    id: u32,
    modifiers: Vec<Modifiers>,
    code: Code,
    original: String,
}

impl Shortcut {
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn modifiers(&self) -> &[Modifiers] {
        &self.modifiers
    }

    pub fn code(&self) -> &Code {
        &self.code
    }

    pub fn into_string(&self) -> String {
        self.original.clone()
    }

    /// Converts this shortcut into the native monitor description.
    fn to_spec(&self) -> HotkeySpec {
        HotkeySpec::new(
            self.modifiers.iter().map(|m| m.key_code()).collect(),
            self.code.key_code(),
        )
    }
}

impl std::str::FromStr for Shortcut {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let parts: Vec<&str> = s.split('+').map(|p| p.trim()).collect();
        if parts.is_empty() {
            return Err("Empty shortcut string".to_string());
        }

        let key_name = parts
            .last()
            .ok_or_else(|| "Empty shortcut string".to_string())?;
        let code = Code::from_name(key_name).ok_or_else(|| format!("Unknown key: {}", key_name))?;

        // All tokens except the last must be valid modifiers
        let mut modifiers = Vec::new();
        for &part in &parts[..parts.len() - 1] {
            let lower = part.to_lowercase();
            let m = Modifiers::from_name(&lower)
                .ok_or_else(|| format!("Invalid modifier: {}", part))?;
            // Deduplicate modifiers
            if !modifiers.contains(&m) {
                modifiers.push(m);
            }
        }

        // OHOS hotkey constraint: 1-2 modifier keys required.
        // Rejecting at parse time ensures register() returns Err before the
        // shortcut enters the HashMap, so isRegistered returns false.
        if modifiers.is_empty() {
            return Err("At least 1 modifier key is required".to_string());
        }
        if modifiers.len() > 2 {
            return Err(format!(
                "OHOS supports at most 2 modifier keys, got {}",
                modifiers.len()
            ));
        }

        // Deterministic ID based on shortcut content (matches global-hotkey behavior)
        let normalized = s.to_lowercase();
        // Deterministic hash-based ID (djb2 variant). Collision risk is negligible
        // for typical shortcut strings (e.g. "ctrl+shift+t") but theoretically possible
        // for carefully crafted inputs.
        let id = normalized
            .bytes()
            .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));

        Ok(Shortcut {
            id,
            modifiers,
            code,
            original: s.to_string(),
        })
    }
}

impl From<&Shortcut> for String {
    fn from(s: &Shortcut) -> String {
        s.original.clone()
    }
}

/// Error type for shortcut parsing (matches global-hotkey's HotKeyParseError).
#[derive(Debug)]
pub struct HotKeyParseError(pub String);

impl std::fmt::Display for HotKeyParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Failed to parse hotkey: {}", self.0)
    }
}

impl std::error::Error for HotKeyParseError {}

// ─── Native monitor layer ───────────────────────────────────────────────────

/// Native hotkey description: modifier key codes plus the final key.
///
/// Kept local to the OHOS backend on purpose. `ohos-multi-modal-input-binding`
/// 0.1.x reads a triggered hotkey back with `OH_Input_GetPreKeys`, but the NDK
/// implementation rejects a NULL `*preKeys` out-parameter with
/// `INPUT_PARAMETER_ERROR` (401) and requires the caller to point it at a
/// preallocated buffer. The binding passes NULL, so its trampoline swallows
/// every event. This layer registers the monitor and parses the triggered
/// combination itself so delivery works.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct HotkeySpec {
    pub(crate) pre_keys: Vec<i32>,
    pub(crate) final_key: i32,
}

impl HotkeySpec {
    fn new(mut pre_keys: Vec<i32>, final_key: i32) -> Self {
        pre_keys.sort_unstable();
        pre_keys.dedup();
        Self {
            pre_keys,
            final_key,
        }
    }
}

type HotkeyCallback = Arc<dyn Fn(&HotkeySpec) + Send + Sync + 'static>;

/// Owned native hotkey object. Kept alive while its monitor is registered.
struct OwnedHotkey(NonNull<Input_Hotkey>);

// SAFETY: the native object is only touched while `HOTKEY_HUB` is locked.
unsafe impl Send for OwnedHotkey {}

impl OwnedHotkey {
    fn from_spec(spec: &HotkeySpec) -> std::result::Result<Self, String> {
        let len =
            i32::try_from(spec.pre_keys.len()).map_err(|_| "too many pre keys".to_string())?;
        let raw = NonNull::new(unsafe { sys::OH_Input_CreateHotkey() })
            .ok_or_else(|| "OH_Input_CreateHotkey returned null".to_string())?;
        let mut pre_keys = spec.pre_keys.clone();
        let ret = unsafe {
            sys::OH_Input_SetPreKeys(raw.as_ptr(), pre_keys.as_mut_ptr(), len);
            sys::OH_Input_SetFinalKey(raw.as_ptr(), spec.final_key);
            sys::OH_Input_SetRepeat(raw.as_ptr(), false);
            sys::OH_Input_AddHotkeyMonitor(raw.as_ptr(), Some(native_hotkey_trampoline))
        };
        if ret != 0 {
            let mut raw = raw.as_ptr();
            unsafe { sys::OH_Input_DestroyHotkey(&mut raw) };
            return Err(format!("OH_Input_AddHotkeyMonitor failed with status {ret}"));
        }
        Ok(Self(raw))
    }

    fn remove(&self) -> std::result::Result<(), String> {
        let ret = unsafe {
            sys::OH_Input_RemoveHotkeyMonitor(self.0.as_ptr(), Some(native_hotkey_trampoline))
        };
        if ret != 0 {
            return Err(format!("OH_Input_RemoveHotkeyMonitor failed with status {ret}"));
        }
        Ok(())
    }
}

impl Drop for OwnedHotkey {
    fn drop(&mut self) {
        let mut raw = self.0.as_ptr();
        unsafe { sys::OH_Input_DestroyHotkey(&mut raw) };
    }
}

struct HotkeySlot {
    hotkey: OwnedHotkey,
    subscribers: Vec<(u64, HotkeyCallback)>,
}

struct HotkeyHub {
    next_token: u64,
    slots: HashMap<HotkeySpec, HotkeySlot>,
}

static HOTKEY_HUB: LazyLock<Mutex<HotkeyHub>> = LazyLock::new(|| {
    Mutex::new(HotkeyHub {
        next_token: 1,
        slots: HashMap::new(),
    })
});

impl HotkeyHub {
    fn register(
        &mut self,
        spec: &HotkeySpec,
        callback: HotkeyCallback,
    ) -> std::result::Result<u64, String> {
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1).max(1);
        if let Some(slot) = self.slots.get_mut(spec) {
            slot.subscribers.push((token, callback));
            return Ok(token);
        }
        let hotkey = OwnedHotkey::from_spec(spec)?;
        self.slots.insert(
            spec.clone(),
            HotkeySlot {
                hotkey,
                subscribers: vec![(token, callback)],
            },
        );
        Ok(token)
    }

    fn unregister(&mut self, spec: &HotkeySpec, token: u64) -> std::result::Result<(), String> {
        let Some(slot) = self.slots.get_mut(spec) else {
            return Ok(());
        };
        let Some(pos) = slot.subscribers.iter().position(|(id, _)| *id == token) else {
            return Ok(());
        };
        slot.subscribers.swap_remove(pos);
        if !slot.subscribers.is_empty() {
            return Ok(());
        }
        let result = slot.hotkey.remove();
        if result.is_ok() {
            log::info!(
                "[global-shortcut] hotkey unregistered pre_keys={:?} final={}",
                spec.pre_keys,
                spec.final_key
            );
            self.slots.remove(spec);
        }
        result
    }

    fn snapshot(&self, spec: &HotkeySpec) -> Vec<HotkeyCallback> {
        self.slots
            .get(spec)
            .map(|slot| {
                slot.subscribers
                    .iter()
                    .map(|(_, cb)| Arc::clone(cb))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Reads the triggered hotkey back from the event object.
///
/// `OH_Input_GetPreKeys` takes an array of `int32_t *` destination slots (the
/// NDK dereferences each entry as `*preKeys[index++]`) and rejects a NULL
/// array with 401. A small stack array is provided — OHOS hotkeys carry at
/// most a handful of modifiers.
unsafe fn read_hotkey(raw: *const Input_Hotkey) -> Option<HotkeySpec> {
    if raw.is_null() {
        return None;
    }
    unsafe {
        // The native implementation dereferences `preKeys` as an array of
        // `int32_t *` (`*preKeys[index++] = key`), matching the official test
        // usage `int32_t *pressedKeys[N] = {&key0, &key1, ...}`. Passing the
        // address of a single out-pointer corrupts the stack from the second
        // element on.
        let mut pre_keys_buf = [0i32; 8];
        let mut pre_keys_ptrs: [*mut i32; 8] = [std::ptr::null_mut(); 8];
        for (index, slot) in pre_keys_ptrs.iter_mut().enumerate() {
            *slot = pre_keys_buf.as_mut_ptr().add(index);
        }
        let mut pre_key_count: i32 = 0;
        let ret = sys::OH_Input_GetPreKeys(raw, pre_keys_ptrs.as_mut_ptr(), &mut pre_key_count);
        if ret != 0 {
            return None;
        }
        let count = (pre_key_count.max(0) as usize).min(pre_keys_buf.len());
        let pre_keys = pre_keys_buf[..count].to_vec();
        let mut final_key: i32 = 0;
        if sys::OH_Input_GetFinalKey(raw, &mut final_key) != 0 {
            return None;
        }
        Some(HotkeySpec::new(pre_keys, final_key))
    }
}

unsafe extern "C" fn native_hotkey_trampoline(raw: *mut Input_Hotkey) {
    let Some(spec) = (unsafe { read_hotkey(raw) }) else {
        log::warn!("[global-shortcut] failed to read the triggered hotkey");
        return;
    };
    log::info!(
        "[global-shortcut] hotkey fired pre_keys={:?} final={}",
        spec.pre_keys,
        spec.final_key
    );
    let callbacks = match HOTKEY_HUB.lock() {
        Ok(hub) => hub.snapshot(&spec),
        Err(poisoned) => poisoned.into_inner().snapshot(&spec),
    };
    for callback in callbacks {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(&spec)));
    }
}

/// Native hotkey monitor. Dropping it unregisters the hotkey once no other
/// subscriber remains for the same combination.
pub(crate) struct ShortcutMonitor {
    spec: HotkeySpec,
    token: Option<u64>,
}

impl ShortcutMonitor {
    fn register<F>(spec: &HotkeySpec, callback: F) -> std::result::Result<Self, String>
    where
        F: Fn(&HotkeySpec) + Send + Sync + 'static,
    {
        let mut hub = match HOTKEY_HUB.lock() {
            Ok(hub) => hub,
            Err(poisoned) => poisoned.into_inner(),
        };
        let token = hub.register(spec, Arc::new(callback))?;
        Ok(Self {
            spec: spec.clone(),
            token: Some(token),
        })
    }

    /// Explicitly unregisters the hotkey and surfaces the native error.
    pub(crate) fn unregister(mut self) -> std::result::Result<(), String> {
        self.unregister_inner()
    }

    fn unregister_inner(&mut self) -> std::result::Result<(), String> {
        let Some(token) = self.token.take() else {
            return Ok(());
        };
        let mut hub = match HOTKEY_HUB.lock() {
            Ok(hub) => hub,
            Err(poisoned) => poisoned.into_inner(),
        };
        hub.unregister(&self.spec, token)
    }
}

impl Drop for ShortcutMonitor {
    fn drop(&mut self) {
        let _ = self.unregister_inner();
    }
}

/// Locks the shortcuts store. OHOS recovers from a poisoned lock (a panicking
/// hotkey callback must not permanently break shortcut registration); other
/// platforms keep the upstream panicking `unwrap` semantics.
pub(crate) fn lock_shortcuts<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Registers a native monitor for `shortcut` whose callback dispatches a
/// `Pressed` event to the entry's handler and the plugin-wide handler.
///
/// The callback looks the entry up in the shared store at event time, so it
/// never holds a stale `RegisteredShortcut` and survives a same-id
/// re-registration.
pub(crate) fn register_entry_monitor<R: Runtime>(
    app: &AppHandle<R>,
    shortcuts: &Arc<Mutex<HashMap<HotKeyId, RegisteredShortcut<R>>>>,
    global_handler: Option<Arc<HandlerFn<R>>>,
    shortcut: &Shortcut,
) -> std::result::Result<ShortcutMonitor, String> {
    let id = shortcut.id();
    let spec = shortcut.to_spec();
    let app = app.clone();
    let store = shortcuts.clone();
    ShortcutMonitor::register(&spec, move |_spec| {
        let entry = lock_shortcuts(&store)
            .get(&id)
            .map(|reg| (reg.handler.clone(), reg.shortcut.clone()));

        let Some((entry_handler, entry_shortcut)) = entry else {
            log::warn!("[global-shortcut] hotkey fired for unknown id={}", id);
            return;
        };
        // The native monitor reports the triggered combination only (no
        // press/release pair), so `Released` is never emitted on OHOS.
        let event = ShortcutEvent {
            id,
            state: ShortcutState::Pressed,
        };
        if let Some(handler) = &entry_handler {
            handler(&app, &entry_shortcut, event.clone());
        }
        if let Some(handler) = &global_handler {
            handler(&app, &entry_shortcut, event);
        }
    })
}

// ─── Plugin setup ───────────────────────────────────────────────────────────

/// OHOS backend setup: register every builder shortcut natively and manage the
/// `GlobalShortcut` state. A shortcut that the system refuses (occupied by the
/// system or another application) is logged and skipped, matching the
/// fire-and-forget semantics the plugin had for builder-provided shortcuts.
pub(crate) fn ohos_setup<R: Runtime>(
    app: AppHandle<R>,
    shortcuts: Vec<Shortcut>,
    handler: Option<HandlerFn<R>>,
    store: HashMap<HotKeyId, RegisteredShortcut<R>>,
) {
    let global_handler = handler.map(Arc::new);
    let shortcuts_store = Arc::new(Mutex::new(store));

    for shortcut in &shortcuts {
        let id = shortcut.id();
        match register_entry_monitor(&app, &shortcuts_store, global_handler.clone(), shortcut) {
            Ok(monitor) => {
                lock_shortcuts(&shortcuts_store).insert(
                    id,
                    RegisteredShortcut {
                        shortcut: shortcut.clone(),
                        handler: None,
                        monitor: Some(monitor),
                    },
                );
            }
            Err(e) => log::error!(
                "[global-shortcut] Failed to register builder shortcut {}: {}",
                shortcut.into_string(),
                e
            ),
        }
    }

    app.manage(GlobalShortcut {
        app: app.clone(),
        handler: global_handler,
        shortcuts: shortcuts_store,
    });
}
