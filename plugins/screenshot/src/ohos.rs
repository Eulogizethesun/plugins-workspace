// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

use crate::{error::Error, CapturedImageDto, Result, RgbaDto};

use base64::Engine as _;
use openharmony_ability_plugin_webview::{
    WebviewCaptureResponse, WebviewClient, WebviewPickColorResponse,
};

/// Builds a `WebviewClient` bound to the process-wide OHOS app.
///
/// The `APP` mutex guard is fully dropped before this returns (the client holds its
/// own `BridgeRuntime` clone), so callers may `.await` freely — the `!Send` guard
/// never crosses an await point.
fn client() -> Result<WebviewClient> {
    let guard = tauri::ohos::APP
        .lock()
        .map_err(|_| Error::Screenshot("OHOS APP mutex poisoned".to_string()))?;
    let app = guard
        .as_ref()
        .ok_or_else(|| Error::Screenshot("OHOS APP not initialized".to_string()))?;
    WebviewClient::new(app).map_err(|e| Error::Screenshot(e.reason.to_string()))
}

/// Maps a bridge rejection reason to the frontend-facing error string.
///
/// Mirrors the classification the former `openharmony-ability-plugin-screenshot`
/// facade applied: an unknown controller id and a snapshot that could not be
/// produced (retries exhausted / timeout) become stable short strings, anything
/// else keeps the original message.
fn map_reason(reason: &str) -> Error {
    let lower = reason.to_ascii_lowercase();
    if reason.contains("Unknown WebView controller") {
        Error::Screenshot("unknown webview".to_string())
    } else if lower.contains("webpagesnapshot") || lower.contains("timed out") {
        Error::Screenshot("snapshot unavailable".to_string())
    } else {
        Error::Screenshot(reason.to_string())
    }
}

fn map_response(response: WebviewCaptureResponse) -> CapturedImageDto {
    CapturedImageDto {
        png_base64: base64::engine::general_purpose::STANDARD.encode(response.png.as_ref()),
        width: response.width,
        height: response.height,
    }
}

fn map_color(color: WebviewPickColorResponse) -> RgbaDto {
    RgbaDto {
        r: color.r,
        g: color.g,
        b: color.b,
        a: color.a,
    }
}

/// Captures the calling webview as a base64 PNG with its pixel dimensions.
///
/// The webview is injected by the Tauri command system (the caller); its label is the
/// bridge webview id, so JS never needs to pass an identifier.
#[tauri::command]
pub async fn capture_webview<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
) -> Result<CapturedImageDto> {
    let client = client()?;
    client
        .handle(webview.label())
        .capture_webview()
        .await
        .map(map_response)
        .map_err(|e| map_reason(&e.reason))
}

/// Reads the color of the pixel at snapshot coordinates (`x`, `y`) from the calling
/// webview. Out-of-bounds coordinates reject with a structured error.
#[tauri::command]
pub async fn pick_color<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    x: u32,
    y: u32,
) -> Result<RgbaDto> {
    let client = client()?;
    client
        .handle(webview.label())
        .pick_color(x, y)
        .await
        .map(map_color)
        .map_err(|e| map_reason(&e.reason))
}
