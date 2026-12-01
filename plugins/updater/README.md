![plugin-updater](https://github.com/tauri-apps/plugins-workspace/raw/v2/plugins/updater/banner.png)

In-app updates for Tauri applications.

| Platform | Supported |
| -------- | --------- |
| Linux    | ✓         |
| Windows  | ✓         |
| macOS    | ✓         |
| Android  | x         |
| iOS      | x         |
| OpenHarmony | ✓ (AppGallery) |

## Install

_This plugin requires a Rust version of at least **1.77.2**_

There are three general methods of installation that we can recommend.

1. Use crates.io and npm (easiest, and requires you to trust that our publishing pipeline worked)
2. Pull sources directly from Github using git tags / revision hashes (most secure)
3. Git submodule install this repo in your tauri project and then use file protocol to ingest the source (most secure, but inconvenient to use)

Install the Core plugin by adding the following to your `Cargo.toml` file:

`src-tauri/Cargo.toml`

```toml
# you can add the dependencies on the `[dependencies]` section if you do not target mobile
[target."cfg(not(any(target_os = \"android\", target_os = \"ios\")))".dependencies]
tauri-plugin-updater = "2.0.0"
# alternatively with Git:
tauri-plugin-updater = { git = "https://github.com/tauri-apps/plugins-workspace", branch = "v2" }
```

You can install the JavaScript Guest bindings using your preferred JavaScript package manager:

```sh
pnpm add @tauri-apps/plugin-updater
# or
npm add @tauri-apps/plugin-updater
# or
yarn add @tauri-apps/plugin-updater
```

## Usage

First you need to register the core plugin with Tauri:

`src-tauri/src/lib.rs`

```rust
fn main() {
    tauri::Builder::default()
        .setup(|app| {
            #[cfg(desktop)]
            app.handle().plugin(tauri_plugin_updater::Builder::new().build())?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
```

Afterwards all the plugin's APIs are available through the JavaScript guest bindings:

```javascript
import { check } from '@tauri-apps/plugin-updater'
import { relaunch } from '@tauri-apps/plugin-process'
const update = await check()
if (update) {
  await update.downloadAndInstall()
  await relaunch()
}
```

Note that for these APIs to work you have to properly configure the updater first and generate updater artifacts. Please refer to the [guide on our website](https://v2.tauri.app/plugin/updater/) for this.

## Contributing

PRs accepted. Please make sure to read the Contributing Guide before making a pull request.

## OpenHarmony (OHOS) Notes

On OpenHarmony, updates are handled through the system AppGallery — there is no HTTP/manifest-based update mechanism.

| API | Behavior |
| --- | -------- |
| `check()` | Pure query via `updateManager.checkAppUpdate()`. No dialog shown. Returns `null` if no update, or an `Update` object with metadata. The desktop `CheckOptions` (headers/timeout/proxy/target/allowDowngrades) are ignored — AppGallery is the update source. |
| `downloadAndInstall()` | Triggers `updateManager.showUpdateDialog()` — the system dialog drives the entire download and install flow. Whether to proceed is decided by the user, so the promise resolving does not mean the update was installed. The desktop progress events (`onEvent`) have no source in this flow and are never emitted. |
| `download()` | Returns `UnsupportedPlatform` error. Use `downloadAndInstall()` instead. |
| `install()` | Through the guest binding this never reaches the command: `download()` always fails on OHOS, so `downloadedBytes` is never set and the guest throws its local precondition error (`Update.install called before Update.download`) before invoking. The `UnsupportedPlatform` refusal of the registered command is reachable only by a direct `invoke('plugin:updater\|install', …)` bypassing the guest binding. Use `downloadAndInstall()` instead. |

**Important notes:**

- `body` and `date` fields are always `null` on OHOS — the AppGallery API does not expose update notes or release dates.
- On SDK 12 / API < 20, `CheckUpdateResult.versionName` is not available, so the `version` field will be `"unknown"`. Upgrade to API 20+ for proper version reporting.
- The `Update` object returned by `check()` carries a placeholder `rid` of `0` — there is no desktop-style download resource behind it. Calling `close()` on it dispatches a resources close for rid 0, which the resources layer rejects as `BadResourceId` (harmless; real resource ids are randomly assigned, so rid 0 never belongs to a real resource in practice).
- The `ohos.permission.GET_BUNDLE_INFO` permission is required (for `bundleManager.getBundleInfoForSelf`). It is auto-added to the `module.json5` template by `tauri init`; for existing projects, add it manually.
- `check()` is side-effect free — it does not show any UI. Use `downloadAndInstall()` to present the system update dialog to the user.

## Partners

<table>
  <tbody>
    <tr>
      <td align="center" valign="middle">
        <a href="https://crabnebula.dev" target="_blank">
          <img src="https://github.com/tauri-apps/plugins-workspace/raw/v2/.github/sponsors/crabnebula.svg" alt="CrabNebula" width="283">
        </a>
      </td>
    </tr>
  </tbody>
</table>

For the complete list of sponsors please visit our [website](https://tauri.app#sponsors) and [Open Collective](https://opencollective.com/tauri).

## License

Code: (c) 2015 - Present - The Tauri Programme within The Commons Conservancy.

MIT or MIT/Apache 2.0 where applicable.
