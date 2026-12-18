// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Register global shortcuts.
//!
//! - Supported platforms: Windows, Linux, macOS and OpenHarmony.

#![doc(
    html_logo_url = "https://github.com/tauri-apps/tauri/raw/dev/app-icon.png",
    html_favicon_url = "https://github.com/tauri-apps/tauri/raw/dev/app-icon.png"
)]
#![cfg(not(any(target_os = "android", target_os = "ios")))]

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use serde::Serialize;
use tauri::{
    ipc::Channel,
    plugin::{Builder as PluginBuilder, TauriPlugin},
    AppHandle, Manager, Runtime, State,
};

mod error;

pub use error::Error;
type Result<T> = std::result::Result<T, Error>;

type HotKeyId = u32;

// ─── Platform-specific type aliases ─────────────────────────────────────────

#[cfg(not(target_env = "ohos"))]
pub use global_hotkey::{
    hotkey::{Code, HotKey as Shortcut, Modifiers},
    GlobalHotKeyEvent as ShortcutEvent, HotKeyState as ShortcutState,
};

#[cfg(not(target_env = "ohos"))]
use global_hotkey::GlobalHotKeyEvent;

#[cfg(not(target_env = "ohos"))]
use std::str::FromStr;

// ─── OpenHarmony backend ────────────────────────────────────────────────────

#[cfg(target_env = "ohos")]
mod ohos;

#[cfg(target_env = "ohos")]
pub use ohos::{Code, Modifiers, Shortcut, ShortcutEvent, ShortcutState};

#[cfg(target_env = "ohos")]
use ohos::{lock_shortcuts, ohos_setup};

// ─── Common types ───────────────────────────────────────────────────────────

type HandlerFn<R> = Box<dyn Fn(&AppHandle<R>, &Shortcut, ShortcutEvent) + Send + Sync + 'static>;

pub struct ShortcutWrapper(Shortcut);

impl From<Shortcut> for ShortcutWrapper {
    fn from(value: Shortcut) -> Self {
        Self(value)
    }
}

#[cfg(not(target_env = "ohos"))]
impl TryFrom<&str> for ShortcutWrapper {
    type Error = global_hotkey::hotkey::HotKeyParseError;
    fn try_from(value: &str) -> std::result::Result<Self, Self::Error> {
        Shortcut::from_str(value).map(ShortcutWrapper)
    }
}

#[cfg(target_env = "ohos")]
impl TryFrom<&str> for ShortcutWrapper {
    type Error = ohos::HotKeyParseError;
    fn try_from(value: &str) -> std::result::Result<Self, Self::Error> {
        value
            .parse::<Shortcut>()
            .map(ShortcutWrapper)
            .map_err(|e| ohos::HotKeyParseError(e))
    }
}

struct RegisteredShortcut<R: Runtime> {
    // Read by the desktop event dispatcher and by the OHOS native callback
    // (compiled only with `api-14`).
    #[cfg_attr(not(feature = "api-14"), allow(dead_code))]
    shortcut: Shortcut,
    #[cfg_attr(not(feature = "api-14"), allow(dead_code))]
    handler: Option<Arc<HandlerFn<R>>>,
    /// OHOS: native hotkey monitor. Dropping it unregisters the hotkey; an
    /// explicit `unregister` moves it out to surface the native error.
    #[cfg(target_env = "ohos")]
    monitor: Option<ohos::ShortcutMonitor>,
    /// OHOS: unique per-registration stamp. Native callbacks only dispatch
    /// while the stored entry still carries the stamp they were created with,
    /// so a same-id re-registration silences the old monitor until it drops.
    /// Store mutations are serialized by `ohos::lock_registration`, so the
    /// stamp does not arbitrate concurrent store updates.
    #[cfg(target_env = "ohos")]
    stamp: u64,
}

// ─── Platform-specific GlobalHotKeyManager ──────────────────────────────────

#[cfg(not(target_env = "ohos"))]
struct GlobalHotKeyManager(global_hotkey::GlobalHotKeyManager);

#[cfg(not(target_env = "ohos"))]
/// SAFETY: we ensure it is run on main thread only
unsafe impl Send for GlobalHotKeyManager {}
#[cfg(not(target_env = "ohos"))]
/// SAFETY: we ensure it is run on main thread only
unsafe impl Sync for GlobalHotKeyManager {}

pub struct GlobalShortcut<R: Runtime> {
    #[cfg(not(target_env = "ohos"))]
    app: AppHandle<R>,
    #[cfg(not(target_env = "ohos"))]
    manager: Arc<GlobalHotKeyManager>,
    /// OHOS: app handle cloned into native monitor callbacks.
    #[cfg(target_env = "ohos")]
    app: AppHandle<R>,
    /// OHOS: plugin-wide handler invoked for every shortcut event.
    #[cfg(target_env = "ohos")]
    handler: Option<Arc<HandlerFn<R>>>,
    shortcuts: Arc<Mutex<HashMap<HotKeyId, RegisteredShortcut<R>>>>,
}

#[cfg(not(target_env = "ohos"))]
macro_rules! run_main_thread {
    ($handle:expr, $manager:expr, |$m:ident| $ex:expr) => {{
        let (tx, rx) = std::sync::mpsc::channel();
        let manager = $manager.clone();
        let task = move || {
            let f = |$m: &GlobalHotKeyManager| $ex;
            let _ = tx.send(f(&*manager));
        };
        $handle.run_on_main_thread(task)?;
        rx.recv()?
    }};
}

#[cfg(not(target_env = "ohos"))]
fn lock_shortcuts<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap()
}

/// Gate for OHOS global shortcut operations.
///
/// The native `OH_Input_AddHotkeyMonitor` API is `@since 14` and the
/// OpenHarmony musl loader resolves undefined symbols eagerly at load time.
/// The plugin therefore links the native backend only when built with the
/// Cargo feature `api-14` (which enables `ohos-multi-modal-input-binding`'s
/// `api-14` feature):
///
/// - with `api-14`, the build must target API 14+. Every
///   register/unregister/query entry point checks the runtime SDK level up
///   front so a caller on an older image gets an immediate, descriptive error
///   instead of a shortcut that silently never fires. `isRegistered` on <14
///   therefore rejects with this message instead of resolving a bool (on
///   other platforms the command always answers with a bool).
/// - without `api-14`, the library loads on API 12/13 devices and every entry
///   point returns an error naming the feature.
#[cfg(all(target_env = "ohos", feature = "api-14"))]
pub(crate) fn ohos_require_hotkey_api(op: &str) -> Result<()> {
    use openharmony_ability::version;

    const MIN_HOTKEY_API_VERSION: i32 = 14;
    let current = version::sdk_api_version();
    if current < MIN_HOTKEY_API_VERSION {
        return Err(Error::GlobalHotkey(format!(
            "{op} requires API level {MIN_HOTKEY_API_VERSION}+ on OpenHarmony (current: {current})"
        )));
    }
    Ok(())
}

/// Rejects every entry point in builds without the `api-14` Cargo feature.
#[cfg(all(target_env = "ohos", not(feature = "api-14")))]
pub(crate) fn ohos_require_hotkey_api(op: &str) -> Result<()> {
    Err(Error::GlobalHotkey(format!(
        "{op} requires the `api-14` Cargo feature on OpenHarmony: global shortcuts link \
         OH_Input_AddHotkeyMonitor (API 14+), which the loader resolves at load time; enable \
         `tauri-plugin-global-shortcut/api-14` only in builds whose minimum API level is 14 or higher"
    )))
}

impl<R: Runtime> GlobalShortcut<R> {
    fn register_internal<F: Fn(&AppHandle<R>, &Shortcut, ShortcutEvent) + Send + Sync + 'static>(
        &self,
        shortcut: Shortcut,
        handler: Option<F>,
    ) -> Result<()> {
        let handler = handler.map(|h| Arc::new(Box::new(h) as HandlerFn<R>));

        #[cfg(target_env = "ohos")]
        ohos_require_hotkey_api("register")?;

        #[cfg(not(target_env = "ohos"))]
        {
            let id = shortcut.id();
            run_main_thread!(self.app, self.manager, |m| m.0.register(shortcut.clone()))?;
            lock_shortcuts(&self.shortcuts)
                .insert(id, RegisteredShortcut { shortcut, handler });
        }

        #[cfg(target_env = "ohos")]
        self.register_internal_ohos(shortcut, handler)?;

        Ok(())
    }

    /// Registers one shortcut through the native OHOS backend.
    #[cfg(target_env = "ohos")]
    fn register_internal_ohos(
        &self,
        shortcut: Shortcut,
        handler: Option<Arc<HandlerFn<R>>>,
    ) -> Result<()> {
        let id = shortcut.id();
        // Hold the registration lock across the store insert, the native
        // monitor creation and the rollback/attach decision so concurrent
        // store mutations cannot interleave with this attempt.
        let _registration = ohos::lock_registration();
        let stamp = ohos::next_registration_stamp();
        // Insert before the native registration so the eventual native
        // callback finds its handler once the hub slot is attached; an event
        // delivered before attach sees no live slot and is dropped. If the
        // native monitor is rejected, the previous entry (if any) is restored
        // (fail-fast, like desktop).
        let previous = lock_shortcuts(&self.shortcuts).insert(
            id,
            RegisteredShortcut {
                shortcut: shortcut.clone(),
                handler: handler.clone(),
                monitor: None,
                stamp,
            },
        );
        let monitor = match ohos::register_entry_monitor(
            &self.app,
            &self.shortcuts,
            self.handler.clone(),
            &shortcut,
            stamp,
        ) {
            Ok(monitor) => monitor,
            Err(e) => {
                // Serialized by `_registration`: no peer can have replaced the
                // entry since the insert above, so restoring the predecessor
                // or removing the entry is the exact inverse of the insert.
                let mut shortcuts = lock_shortcuts(&self.shortcuts);
                if shortcuts
                    .get(&id)
                    .is_some_and(|entry| entry.stamp == stamp)
                {
                    if let Some(previous) = previous {
                        shortcuts.insert(id, previous);
                    } else {
                        shortcuts.remove(&id);
                    }
                }
                return Err(Error::GlobalHotkey(e));
            }
        };
        // Attach to the entry this registration created. The registration
        // lock keeps the entry present with this stamp; the stamp check stays
        // defensive.
        let mut monitor = Some(monitor);
        let mut attached = false;
        if let Some(entry) = lock_shortcuts(&self.shortcuts).get_mut(&id) {
            if entry.stamp == stamp {
                entry.monitor = monitor.take();
                attached = true;
            }
        }
        if !attached {
            // Last writer wins: the entry was unregistered or replaced by a
            // newer registration while this native monitor was being created.
            // Drop this monitor (unregistering its subscription) and report
            // success, leaving the newer store state in place.
            log::info!(
                "[global-shortcut] OHOS id={} registration superseded before attach; dropping monitor",
                id
            );
            return Ok(());
        }
        log::info!(
            "[global-shortcut] OHOS registered id={} shortcut={}",
            id,
            shortcut.into_string()
        );
        Ok(())
    }

    fn register_multiple_internal<S, F>(&self, shortcuts: S, handler: Option<F>) -> Result<()>
    where
        S: IntoIterator<Item = Shortcut>,
        F: Fn(&AppHandle<R>, &Shortcut, ShortcutEvent) + Send + Sync + 'static,
    {
        let handler = handler.map(|h| Arc::new(Box::new(h) as HandlerFn<R>));

        #[cfg(target_env = "ohos")]
        ohos_require_hotkey_api("register")?;

        let hotkeys = shortcuts.into_iter().collect::<Vec<_>>();

        #[cfg(not(target_env = "ohos"))]
        {
            let mut shortcuts = lock_shortcuts(&self.shortcuts);
            for shortcut in hotkeys {
                run_main_thread!(self.app, self.manager, |m| m.0.register(shortcut.clone()))?;
                shortcuts.insert(
                    shortcut.id(),
                    RegisteredShortcut {
                        shortcut,
                        handler: handler.clone(),
                    },
                );
            }
        }

        // OHOS: native registration is synchronous and fail-fast; shortcuts
        // registered before the failing one stay registered (desktop parity).
        #[cfg(target_env = "ohos")]
        for shortcut in hotkeys {
            self.register_internal_ohos(shortcut, handler.clone())?;
        }

        Ok(())
    }

    /// Register a shortcut.
    pub fn register<S>(&self, shortcut: S) -> Result<()>
    where
        S: TryInto<ShortcutWrapper>,
        S::Error: std::error::Error,
    {
        self.register_internal(
            try_into_shortcut(shortcut)?,
            None::<fn(&AppHandle<R>, &Shortcut, ShortcutEvent)>,
        )
    }

    /// Register a shortcut with a handler.
    pub fn on_shortcut<S, F>(&self, shortcut: S, handler: F) -> Result<()>
    where
        S: TryInto<ShortcutWrapper>,
        S::Error: std::error::Error,
        F: Fn(&AppHandle<R>, &Shortcut, ShortcutEvent) + Send + Sync + 'static,
    {
        self.register_internal(try_into_shortcut(shortcut)?, Some(handler))
    }

    /// Register multiple shortcuts.
    pub fn register_multiple<S, T>(&self, shortcuts: S) -> Result<()>
    where
        S: IntoIterator<Item = T>,
        T: TryInto<ShortcutWrapper>,
        T::Error: std::error::Error,
    {
        let mut s = Vec::new();
        for shortcut in shortcuts {
            s.push(try_into_shortcut(shortcut)?);
        }
        self.register_multiple_internal(s, None::<fn(&AppHandle<R>, &Shortcut, ShortcutEvent)>)
    }

    /// Register multiple shortcuts with a handler.
    pub fn on_shortcuts<S, T, F>(&self, shortcuts: S, handler: F) -> Result<()>
    where
        S: IntoIterator<Item = T>,
        T: TryInto<ShortcutWrapper>,
        T::Error: std::error::Error,
        F: Fn(&AppHandle<R>, &Shortcut, ShortcutEvent) + Send + Sync + 'static,
    {
        let mut s = Vec::new();
        for shortcut in shortcuts {
            s.push(try_into_shortcut(shortcut)?);
        }
        self.register_multiple_internal(s, Some(handler))
    }

    /// Unregister a shortcut
    pub fn unregister<S: TryInto<ShortcutWrapper>>(&self, shortcut: S) -> Result<()>
    where
        S::Error: std::error::Error,
    {
        #[cfg(target_env = "ohos")]
        ohos_require_hotkey_api("unregister")?;

        let shortcut = try_into_shortcut(shortcut)?;

        #[cfg(not(target_env = "ohos"))]
        {
            run_main_thread!(self.app, self.manager, |m| m.0.unregister(shortcut.clone()))?;
            lock_shortcuts(&self.shortcuts).remove(&shortcut.id());
        }

        #[cfg(target_env = "ohos")]
        {
            // Hold the registration lock so no registration for this id can
            // interleave with removing the entry and unregistering its
            // monitor. Then surface the native error, if any.
            let _registration = ohos::lock_registration();
            let entry = lock_shortcuts(&self.shortcuts).remove(&shortcut.id());
            if let Some(RegisteredShortcut {
                monitor: Some(monitor),
                ..
            }) = entry
            {
                monitor.unregister().map_err(Error::GlobalHotkey)?;
            }
        }

        Ok(())
    }

    /// Unregister multiple shortcuts.
    pub fn unregister_multiple<T: TryInto<ShortcutWrapper>, S: IntoIterator<Item = T>>(
        &self,
        shortcuts: S,
    ) -> Result<()>
    where
        T::Error: std::error::Error,
    {
        #[cfg(target_env = "ohos")]
        ohos_require_hotkey_api("unregister")?;

        let mut mapped_shortcuts = Vec::new();
        for shortcut in shortcuts {
            mapped_shortcuts.push(try_into_shortcut(shortcut)?);
        }

        #[cfg(not(target_env = "ohos"))]
        {
            let mapped_clone = mapped_shortcuts.clone();
            #[rustfmt::skip]
            run_main_thread!(self.app, self.manager, |m| m.0.unregister_all(&mapped_clone))?;
        }

        #[cfg(target_env = "ohos")]
        {
            // Same semantics as `unregister`, batched: remove every local
            // entry first, then unregister the native monitors and report
            // the first native failure after the whole batch is processed.
            // The registration lock keeps the whole batch atomic with respect
            // to register/unregister.
            let _registration = ohos::lock_registration();
            let mut monitors = Vec::new();
            {
                let mut shortcuts = lock_shortcuts(&self.shortcuts);
                for s in &mapped_shortcuts {
                    if let Some(RegisteredShortcut {
                        monitor: Some(monitor),
                        ..
                    }) = shortcuts.remove(&s.id())
                    {
                        monitors.push(monitor);
                    }
                }
            }
            let mut first_error = None;
            for monitor in monitors {
                if let Err(e) = monitor.unregister() {
                    first_error.get_or_insert(e);
                }
            }
            if let Some(e) = first_error {
                return Err(Error::GlobalHotkey(e));
            }
        }

        #[cfg(not(target_env = "ohos"))]
        {
            let mut shortcuts = lock_shortcuts(&self.shortcuts);
            for s in mapped_shortcuts {
                shortcuts.remove(&s.id());
            }
        }

        Ok(())
    }

    /// Unregister all registered shortcuts.
    pub fn unregister_all(&self) -> Result<()> {
        #[cfg(target_env = "ohos")]
        ohos_require_hotkey_api("unregisterAll")?;

        // OHOS: serialize with registrations so the drain cannot interleave
        // with an in-flight register/rollback; held until the function returns.
        #[cfg(target_env = "ohos")]
        let _registration = ohos::lock_registration();

        let mut shortcuts = lock_shortcuts(&self.shortcuts);
        let hotkeys = std::mem::take(&mut *shortcuts);

        #[cfg(not(target_env = "ohos"))]
        {
            let hotkey_vec = hotkeys.values().map(|s| s.shortcut.clone()).collect::<Vec<_>>();
            #[rustfmt::skip]
            let res = run_main_thread!(self.app, self.manager, |m| m.0.unregister_all(hotkey_vec.as_slice()));
            res.map_err(Into::into)
        }

        #[cfg(target_env = "ohos")]
        {
            // The store is already drained under the lock; release it before
            // the native calls. Monitors are unregistered synchronously and
            // the first native failure is reported after the sweep.
            drop(shortcuts);
            let mut first_error = None;
            for entry in hotkeys.into_values() {
                if let Some(monitor) = entry.monitor {
                    if let Err(e) = monitor.unregister() {
                        first_error.get_or_insert(e);
                    }
                }
            }
            match first_error {
                Some(e) => Err(Error::GlobalHotkey(e)),
                None => Ok(()),
            }
        }
    }

    /// Determines whether the given shortcut is registered by this application or not.
    ///
    /// If the shortcut is registered by another application, it will still return `false`.
    pub fn is_registered<S: TryInto<ShortcutWrapper>>(&self, shortcut: S) -> bool
    where
        S::Error: std::error::Error,
    {
        if let Ok(shortcut) = try_into_shortcut(shortcut) {
            lock_shortcuts(&self.shortcuts).contains_key(&shortcut.id())
        } else {
            false
        }
    }
}

pub trait GlobalShortcutExt<R: Runtime> {
    fn global_shortcut(&self) -> &GlobalShortcut<R>;
}

impl<R: Runtime, T: Manager<R>> GlobalShortcutExt<R> for T {
    fn global_shortcut(&self) -> &GlobalShortcut<R> {
        self.state::<GlobalShortcut<R>>().inner()
    }
}

fn parse_shortcut<S: AsRef<str>>(shortcut: S) -> Result<Shortcut> {
    #[cfg(not(target_env = "ohos"))]
    {
        shortcut.as_ref().parse().map_err(Into::into)
    }
    #[cfg(target_env = "ohos")]
    {
        shortcut
            .as_ref()
            .parse::<Shortcut>()
            .map_err(|e| Error::GlobalHotkey(e))
    }
}

fn try_into_shortcut<S: TryInto<ShortcutWrapper>>(shortcut: S) -> Result<Shortcut>
where
    S::Error: std::error::Error,
{
    shortcut
        .try_into()
        .map(|s| s.0)
        .map_err(|e| Error::GlobalHotkey(e.to_string()))
}

#[derive(Clone, Serialize)]
struct ShortcutJsEvent {
    shortcut: String,
    id: u32,
    state: ShortcutState,
}

#[tauri::command]
fn register<R: Runtime>(
    _app: AppHandle<R>,
    global_shortcut: State<'_, GlobalShortcut<R>>,
    shortcuts: Vec<String>,
    handler: Channel<ShortcutJsEvent>,
) -> Result<()> {
    let mut hotkeys = Vec::new();

    let mut shortcut_map = HashMap::new();
    for shortcut in shortcuts {
        let hotkey = parse_shortcut(&shortcut)?;
        shortcut_map.insert(hotkey.id(), shortcut);
        hotkeys.push(hotkey);
    }

    global_shortcut.register_multiple_internal(
        hotkeys,
        Some(
            move |_app: &AppHandle<R>, shortcut: &Shortcut, e: ShortcutEvent| {
                let js_event = ShortcutJsEvent {
                    id: e.id,
                    state: e.state,
                    shortcut: shortcut.into_string(),
                };
                let _ = handler.send(js_event);
            },
        ),
    )
}

#[tauri::command]
fn unregister<R: Runtime>(
    _app: AppHandle<R>,
    global_shortcut: State<'_, GlobalShortcut<R>>,
    shortcuts: Vec<String>,
) -> Result<()> {
    let mut hotkeys = Vec::new();
    for shortcut in shortcuts {
        hotkeys.push(parse_shortcut(&shortcut)?);
    }
    global_shortcut.unregister_multiple(hotkeys)
}

#[tauri::command]
fn unregister_all<R: Runtime>(
    _app: AppHandle<R>,
    global_shortcut: State<'_, GlobalShortcut<R>>,
) -> Result<()> {
    global_shortcut.unregister_all()
}

#[tauri::command]
fn is_registered<R: Runtime>(
    _app: AppHandle<R>,
    global_shortcut: State<'_, GlobalShortcut<R>>,
    shortcut: String,
) -> Result<bool> {
    #[cfg(target_env = "ohos")]
    ohos_require_hotkey_api("isRegistered")?;

    Ok(global_shortcut.is_registered(parse_shortcut(shortcut)?))
}

pub struct Builder<R: Runtime> {
    shortcuts: Vec<Shortcut>,
    handler: Option<HandlerFn<R>>,
}

impl<R: Runtime> Default for Builder<R> {
    fn default() -> Self {
        Self {
            shortcuts: Vec::new(),
            handler: Default::default(),
        }
    }
}

impl<R: Runtime> Builder<R> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a shortcut to be registerd.
    pub fn with_shortcut<T>(mut self, shortcut: T) -> Result<Self>
    where
        T: TryInto<ShortcutWrapper>,
        T::Error: std::error::Error,
    {
        self.shortcuts.push(try_into_shortcut(shortcut)?);
        Ok(self)
    }

    /// Add multiple shortcuts to be registerd.
    pub fn with_shortcuts<S, T>(mut self, shortcuts: S) -> Result<Self>
    where
        S: IntoIterator<Item = T>,
        T: TryInto<ShortcutWrapper>,
        T::Error: std::error::Error,
    {
        for shortcut in shortcuts {
            self.shortcuts.push(try_into_shortcut(shortcut)?);
        }

        Ok(self)
    }

    /// Specify a global shortcut handler that will be triggered for any and all shortcuts.
    pub fn with_handler<F: Fn(&AppHandle<R>, &Shortcut, ShortcutEvent) + Send + Sync + 'static>(
        mut self,
        handler: F,
    ) -> Self {
        self.handler.replace(Box::new(handler));
        self
    }

    pub fn build(self) -> TauriPlugin<R> {
        let handler = self.handler;
        let shortcuts = self.shortcuts;
        PluginBuilder::new("global-shortcut")
            .invoke_handler(tauri::generate_handler![
                register,
                unregister,
                unregister_all,
                is_registered,
            ])
            .setup(move |app, _api| {
                // `mut` is desktop-only: the OHOS path just moves the store
                // into `ohos_setup`.
                #[cfg(not(target_env = "ohos"))]
                let mut store = HashMap::<HotKeyId, RegisteredShortcut<R>>::new();
                #[cfg(target_env = "ohos")]
                let store = HashMap::<HotKeyId, RegisteredShortcut<R>>::new();

                // ─── Desktop: use global-hotkey ──────────────────────────
                #[cfg(not(target_env = "ohos"))]
                {
                    let manager = global_hotkey::GlobalHotKeyManager::new()?;
                    for shortcut in shortcuts {
                        manager.register(shortcut.clone())?;
                        store.insert(
                            shortcut.id(),
                            RegisteredShortcut {
                                shortcut,
                                handler: None,
                            },
                        );
                    }

                    let shortcuts = Arc::new(Mutex::new(store));
                    let shortcuts_ = shortcuts.clone();

                    let app_handle = app.clone();
                    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
                        if let Some(shortcut) = shortcuts_.lock().unwrap().get(&e.id) {
                            if let Some(handler) = &shortcut.handler {
                                handler(&app_handle, &shortcut.shortcut, e.clone());
                            }
                            if let Some(handler) = &handler {
                                handler(&app_handle, &shortcut.shortcut, e);
                            }
                        }
                    }));

                    app.manage(GlobalShortcut {
                        app: app.clone(),
                        manager: Arc::new(GlobalHotKeyManager(manager)),
                        shortcuts,
                    });
                }

                // ─── OHOS: native hotkey monitor ─────────────────────────
                #[cfg(target_env = "ohos")]
                ohos_setup(app.clone(), shortcuts, handler, store);

                Ok(())
            })
            .build()
    }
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
