// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Platform-independent registration state machine for the OpenHarmony backend.
//!
//! The OpenHarmony backend keeps a `HashMap` of registered shortcuts with one
//! native hotkey monitor per entry. Mutating that store is a multi-step
//! protocol: registering inserts a pending entry stamped with the attempt,
//! creates the native monitor, then either attaches the monitor or rolls back
//! to the predecessor entry; unregistering removes the entry first and then
//! unregisters the native monitor.
//!
//! This module owns that protocol so the OHOS production code
//! (`register_internal_ohos`, `unregister`, `unregister_multiple`,
//! `unregister_all` and `ohos_setup`) and the host unit tests below run the
//! exact same code. The native side is injected as closures, so host tests
//! can supply fake monitors that track live registrations, fail on demand or
//! stall to force interleavings between threads.

use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

/// Minimum OpenHarmony API level for `OH_Input_AddHotkeyMonitor`.
pub(crate) const MIN_HOTKEY_API_VERSION: i32 = 14;

/// A store entry carrying the stamp of the registration attempt that created
/// it and an optional native monitor.
pub(crate) trait RegistrationSlot {
    type Monitor;

    fn stamp(&self) -> u64;

    fn monitor_mut(&mut self) -> &mut Option<Self::Monitor>;
}

/// Result of a successful [`register_entry`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegisterOutcome {
    /// The native monitor was attached to the entry created by this attempt.
    Registered,
    /// A newer operation replaced the entry before the monitor could be
    /// attached; the monitor was dropped (unregistering the native hotkey).
    Superseded,
}

/// Locks a shortcut store, recovering from poisoning (a panicking hotkey
/// callback must not permanently break shortcut registration).
pub(crate) fn lock_store<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Serializes shortcut store mutations (register / unregister /
/// unregisterAll and the builder setup loop) so the store update, the native
/// monitor creation and the rollback/attach decision for one shortcut run in
/// one critical section. Without this, two concurrent registrations for the
/// same id could interleave their insert / native-create / rollback steps and
/// leave a stale pending entry behind (or drop a live monitor whose
/// predecessor entry was already superseded).
///
/// The native hotkey callback path itself does not hold this lock: it only
/// reads the store and the hub while dispatching. A user handler invoked from
/// that callback still may call public registration APIs (`register`,
/// `unregister`, `unregister_all`), which acquire this lock like any other
/// mutation; such a handler must therefore not assume lock-free execution
/// against concurrent registrations.
static REGISTRATION_LOCK: Mutex<()> = Mutex::new(());

/// Locks [`REGISTRATION_LOCK`], recovering from poisoning like [`lock_store`].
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

/// Gate for OpenHarmony global shortcut operations.
///
/// `current_api = Some(level)` when the `api-14` Cargo feature is enabled
/// (the caller reads the runtime SDK level); `None` when the feature is
/// disabled and the native binding is not linked. With the feature enabled
/// every entry point checks the runtime SDK level up front so a caller on an
/// older image gets an immediate, descriptive error instead of a shortcut
/// that silently never fires; without it every entry point names the feature.
pub(crate) fn check_hotkey_api(op: &str, current_api: Option<i32>) -> Result<(), String> {
    match current_api {
        Some(current) if current >= MIN_HOTKEY_API_VERSION => Ok(()),
        Some(current) => Err(format!(
            "{op} requires API level {MIN_HOTKEY_API_VERSION}+ on OpenHarmony (current: {current})"
        )),
        None => Err(format!(
            "{op} requires the `api-14` Cargo feature on OpenHarmony: global shortcuts link \
             OH_Input_AddHotkeyMonitor (API 14+), which the loader resolves at load time; enable \
             `tauri-plugin-global-shortcut/api-14` only in builds whose minimum API level is 14 or higher"
        )),
    }
}

/// Registers one entry under the registration lock:
///
/// 1. inserts a pending entry (no monitor) stamped with this attempt;
/// 2. creates the native monitor;
/// 3. if creation fails, restores the previous entry (or removes the pending
///    one) — the exact inverse of step 1 — and returns the error;
/// 4. otherwise attaches the monitor to the entry. If the entry was
///    superseded before attach, the monitor is dropped (unregistering the
///    native hotkey) and the newer store state is left in place.
///
/// The previous entry (if any) is dropped when this function returns after a
/// successful attach, which unregisters its native monitor.
pub(crate) fn register_entry<K, E, C>(
    store: &Mutex<HashMap<K, E>>,
    key: K,
    make_entry: impl FnOnce(u64) -> E,
    create_monitor: C,
) -> Result<RegisterOutcome, String>
where
    K: Copy + Eq + Hash + fmt::Debug,
    E: RegistrationSlot,
    C: FnOnce(u64) -> Result<E::Monitor, String>,
{
    let _registration = lock_registration();
    let stamp = next_registration_stamp();
    // Insert before the native registration so the eventual native callback
    // finds its handler once the monitor is attached; an event delivered
    // before attach sees no monitor and is dropped.
    let previous = lock_store(store).insert(key, make_entry(stamp));
    let monitor = match create_monitor(stamp) {
        Ok(monitor) => monitor,
        Err(e) => {
            // Serialized by `_registration`: no peer can have replaced the
            // entry since the insert above, so restoring the predecessor or
            // removing the entry is the exact inverse of the insert.
            let mut entries = lock_store(store);
            if entries.get(&key).is_some_and(|entry| entry.stamp() == stamp) {
                match previous {
                    Some(previous) => {
                        entries.insert(key, previous);
                    }
                    None => {
                        entries.remove(&key);
                    }
                }
            }
            return Err(e);
        }
    };
    let mut entries = lock_store(store);
    if let Some(entry) = entries.get_mut(&key) {
        if entry.stamp() == stamp {
            *entry.monitor_mut() = Some(monitor);
            return Ok(RegisterOutcome::Registered);
        }
    }
    drop(entries);
    // Last writer wins: the entry was unregistered or replaced by a newer
    // registration while this native monitor was being created. Drop this
    // monitor (unregistering its subscription) and report success, leaving
    // the newer store state in place.
    log::info!(
        "[global-shortcut] OHOS registration superseded before attach; dropping monitor (key={:?})",
        key
    );
    Ok(RegisterOutcome::Superseded)
}

/// Removes one entry under the registration lock and unregisters its native
/// monitor, surfacing the native error if any.
pub(crate) fn unregister_entry<K, E, U>(
    store: &Mutex<HashMap<K, E>>,
    key: K,
    unregister_monitor: U,
) -> Result<(), String>
where
    K: Copy + Eq + Hash,
    E: RegistrationSlot,
    U: FnOnce(E::Monitor) -> Result<(), String>,
{
    let _registration = lock_registration();
    let entry = lock_store(store).remove(&key);
    if let Some(mut entry) = entry {
        if let Some(monitor) = entry.monitor_mut().take() {
            return unregister_monitor(monitor);
        }
    }
    Ok(())
}

/// Removes every listed entry under the registration lock, then unregisters
/// their native monitors and reports the first native failure after the whole
/// batch is processed.
pub(crate) fn unregister_entries<K, E, I, U>(
    store: &Mutex<HashMap<K, E>>,
    keys: I,
    mut unregister_monitor: U,
) -> Result<(), String>
where
    K: Copy + Eq + Hash,
    E: RegistrationSlot,
    I: IntoIterator<Item = K>,
    U: FnMut(E::Monitor) -> Result<(), String>,
{
    let _registration = lock_registration();
    let mut monitors = Vec::new();
    {
        let mut entries = lock_store(store);
        for key in keys {
            if let Some(mut entry) = entries.remove(&key) {
                if let Some(monitor) = entry.monitor_mut().take() {
                    monitors.push(monitor);
                }
            }
        }
    }
    let mut first_error = None;
    for monitor in monitors {
        if let Err(e) = unregister_monitor(monitor) {
            first_error.get_or_insert(e);
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Drains the whole store under the registration lock, releases the store
/// lock, then unregisters every native monitor and reports the first native
/// failure after the sweep.
pub(crate) fn unregister_all_entries<K, E, U>(
    store: &Mutex<HashMap<K, E>>,
    mut unregister_monitor: U,
) -> Result<(), String>
where
    K: Eq + Hash,
    E: RegistrationSlot,
    U: FnMut(E::Monitor) -> Result<(), String>,
{
    let _registration = lock_registration();
    let entries = {
        let mut guard = lock_store(store);
        std::mem::take(&mut *guard)
    };
    let mut first_error = None;
    for mut entry in entries.into_values() {
        if let Some(monitor) = entry.monitor_mut().take() {
            if let Err(e) = unregister_monitor(monitor) {
                first_error.get_or_insert(e);
            }
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::Arc;
    use std::time::Duration;

    type Key = u32;

    /// Shared fake native hotkey hub. Tracks live monitor ids, can fail
    /// creation/removal on demand, and lets tests stall inside the injected
    /// hooks to force interleavings between threads.
    #[derive(Default)]
    struct FakeNative {
        live: Mutex<BTreeSet<u64>>,
        next_id: AtomicU64,
        fail_create: AtomicBool,
        fail_remove: AtomicBool,
    }

    struct FakeMonitor {
        id: u64,
        native: Arc<FakeNative>,
    }

    impl Drop for FakeMonitor {
        fn drop(&mut self) {
            self.native.live.lock().unwrap().remove(&self.id);
        }
    }

    impl FakeNative {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn create(self: &Arc<Self>) -> Result<FakeMonitor, String> {
            if self.fail_create.load(Ordering::SeqCst) {
                return Err("injected native creation failure".to_string());
            }
            let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
            self.live.lock().unwrap().insert(id);
            Ok(FakeMonitor {
                id,
                native: self.clone(),
            })
        }

        /// Mirrors `ShortcutMonitor::unregister`: consumes the monitor and
        /// surfaces a native error; on error the native handle is leaked
        /// instead of destroyed, so its id stays in `live` (a ghost the test
        /// can observe).
        fn remove(&self, monitor: FakeMonitor) -> Result<(), String> {
            if self.fail_remove.load(Ordering::SeqCst) {
                std::mem::forget(monitor);
                return Err("injected native removal failure".to_string());
            }
            drop(monitor);
            Ok(())
        }

        fn live_ids(&self) -> BTreeSet<u64> {
            self.live.lock().unwrap().clone()
        }
    }

    struct TestSlot {
        stamp: u64,
        monitor: Option<FakeMonitor>,
        #[allow(dead_code)]
        label: &'static str,
    }

    impl RegistrationSlot for TestSlot {
        type Monitor = FakeMonitor;

        fn stamp(&self) -> u64 {
            self.stamp
        }

        fn monitor_mut(&mut self) -> &mut Option<FakeMonitor> {
            &mut self.monitor
        }
    }

    struct Harness {
        store: Mutex<HashMap<Key, TestSlot>>,
        native: Arc<FakeNative>,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                store: Mutex::new(HashMap::new()),
                native: FakeNative::new(),
            }
        }

        fn register(&self, key: Key) -> Result<RegisterOutcome, String> {
            let native = self.native.clone();
            register_entry(
                &self.store,
                key,
                |stamp| TestSlot {
                    stamp,
                    monitor: None,
                    label: "harness",
                },
                move |_stamp| native.create(),
            )
        }

        fn unregister(&self, key: Key) -> Result<(), String> {
            let native = self.native.clone();
            unregister_entry(&self.store, key, move |monitor| native.remove(monitor))
        }

        fn unregister_multiple(&self, keys: &[Key]) -> Result<(), String> {
            let native = self.native.clone();
            unregister_entries(&self.store, keys.iter().copied(), move |monitor| {
                native.remove(monitor)
            })
        }

        fn unregister_all(&self) -> Result<(), String> {
            let native = self.native.clone();
            unregister_all_entries(&self.store, move |monitor| native.remove(monitor))
        }

        fn monitor_id(&self, key: Key) -> Option<u64> {
            self.store
                .lock()
                .unwrap()
                .get(&key)
                .and_then(|entry| entry.monitor.as_ref().map(|monitor| monitor.id))
        }

        fn stamps(&self) -> BTreeMap<Key, u64> {
            self.store
                .lock()
                .unwrap()
                .iter()
                .map(|(key, entry)| (*key, entry.stamp))
                .collect()
        }

        /// Every stored entry owns a live native monitor, and no native
        /// monitor outlives its entry (no pending entry, no ghost monitor).
        fn assert_consistent(&self) {
            let entries = self.store.lock().unwrap();
            let attached: BTreeSet<u64> = entries
                .values()
                .filter_map(|entry| entry.monitor.as_ref().map(|monitor| monitor.id))
                .collect();
            assert_eq!(
                attached.len(),
                entries.len(),
                "store entry without a live monitor: {:?}",
                entries.keys().collect::<Vec<_>>()
            );
            assert_eq!(
                attached,
                self.native.live_ids(),
                "native monitors out of sync with the store"
            );
        }
    }

    #[test]
    fn failed_registration_restores_live_predecessor() {
        let harness = Harness::new();
        assert_eq!(harness.register(1).unwrap(), RegisterOutcome::Registered);
        let original = harness.monitor_id(1).unwrap();
        let original_stamp = harness.stamps()[&1];

        // Two consecutive failures after a live entry: each restores the same
        // live entry, so the predecessor's monitor is never dropped.
        harness.native.fail_create.store(true, Ordering::SeqCst);
        assert!(harness.register(1).is_err());
        harness.assert_consistent();
        assert_eq!(harness.monitor_id(1), Some(original));
        assert_eq!(harness.stamps()[&1], original_stamp);
        assert!(harness.register(1).is_err());
        harness.assert_consistent();
        assert_eq!(harness.monitor_id(1), Some(original));
        assert_eq!(harness.native.live_ids().len(), 1);
    }

    #[test]
    fn failed_registration_on_empty_store_leaves_no_ghost() {
        let harness = Harness::new();
        harness.native.fail_create.store(true, Ordering::SeqCst);
        assert!(harness.register(1).is_err());
        harness.assert_consistent();
        assert!(harness.store.lock().unwrap().is_empty());
        assert!(harness.native.live_ids().is_empty());
    }

    #[test]
    fn successful_reregistration_replaces_old_monitor() {
        let harness = Harness::new();
        harness.register(1).unwrap();
        let first = harness.monitor_id(1).unwrap();
        harness.register(1).unwrap();
        let second = harness.monitor_id(1).unwrap();
        assert_ne!(first, second);
        harness.assert_consistent();
        assert_eq!(harness.native.live_ids(), BTreeSet::from([second]));

        // A failed re-registration keeps the newest live monitor.
        harness.native.fail_create.store(true, Ordering::SeqCst);
        assert!(harness.register(1).is_err());
        assert_eq!(harness.monitor_id(1), Some(second));
        harness.assert_consistent();
    }

    #[test]
    fn superseded_registration_drops_monitor_without_ghost() {
        let harness = Harness::new();
        let outcome = register_entry(
            &harness.store,
            1,
            |stamp| TestSlot {
                stamp,
                monitor: None,
                label: "superseded",
            },
            |_stamp| {
                // Simulate the entry being removed before the monitor attaches.
                harness.store.lock().unwrap().remove(&1);
                harness.native.create()
            },
        )
        .unwrap();
        assert_eq!(outcome, RegisterOutcome::Superseded);
        assert!(harness.store.lock().unwrap().is_empty());
        assert!(harness.native.live_ids().is_empty());
    }

    #[test]
    fn unregister_removes_monitor_and_surfaces_native_error() {
        let harness = Harness::new();
        harness.register(1).unwrap();
        harness.unregister(1).unwrap();
        harness.assert_consistent();
        assert!(harness.store.lock().unwrap().is_empty());
        assert!(harness.native.live_ids().is_empty());

        // Unknown id is a no-op.
        harness.unregister(42).unwrap();
        harness.assert_consistent();

        harness.register(2).unwrap();
        let id = harness.monitor_id(2).unwrap();
        harness.native.fail_remove.store(true, Ordering::SeqCst);
        let err = harness.unregister(2).unwrap_err();
        assert!(err.contains("injected native removal failure"));
        // The entry is removed even though the native removal failed.
        assert!(harness.store.lock().unwrap().is_empty());
        // The failed removal leaked the native handle (matching
        // ShortcutMonitor), leaving the live id visible as a ghost.
        assert_eq!(harness.native.live_ids(), BTreeSet::from([id]));
    }

    #[test]
    fn unregister_multiple_drains_entries_and_reports_first_error() {
        let harness = Harness::new();
        harness.register(1).unwrap();
        harness.register(2).unwrap();
        harness.register(3).unwrap();
        harness.unregister_multiple(&[1, 2]).unwrap();
        harness.assert_consistent();
        assert_eq!(
            harness
                .store
                .lock()
                .unwrap()
                .keys()
                .copied()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([3])
        );
        // Unknown ids are ignored; remaining entries are drained.
        harness.unregister_multiple(&[3, 99]).unwrap();
        harness.assert_consistent();
        assert!(harness.native.live_ids().is_empty());

        // Batch error: every entry is removed and every monitor attempted
        // before the first failure is reported.
        harness.register(1).unwrap();
        harness.register(2).unwrap();
        let fail_first = AtomicBool::new(true);
        let native = harness.native.clone();
        let err = unregister_entries(&harness.store, [1u32, 2u32], |monitor| {
            if fail_first.swap(false, Ordering::SeqCst) {
                let id = monitor.id;
                std::mem::forget(monitor);
                Err(format!("first failure on monitor {id}"))
            } else {
                native.remove(monitor)
            }
        })
        .unwrap_err();
        assert!(err.starts_with("first failure"));
        assert!(harness.store.lock().unwrap().is_empty());
        // The second monitor was still unregistered; only the failed one
        // remains live.
        assert_eq!(harness.native.live_ids().len(), 1);
    }

    #[test]
    fn unregister_all_drains_store_and_unregisters_every_monitor() {
        let harness = Harness::new();
        harness.register(1).unwrap();
        harness.register(2).unwrap();
        harness.unregister_all().unwrap();
        harness.assert_consistent();
        assert!(harness.store.lock().unwrap().is_empty());
        assert!(harness.native.live_ids().is_empty());

        // Empty store is a no-op.
        harness.unregister_all().unwrap();
        harness.assert_consistent();

        // Native failure: the store is still fully drained and every monitor
        // is attempted; the first failure is reported.
        harness.register(1).unwrap();
        harness.register(2).unwrap();
        let fail_first = AtomicBool::new(true);
        let native = harness.native.clone();
        let err = unregister_all_entries(&harness.store, |monitor| {
            if fail_first.swap(false, Ordering::SeqCst) {
                let id = monitor.id;
                std::mem::forget(monitor);
                Err(format!("first failure on monitor {id}"))
            } else {
                native.remove(monitor)
            }
        })
        .unwrap_err();
        assert!(err.starts_with("first failure"));
        assert!(harness.store.lock().unwrap().is_empty());
        assert_eq!(harness.native.live_ids().len(), 1);
    }

    #[test]
    fn failed_concurrent_registrations_leave_no_ghost_entry() {
        // Regression test for the registration lock: without it, thread B
        // installs its pending entry while thread A is inside `create`, so A's
        // rollback runs while B's entry is live (and no-ops); B's later
        // rollback then restores A's stamp-only entry as its predecessor,
        // leaving a stored entry with no monitor.
        for _ in 0..4 {
            let harness = Arc::new(Harness::new());
            let (tx, rx) = std::sync::mpsc::channel::<()>();

            let harness_a = harness.clone();
            let thread_a = std::thread::spawn(move || {
                register_entry(
                    &harness_a.store,
                    1,
                    |stamp| TestSlot {
                        stamp,
                        monitor: None,
                        label: "a",
                    },
                    move |_stamp| {
                        // With the registration lock held, thread B cannot
                        // enter its own `create` hook, so this times out.
                        let _ = rx.recv_timeout(Duration::from_millis(100));
                        Err("thread a fails".to_string())
                    },
                )
            });

            let harness_b = harness.clone();
            let thread_b = std::thread::spawn(move || {
                // Give thread A a head start so it is inside its hook first.
                std::thread::sleep(Duration::from_millis(10));
                register_entry(
                    &harness_b.store,
                    1,
                    |stamp| TestSlot {
                        stamp,
                        monitor: None,
                        label: "b",
                    },
                    move |_stamp| {
                        let _ = tx.send(());
                        // Hold this attempt open so A's rollback runs while
                        // this pending entry is installed.
                        std::thread::sleep(Duration::from_millis(50));
                        Err("thread b fails".to_string())
                    },
                )
            });

            assert!(thread_a.join().unwrap().is_err());
            assert!(thread_b.join().unwrap().is_err());
            harness.assert_consistent();
            assert!(harness.store.lock().unwrap().is_empty());
            assert!(harness.native.live_ids().is_empty());
        }
    }

    #[test]
    fn concurrent_operations_keep_store_and_native_in_sync() {
        let harness = Arc::new(Harness::new());
        let mut threads = Vec::new();
        for thread_index in 0..8u32 {
            let harness = harness.clone();
            threads.push(std::thread::spawn(move || {
                for step in 0..100u32 {
                    let key = (thread_index + step) % 3 + 1;
                    match (thread_index + step) % 5 {
                        0 => {
                            let _ = harness.unregister_all();
                        }
                        1 => {
                            let _ = harness.unregister(key);
                        }
                        _ => {
                            let _ = harness.register(key);
                        }
                    }
                }
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        harness.assert_consistent();
        harness.unregister_all().unwrap();
        harness.assert_consistent();
        assert!(harness.store.lock().unwrap().is_empty());
        assert!(harness.native.live_ids().is_empty());
    }

    #[test]
    fn hotkey_api_gate_accepts_api_14_and_newer() {
        assert!(check_hotkey_api("register", Some(14)).is_ok());
        assert!(check_hotkey_api("unregister", Some(15)).is_ok());
        assert!(check_hotkey_api("register", Some(26)).is_ok());
    }

    #[test]
    fn hotkey_api_gate_rejects_older_sdk_with_current_level() {
        let err = check_hotkey_api("unregisterAll", Some(12)).unwrap_err();
        assert!(err.contains("unregisterAll"), "{err}");
        assert!(err.contains("API level 14"), "{err}");
        assert!(err.contains("current: 12"), "{err}");
    }

    #[cfg(feature = "api-14")]
    #[test]
    fn api14_feature_enabled_uses_runtime_sdk_level() {
        // Mirrors `ohos_require_hotkey_api` in builds with the `api-14`
        // feature: the gate receives the runtime SDK level.
        let gate = |api: i32| check_hotkey_api("register", Some(api));
        assert!(gate(14).is_ok());
        assert!(gate(13).unwrap_err().contains("current: 13"));
    }

    #[cfg(not(feature = "api-14"))]
    #[test]
    fn api14_feature_disabled_names_the_feature_for_every_operation() {
        // Mirrors `ohos_require_hotkey_api` in builds without the `api-14`
        // feature: the gate receives `None` and every entry point names the
        // feature.
        for op in ["register", "unregister", "unregisterAll", "isRegistered"] {
            let err = check_hotkey_api(op, None).unwrap_err();
            assert!(err.contains(op), "{err}");
            assert!(err.contains("`api-14` Cargo feature"), "{err}");
        }
    }
}
