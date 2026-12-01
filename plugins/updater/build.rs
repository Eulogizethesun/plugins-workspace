// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

// Note: `check_app_gallery_update` and `show_app_gallery_update_dialog` are not
// part of the upstream (v2) command surface. OpenHarmony registers all six
// commands below: the cross-platform `check` (backed by the AppGallery
// query), the two OHOS-only AppGallery commands, `download`/`install` as
// explicit `Error::UnsupportedPlatform` refusal stubs (updates are
// AppGallery-hosted; the stubs exist so a direct invoke gets the refusal
// instead of the fallback "Plugin not found: updater"), and
// `download_and_install` routing to the system update dialog.
const COMMANDS: &[&str] = &[
    "check",
    "download",
    "install",
    "download_and_install",
    "check_app_gallery_update",
    "show_app_gallery_update_dialog",
];

fn main() {
    tauri_plugin::Builder::new(COMMANDS)
        .global_api_script_path("./api-iife.js")
        .build();

    tauri_plugin::cfg_aliases();
}
