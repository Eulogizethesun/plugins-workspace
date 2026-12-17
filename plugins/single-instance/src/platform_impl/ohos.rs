// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

use std::sync::Mutex;

#[cfg(target_env = "ohos")]
fn want_parameters_json(
    entries: &[openharmony_ability_plugin_deep_link::WantParameterEntry],
) -> String {
    use serde_json::{Map, Number, Value};
    let mut map = Map::new();
    for entry in entries {
        let value = if let Some(s) = &entry.string_value {
            Value::String(s.clone())
        } else if let Some(raw) = entry.number_value {
            // Keep integral values as integers so `42` stays `42` instead of
            // becoming `42.0` in the JSON string handed to the callback.
            let number = if raw.fract() == 0.0
                && raw >= i64::MIN as f64
                && raw < 9_223_372_036_854_775_808.0
            {
                Some(Number::from(raw as i64))
            } else {
                Number::from_f64(raw)
            };
            number.map(Value::Number).unwrap_or(Value::Null)
        } else if let Some(b) = entry.boolean_value {
            Value::Bool(b)
        } else {
            Value::Null
        };
        map.insert(entry.key.clone(), value);
    }
    Value::Object(map).to_string()
}

use crate::SingleInstanceCallback;
use tauri::{
    plugin::{self, TauriPlugin},
    Manager, RunEvent, Runtime,
};

pub fn init<R: Runtime>(cb: Box<SingleInstanceCallback<R>>) -> TauriPlugin<R> {
    let cb = Mutex::new(cb);
    plugin::Builder::new("single-instance")
        .setup(|_app, _api| {
            // OHOS enforces singleton at the OS level via launchType: "singleton".
            // No socket/mutex/D-Bus needed.
            Ok(())
        })
        .on_event(move |app, event| {
            // First launch does NOT trigger this handler:
            // tao emits Event::Opened only on onNewWant (re-launch),
            // not on initial onCreate. This guarantees the callback
            // fires only when a second instance is attempted.
            if let RunEvent::Opened { urls } = event {
                use openharmony_ability_plugin_deep_link::DeepLinkExt;

                let params_json = if let Ok(guard) = tauri::ohos::APP.lock() {
                    if let Some(ohos_app) = guard.as_ref() {
                        match ohos_app.deep_link() {
                            Ok(client) => client
                                .take_want_parameters()
                                .map(|entries| want_parameters_json(&entries))
                                .unwrap_or_else(|_| String::new()),
                            Err(_) => String::new(),
                        }
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                let uri = urls
                    .first()
                    .map(|u| u.to_string())
                    .unwrap_or_default();
                // OHOS: args = [uri?, want_parameters_json?]
                // Unlike Linux/Windows (CLI args) or macOS (URLs), OHOS passes
                // the deep-link URI and the Want parameters JSON from onNewWant.
                // cwd is always empty on OHOS (no filesystem cwd concept).
                let args: Vec<String> = [uri, params_json]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect();
                match cb.lock() {
                    Ok(mut cb) => cb(app.app_handle(), args, String::new()),
                    Err(e) => tracing::error!("single-instance callback mutex poisoned: {e}"),
                }
            }

            if let RunEvent::Exit = event {
                destroy(app);
            }
        })
        .build()
}

pub fn destroy<R: Runtime, M: Manager<R>>(_manager: &M) {
    // No-op: OHOS has no socket/mutex/D-Bus to clean up.
}
