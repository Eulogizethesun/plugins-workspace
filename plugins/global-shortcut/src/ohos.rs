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
//!
//! The native layer is compiled only when the crate's `api-14` Cargo feature
//! is enabled (it turns on `ohos-multi-modal-input-binding`'s `api-14`
//! feature). OpenHarmony's musl loader resolves undefined symbols eagerly
//! when the library loads, so a build referencing `OH_Input_AddHotkeyMonitor`
//! (`@since 14`) would fail to load on API 12/13 devices. Without the feature
//! this module still compiles — shortcut types, parsing and error reporting
//! stay available — and every shortcut operation returns an error naming the
//! feature.

use std::collections::HashMap;
#[cfg(feature = "api-14")]
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "api-14")]
use std::sync::LazyLock;
use std::sync::{Arc, Mutex, MutexGuard};

#[cfg(feature = "api-14")]
use ohos_multi_modal_input_binding::sys::{self, Input_Hotkey};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime};

use crate::{ohos_require_hotkey_api, GlobalShortcut, HandlerFn, HotKeyId, RegisteredShortcut};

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
    /// OHOS modifier name, kept as a compatibility alias for the previous
    /// bridge-backed backend (pairs with [`Code::to_ohos_name`]).
    pub fn to_ohos_name(&self) -> &'static str {
        match self {
            Modifiers::CONTROL => "Control",
            Modifiers::ALT => "Alt",
            Modifiers::SHIFT => "Shift",
            Modifiers::SUPER => "Super",
        }
    }

    /// OHOS `Input_KeyCode` for the left-hand key of this modifier.
    #[cfg(feature = "api-14")]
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
    /// OHOS `Input_KeyCode`, consumed only by the native layer (`api-14`).
    #[cfg(feature = "api-14")]
    key_code: i32,
}

impl Code {
    pub fn to_ohos_name(&self) -> &str {
        &self.name
    }

    #[cfg(feature = "api-14")]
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
        #[cfg(feature = "api-14")]
        let code = Code {
            key_code: key_code_for_name(&normalized)?,
            name: normalized,
        };
        #[cfg(not(feature = "api-14"))]
        let code = {
            // Without the native layer the key code is not stored, but the
            // name is still validated so parsing rejects the same keys in
            // both builds.
            if key_code_for_name(&normalized).is_none() {
                return None;
            }
            Code { name: normalized }
        };
        Some(code)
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
    #[cfg(feature = "api-14")]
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
#[cfg(feature = "api-14")]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct HotkeySpec {
    pub(crate) pre_keys: Vec<i32>,
    pub(crate) final_key: i32,
}

#[cfg(feature = "api-14")]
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

#[cfg(feature = "api-14")]
type HotkeyCallback = Arc<dyn Fn(&HotkeySpec) + Send + Sync + 'static>;

/// Owned native hotkey object. Kept alive while its monitor is registered.
#[cfg(feature = "api-14")]
struct OwnedHotkey(NonNull<Input_Hotkey>);

// SAFETY: each `OwnedHotkey` has a single owner at a time: the creating thread
// builds it and moves it through `HotkeyHub::attach` into one `HOTKEY_HUB`
// slot, and `HotkeyHub::detach` moves it back out to the detaching thread,
// which removes it from the native monitor and drops it. The pointer is moved
// between threads but never aliased; the native hotkey service may consult it
// while the monitor is registered. Destruction only happens after removal:
// attach-failure paths remove it on the creating thread, and when native
// removal fails the object is forgotten (leaked) instead of destroyed.
#[cfg(feature = "api-14")]
unsafe impl Send for OwnedHotkey {}

#[cfg(feature = "api-14")]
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

#[cfg(feature = "api-14")]
impl Drop for OwnedHotkey {
    fn drop(&mut self) {
        let mut raw = self.0.as_ptr();
        unsafe { sys::OH_Input_DestroyHotkey(&mut raw) };
    }
}

#[cfg(feature = "api-14")]
enum SlotState {
    /// Native monitor creation is in flight; the creating thread owns it.
    Creating,
    /// Native monitor is live.
    Live(OwnedHotkey),
    /// Last subscriber detached; native removal is in flight.
    Removing,
}

#[cfg(feature = "api-14")]
struct HotkeySlot {
    state: SlotState,
    subscribers: Vec<(u64, HotkeyCallback)>,
}

#[cfg(feature = "api-14")]
struct HotkeyHub {
    next_token: u64,
    slots: HashMap<HotkeySpec, HotkeySlot>,
}

#[cfg(feature = "api-14")]
enum DetachedHotkey {
    Done,
    Remove(Option<OwnedHotkey>),
}

#[cfg(feature = "api-14")]
static HOTKEY_HUB: LazyLock<Mutex<HotkeyHub>> = LazyLock::new(|| {
    Mutex::new(HotkeyHub {
        next_token: 1,
        slots: HashMap::new(),
    })
});

#[cfg(feature = "api-14")]
fn lock_hotkey_hub() -> MutexGuard<'static, HotkeyHub> {
    match HOTKEY_HUB.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(feature = "api-14")]
impl HotkeyHub {
    /// Adds the subscriber under the hub lock and reports whether this thread
    /// must create the native monitor. Concurrent state changes for the same
    /// spec fail instead of blocking, so a handler invoked synchronously from
    /// inside a native call can re-enter without deadlocking.
    fn reserve(
        &mut self,
        spec: &HotkeySpec,
        callback: HotkeyCallback,
    ) -> std::result::Result<(u64, bool), String> {
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1).max(1);
        if let Some(slot) = self.slots.get_mut(spec) {
            match &slot.state {
                SlotState::Live(_) => {
                    slot.subscribers.push((token, callback));
                    return Ok((token, false));
                }
                SlotState::Creating => {
                    return Err("hotkey registration is already in progress".to_string());
                }
                SlotState::Removing => {
                    return Err("hotkey unregistration is in progress".to_string());
                }
            }
        }
        self.slots.insert(
            spec.clone(),
            HotkeySlot {
                state: SlotState::Creating,
                subscribers: vec![(token, callback)],
            },
        );
        Ok((token, true))
    }

    /// Removes a slot whose native creation failed before attach.
    fn fail_create(&mut self, spec: &HotkeySpec) {
        if matches!(
            self.slots.get(spec).map(|slot| &slot.state),
            Some(SlotState::Creating)
        ) {
            self.slots.remove(spec);
        }
    }

    fn attach(
        &mut self,
        spec: &HotkeySpec,
        hotkey: OwnedHotkey,
    ) -> std::result::Result<(), OwnedHotkey> {
        if let Some(slot) = self.slots.get_mut(spec) {
            if matches!(&slot.state, SlotState::Creating) && !slot.subscribers.is_empty() {
                slot.state = SlotState::Live(hotkey);
                return Ok(());
            }
        }
        Err(hotkey)
    }

    fn detach(&mut self, spec: &HotkeySpec, token: u64) -> DetachedHotkey {
        let Some(slot) = self.slots.get_mut(spec) else {
            return DetachedHotkey::Done;
        };
        let Some(pos) = slot.subscribers.iter().position(|(id, _)| *id == token) else {
            return DetachedHotkey::Done;
        };
        slot.subscribers.swap_remove(pos);
        if !slot.subscribers.is_empty() {
            return DetachedHotkey::Done;
        }
        match std::mem::replace(&mut slot.state, SlotState::Removing) {
            SlotState::Live(hotkey) => DetachedHotkey::Remove(Some(hotkey)),
            SlotState::Creating => {
                slot.state = SlotState::Creating;
                DetachedHotkey::Done
            }
            SlotState::Removing => DetachedHotkey::Done,
        }
    }

    fn finish_remove(&mut self, spec: &HotkeySpec) {
        if matches!(
            self.slots.get(spec).map(|slot| &slot.state),
            Some(SlotState::Removing)
        ) {
            self.slots.remove(spec);
        }
    }

    fn snapshot(&self, spec: &HotkeySpec) -> Vec<HotkeyCallback> {
        self.slots
            .get(spec)
            .filter(|slot| matches!(&slot.state, SlotState::Live(_)))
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
#[cfg(feature = "api-14")]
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

#[cfg(feature = "api-14")]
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
    let callbacks = lock_hotkey_hub().snapshot(&spec);
    for callback in callbacks {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(&spec)));
    }
}

/// Native hotkey monitor. Dropping it unregisters the hotkey once no other
/// subscriber remains for the same combination.
#[cfg(feature = "api-14")]
pub(crate) struct ShortcutMonitor {
    spec: HotkeySpec,
    token: Option<u64>,
}

#[cfg(feature = "api-14")]
impl ShortcutMonitor {
    fn register<F>(spec: &HotkeySpec, callback: F) -> std::result::Result<Self, String>
    where
        F: Fn(&HotkeySpec) + Send + Sync + 'static,
    {
        let (token, needs_native) = lock_hotkey_hub().reserve(spec, Arc::new(callback))?;
        if !needs_native {
            return Ok(Self {
                spec: spec.clone(),
                token: Some(token),
            });
        }
        let hotkey = match OwnedHotkey::from_spec(spec) {
            Ok(hotkey) => hotkey,
            Err(error) => {
                lock_hotkey_hub().fail_create(spec);
                return Err(error);
            }
        };
        let failed = match lock_hotkey_hub().attach(spec, hotkey) {
            Ok(()) => None,
            Err(hotkey) => Some(hotkey),
        };
        if let Some(hotkey) = failed {
            // The slot disappeared before attach; undo the native registration.
            // If removal fails, leak the handle instead of destroying a
            // possibly-live monitor.
            lock_hotkey_hub().fail_create(spec);
            if let Err(error) = hotkey.remove() {
                log::warn!(
                    "[global-shortcut] failed to undo orphan hotkey pre_keys={:?} final={}: {:?}",
                    spec.pre_keys,
                    spec.final_key,
                    error
                );
                std::mem::forget(hotkey);
            }
            return Err("hotkey registration was cancelled before attach".to_string());
        }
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
        let detached = lock_hotkey_hub().detach(&self.spec, token);
        match detached {
            DetachedHotkey::Done => Ok(()),
            DetachedHotkey::Remove(None) => Ok(()),
            DetachedHotkey::Remove(Some(hotkey)) => {
                let result = hotkey.remove();
                lock_hotkey_hub().finish_remove(&self.spec);
                match result {
                    Ok(()) => {
                        log::info!(
                            "[global-shortcut] hotkey unregistered pre_keys={:?} final={}",
                            self.spec.pre_keys,
                            self.spec.final_key
                        );
                        Ok(())
                    }
                    Err(error) => {
                        // The slot was already cleared, so the next registration
                        // creates a fresh monitor instead of reusing a dead slot.
                        // Do not destroy the native object while the monitor may
                        // still be registered (use-after-free).
                        log::warn!(
                            "[global-shortcut] hotkey unregister failed pre_keys={:?} final={}: {:?}",
                            self.spec.pre_keys,
                            self.spec.final_key,
                            error
                        );
                        std::mem::forget(hotkey);
                        Err(error)
                    }
                }
            }
        }
    }
}

#[cfg(feature = "api-14")]
impl Drop for ShortcutMonitor {
    fn drop(&mut self) {
        let _ = self.unregister_inner();
    }
}

/// Stand-in for builds without the `api-14` feature: the native layer is not
/// compiled, so no monitor can exist. Every entry point rejects the operation
/// before reaching this type.
#[cfg(not(feature = "api-14"))]
pub(crate) struct ShortcutMonitor;

#[cfg(not(feature = "api-14"))]
impl ShortcutMonitor {
    pub(crate) fn unregister(self) -> std::result::Result<(), String> {
        Ok(())
    }
}

/// Locks the shortcuts store. OHOS recovers from a poisoned lock (a panicking
/// hotkey callback must not permanently break shortcut registration); other
/// platforms keep the upstream panicking `unwrap` semantics.
pub(crate) fn lock_shortcuts<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Serializes shortcut store mutations (register / unregister /
/// unregisterAll and the builder setup loop) so the store update, the native
/// monitor creation and the rollback/attach decision for one shortcut run in
/// one critical section. Without this, two concurrent registrations for the
/// same id could interleave their insert / native-create / rollback steps and
/// drop a live monitor whose predecessor entry was already superseded (see
/// `registration_model_tests`). Hotkey callbacks never take this lock — they
/// only read the store and the hub — so a handler invoked from the native
/// callback cannot deadlock against a mutation.
static REGISTRATION_LOCK: Mutex<()> = Mutex::new(());

/// Locks [`REGISTRATION_LOCK`], recovering from poisoning like
/// [`lock_shortcuts`].
pub(crate) fn lock_registration() -> MutexGuard<'static, ()> {
    REGISTRATION_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Returns a process-unique stamp for one registration attempt.
pub(crate) fn next_registration_stamp() -> u64 {
    static NEXT_STAMP: AtomicU64 = AtomicU64::new(1);
    NEXT_STAMP.fetch_add(1, Ordering::Relaxed)
}

/// Registers a native monitor for `shortcut` whose callback dispatches a
/// `Pressed` event to the entry's handler and the plugin-wide handler.
///
/// The callback looks the entry up in the shared store at event time (matching
/// the registration's `stamp`), so it never holds a stale
/// `RegisteredShortcut` and ignores a same-id re-registration.
///
/// The native monitor only reports the triggered combination once and has no
/// separate key-up callback. Matching the openharmony-ability plugin, no
/// synthetic `Released` is emitted: handlers observe `Pressed` only.
#[cfg(feature = "api-14")]
pub(crate) fn register_entry_monitor<R: Runtime>(
    app: &AppHandle<R>,
    shortcuts: &Arc<Mutex<HashMap<HotKeyId, RegisteredShortcut<R>>>>,
    global_handler: Option<Arc<HandlerFn<R>>>,
    shortcut: &Shortcut,
    stamp: u64,
) -> std::result::Result<ShortcutMonitor, String> {
    let id = shortcut.id();
    let spec = shortcut.to_spec();
    let app = app.clone();
    let store = shortcuts.clone();
    ShortcutMonitor::register(&spec, move |_spec| {
        let entry = lock_shortcuts(&store)
            .get(&id)
            .filter(|reg| reg.stamp == stamp)
            .map(|reg| (reg.handler.clone(), reg.shortcut.clone()));

        let Some((entry_handler, entry_shortcut)) = entry else {
            log::warn!("[global-shortcut] hotkey fired for unknown id={}", id);
            return;
        };
        let pressed = ShortcutEvent {
            id,
            state: ShortcutState::Pressed,
        };
        if let Some(handler) = &entry_handler {
            handler(&app, &entry_shortcut, pressed.clone());
        }
        if let Some(handler) = &global_handler {
            handler(&app, &entry_shortcut, pressed);
        }
    })
}

/// Rejects native registration in builds without the `api-14` feature. The
/// entry points reject earlier through `ohos_require_hotkey_api`; this stub
/// keeps the module compiling without the native layer.
#[cfg(not(feature = "api-14"))]
pub(crate) fn register_entry_monitor<R: Runtime>(
    _app: &AppHandle<R>,
    _shortcuts: &Arc<Mutex<HashMap<HotKeyId, RegisteredShortcut<R>>>>,
    _global_handler: Option<Arc<HandlerFn<R>>>,
    _shortcut: &Shortcut,
    _stamp: u64,
) -> std::result::Result<ShortcutMonitor, String> {
    Err(
        "OpenHarmony global shortcuts require the `api-14` Cargo feature \
         (OH_Input_AddHotkeyMonitor is API 14+)"
            .to_string(),
    )
}

#[cfg(test)]
mod registration_model_tests {
    //! Model-based tests for the serialized registration protocol.
    //!
    //! `register_internal_ohos`, `unregister`, `unregister_all` and the
    //! builder setup loop hold `REGISTRATION_LOCK` across the store update,
    //! the native monitor call and the rollback/attach decision. The model
    //! below mirrors those steps against a store map and a set of live native
    //! monitors; every observable state is a sequential composition of whole
    //! operations, so enumerating operation sequences checks the protocol.

    use std::collections::{BTreeMap, BTreeSet};

    const IDS: [u32; 2] = [1, 2];

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Entry {
        stamp: u64,
        monitor: Option<u64>,
    }

    #[derive(Clone)]
    struct World {
        store: BTreeMap<u32, Entry>,
        native: BTreeSet<u64>,
        next_stamp: u64,
        next_monitor: u64,
    }

    impl World {
        fn new() -> Self {
            Self {
                store: BTreeMap::new(),
                native: BTreeSet::new(),
                next_stamp: 1,
                next_monitor: 1,
            }
        }

        /// Mirrors `register_internal_ohos` under `REGISTRATION_LOCK`.
        fn register(&mut self, id: u32, native_ok: bool) -> std::result::Result<(), ()> {
            let stamp = self.next_stamp;
            self.next_stamp += 1;
            let previous = self.store.insert(id, Entry { stamp, monitor: None });
            if !native_ok {
                // Error path: rollback is the exact inverse of the insert.
                if self.store.get(&id).is_some_and(|entry| entry.stamp == stamp) {
                    match previous {
                        Some(previous) => {
                            self.store.insert(id, previous);
                        }
                        None => {
                            self.store.remove(&id);
                        }
                    }
                }
                return Err(());
            }
            // Success path: attach the new monitor, then drop the previous
            // entry, which unregisters its monitor.
            let token = self.next_monitor;
            self.next_monitor += 1;
            self.native.insert(token);
            let attached = match self.store.get_mut(&id) {
                Some(entry) if entry.stamp == stamp => {
                    entry.monitor = Some(token);
                    true
                }
                _ => false,
            };
            if !attached {
                self.native.remove(&token);
                return Ok(());
            }
            if let Some(previous) = previous {
                if let Some(token) = previous.monitor {
                    self.native.remove(&token);
                }
            }
            Ok(())
        }

        /// Mirrors `unregister` under `REGISTRATION_LOCK`.
        fn unregister(&mut self, id: u32) {
            if let Some(entry) = self.store.remove(&id) {
                if let Some(token) = entry.monitor {
                    self.native.remove(&token);
                }
            }
        }

        /// Mirrors `unregister_all` under `REGISTRATION_LOCK`.
        fn unregister_all(&mut self) {
            for entry in std::mem::take(&mut self.store).into_values() {
                if let Some(token) = entry.monitor {
                    self.native.remove(&token);
                }
            }
        }

        fn monitor(&self, id: u32) -> Option<u64> {
            self.store.get(&id).and_then(|entry| entry.monitor)
        }

        /// Invariant: every stored entry owns exactly one live native monitor
        /// and no native monitor outlives its store entry.
        fn assert_consistent(&self) {
            let attached: BTreeSet<u64> = self
                .store
                .values()
                .filter_map(|entry| entry.monitor)
                .collect();
            assert_eq!(
                attached.len(),
                self.store.len(),
                "store entry without a live monitor: {:?}",
                self.store
            );
            assert_eq!(
                attached, self.native,
                "native monitors out of sync with the store"
            );
        }
    }

    #[test]
    fn failed_registration_restores_live_predecessor() {
        let mut world = World::new();
        world.register(1, true).unwrap();
        let original = world.monitor(1);
        assert!(original.is_some());

        // Two consecutive failures after a live entry: each restores the same
        // live entry, so the predecessor's monitor is never dropped.
        assert!(world.register(1, false).is_err());
        world.assert_consistent();
        assert_eq!(world.monitor(1), original);
        assert!(world.register(1, false).is_err());
        world.assert_consistent();
        assert_eq!(world.monitor(1), original);
        assert_eq!(world.native.len(), 1);
    }

    #[test]
    fn failed_registration_on_empty_store_leaves_no_ghost() {
        let mut world = World::new();
        assert!(world.register(1, false).is_err());
        world.assert_consistent();
        assert!(world.store.is_empty());
        assert!(world.native.is_empty());
    }

    #[test]
    fn successful_reregistration_replaces_old_monitor() {
        let mut world = World::new();
        world.register(1, true).unwrap();
        let first = world.monitor(1);
        world.register(1, true).unwrap();
        let second = world.monitor(1);
        assert!(second.is_some());
        assert_ne!(first, second);
        world.assert_consistent();
        // A failed re-registration keeps the newest live monitor.
        assert!(world.register(1, false).is_err());
        assert_eq!(world.monitor(1), second);
        world.assert_consistent();
    }

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Register(u32, bool),
        Unregister(u32),
        UnregisterAll,
    }

    fn all_ops() -> Vec<Op> {
        let mut ops = Vec::new();
        for id in IDS {
            ops.push(Op::Register(id, true));
            ops.push(Op::Register(id, false));
            ops.push(Op::Unregister(id));
        }
        ops.push(Op::UnregisterAll);
        ops
    }

    fn apply(world: &mut World, op: Op) -> std::result::Result<(), ()> {
        match op {
            Op::Register(id, native_ok) => world.register(id, native_ok),
            Op::Unregister(id) => {
                world.unregister(id);
                Ok(())
            }
            Op::UnregisterAll => {
                world.unregister_all();
                Ok(())
            }
        }
    }

    #[test]
    fn every_short_operation_sequence_keeps_store_and_monitors_consistent() {
        fn walk(world: &World, ops: &[Op], depth: usize) {
            if depth == 0 {
                return;
            }
            for op in ops {
                let mut next = world.clone();
                let result = apply(&mut next, *op);
                next.assert_consistent();
                if let Op::Register(_, false) = op {
                    assert!(result.is_err());
                    assert_eq!(
                        next.store, world.store,
                        "failed registration changed the store: {op:?}"
                    );
                    assert_eq!(
                        next.native, world.native,
                        "failed registration changed native monitors: {op:?}"
                    );
                }
                walk(&next, ops, depth - 1);
            }
        }
        walk(&World::new(), &all_ops(), 4);
    }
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

    // Builder shortcuts are fire-and-forget, but they honor the same API-level
    // gate as the command entry points: below API 14 log the gate error once
    // and skip native registration instead of attempting a missing symbol.
    if let Err(err) = ohos_require_hotkey_api("register") {
        if !shortcuts.is_empty() {
            log::error!(
                "[global-shortcut] Skipping builder shortcuts: {}",
                err
            );
        }
    } else {
        for shortcut in &shortcuts {
            let id = shortcut.id();
            // Serialize with command-path mutations: the insert, native
            // registration and rollback/attach run as one critical section.
            let _registration = lock_registration();
            let stamp = next_registration_stamp();
            // Insert before the native registration so the eventual native
            // callback finds its entry once the hub slot is attached (same
            // order as `register_internal_ohos`).
            let previous = lock_shortcuts(&shortcuts_store).insert(
                id,
                RegisteredShortcut {
                    shortcut: shortcut.clone(),
                    handler: None,
                    monitor: None,
                    stamp,
                },
            );
            match register_entry_monitor(
                &app,
                &shortcuts_store,
                global_handler.clone(),
                shortcut,
                stamp,
            ) {
                Ok(monitor) => {
                    let mut entries = lock_shortcuts(&shortcuts_store);
                    match entries.get_mut(&id) {
                        Some(entry) if entry.stamp == stamp => {
                            entry.monitor = Some(monitor);
                        }
                        _ => {
                            // Last writer wins: a newer registration or an
                            // unregister replaced the entry while this monitor
                            // was being created.
                            log::info!(
                                "[global-shortcut] OHOS id={} builder registration superseded before attach; dropping monitor",
                                id
                            );
                            // `monitor` drops here, unregistering the native hotkey.
                        }
                    }
                }
                Err(e) => {
                    // Serialized by `_registration`: restoring the predecessor
                    // or removing the entry is the exact inverse of the insert.
                    let mut entries = lock_shortcuts(&shortcuts_store);
                    if entries.get(&id).is_some_and(|entry| entry.stamp == stamp) {
                        if let Some(previous) = previous {
                            entries.insert(id, previous);
                        } else {
                            entries.remove(&id);
                        }
                    }
                    drop(entries);
                    log::error!(
                        "[global-shortcut] Failed to register builder shortcut {}: {}",
                        shortcut.into_string(),
                        e
                    );
                }
            }
        }
    }

    app.manage(GlobalShortcut {
        app: app.clone(),
        handler: global_handler,
        shortcuts: shortcuts_store,
    });
}
