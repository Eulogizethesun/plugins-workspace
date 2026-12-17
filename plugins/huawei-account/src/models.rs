// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

use serde::{Deserialize, Serialize};

/// Huawei account info returned to the frontend.
///
/// Mirrors the credential fields returned by the bridge (p1) so the plugin's
/// public API stays cross-platform consistent (the desktop stub path does not see
/// openharmony-ability). On OHOS it is converted via `From`. Per p1 design D9
/// (option A), the login flow only populates
/// `open_id`/`union_id`/`authorization_code`/`id_token` (when the provider
/// returns one); `uid`/`display_name`/`avatar_uri` are empty and
/// `access_token` is `None`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountInfo {
    pub uid: String,
    pub open_id: String,
    pub union_id: String,
    pub display_name: String,
    pub avatar_uri: String,
    pub authorization_code: String,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
}

#[cfg(target_env = "ohos")]
impl From<openharmony_ability_plugin_account::AccountLoginResponse> for AccountInfo {
    fn from(a: openharmony_ability_plugin_account::AccountLoginResponse) -> Self {
        AccountInfo {
            uid: String::new(),
            open_id: a.open_id,
            union_id: a.union_id,
            display_name: String::new(),
            avatar_uri: String::new(),
            authorization_code: a.authorization_code,
            access_token: None,
            id_token: a.id_token,
        }
    }
}
