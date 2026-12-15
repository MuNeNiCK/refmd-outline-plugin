//! Plugin configuration, URL normalization, per-workspace sync state, and
//! per-document Outline link metadata.

use std::collections::{BTreeMap, BTreeSet};

use refmd_plugin_sdk::Error;
use refmd_plugin_sdk::host::DataPlace;
use serde::{Deserialize, Serialize};

use crate::host_bridge::{HostApi, data_get, data_set, settings_get, settings_set};

pub const DEFAULT_BASE_URL: &str = "https://app.getoutline.com";
pub const DEFAULT_TARGET_FOLDER: &str = "Outline";
pub const CREDENTIAL_KEY_DEFAULT: &str = "outline_api_token";
/// Maximum document byte size for keeping `base_text` snapshot in plugin data
/// to enable line-level 3-way merge. Larger documents still sync via SHA-256 hash.
pub const MAX_SNAPSHOT_BYTES: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    #[default]
    Bidirectional,
    PullOnly,
    PushOnly,
}

impl SyncMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bidirectional => "bidirectional",
            Self::PullOnly => "pull_only",
            Self::PushOnly => "push_only",
        }
    }

    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim() {
            "pull_only" => Self::PullOnly,
            "push_only" => Self::PushOnly,
            _ => Self::Bidirectional,
        }
    }

    pub fn allows_pull(self) -> bool {
        matches!(self, Self::Bidirectional | Self::PullOnly)
    }

    pub fn allows_push(self) -> bool {
        matches!(self, Self::Bidirectional | Self::PushOnly)
    }
}

fn default_base_url() -> String {
    DEFAULT_BASE_URL.to_owned()
}

fn default_target_folder() -> String {
    DEFAULT_TARGET_FOLDER.to_owned()
}

fn default_true() -> bool {
    true
}

/// Cached collection item for settings dropdowns.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedCollection {
    pub id: String,
    pub name: String,
}

/// Configuration persisted in device settings (and optionally mirrored into
/// workspace plugin data when configured inside a workspace).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineConfig {
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default)]
    pub collection_id: String,
    #[serde(default)]
    pub collection_name: String,
    #[serde(default = "default_target_folder")]
    pub target_folder: String,
    #[serde(default)]
    pub sync_mode: SyncMode,
    #[serde(default = "default_true")]
    pub auto_sync: bool,
    #[serde(default = "default_true")]
    pub publish_on_create: bool,
    #[serde(default)]
    pub cached_collections: Vec<CachedCollection>,
}

impl Default for OutlineConfig {
    fn default() -> Self {
        Self {
            base_url: default_base_url(),
            collection_id: String::new(),
            collection_name: String::new(),
            target_folder: default_target_folder(),
            sync_mode: SyncMode::Bidirectional,
            auto_sync: true,
            publish_on_create: true,
            cached_collections: Vec::new(),
        }
    }
}

impl OutlineConfig {
    pub fn normalized(mut self) -> Result<Self, Error> {
        self.base_url = normalize_base_url(&self.base_url)?;
        self.collection_id = self.collection_id.trim().to_owned();
        self.target_folder = normalize_folder_path(&self.target_folder);
        if !self.collection_id.is_empty() {
            if let Some(found) = self
                .cached_collections
                .iter()
                .find(|c| c.id == self.collection_id)
            {
                self.collection_name = found.name.clone();
            }
        } else {
            self.collection_name.clear();
        }
        Ok(self)
    }

    pub fn origin(&self) -> String {
        extract_origin(&self.base_url)
    }
}

/// Normalizes an Outline server URL to `https://host[:port][/subpath]` without
/// trailing `/` or `/api`.
pub fn normalize_base_url(raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_BASE_URL.to_owned());
    }
    let Some(after_scheme) = trimmed.strip_prefix("https://") else {
        return Err(Error::invalid(
            "Outline server URL must start with https://",
        ));
    };
    let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err(Error::invalid(
            "Outline server URL must have a valid host without embedded credentials",
        ));
    }

    let mut clean = trimmed.trim_end_matches('/').to_owned();
    if let Some(stripped) = clean.strip_suffix("/api") {
        clean = stripped.trim_end_matches('/').to_owned();
    }
    Ok(clean)
}

/// Extracts `https://host[:port]` from a normalized HTTPS URL.
pub fn extract_origin(url: &str) -> String {
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("https://") {
        let host_port = rest.split('/').next().unwrap_or(rest);
        if !host_port.is_empty() {
            return format!("https://{host_port}");
        }
    }
    DEFAULT_BASE_URL.to_owned()
}

/// Normalizes a workspace folder path (`" /Outline/Engineering/ "` -> `"Outline/Engineering"`).
pub fn normalize_folder_path(path: &str) -> String {
    path.split('/')
        .map(str::trim)
        .filter(|segment| !segment.is_empty() && *segment != "." && *segment != "..")
        .collect::<Vec<_>>()
        .join("/")
}

/// Link record for one synchronized pair `(RefMD document, Outline document)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedDocRecord {
    pub refmd_id: String,
    pub outline_id: String,
    #[serde(default)]
    pub outline_url: String,
    #[serde(default)]
    pub collection_id: String,
    #[serde(default)]
    pub parent_outline_id: Option<String>,
    #[serde(default)]
    pub last_revision: u64,
    #[serde(default)]
    pub last_updated_at: String,
    pub base_title: String,
    pub base_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_text: Option<String>,
}

impl SyncedDocRecord {
    pub fn snapshot_text(text: &str) -> Option<String> {
        if text.len() <= MAX_SNAPSHOT_BYTES {
            Some(text.to_owned())
        } else {
            None
        }
    }
}

/// Per-document metadata stored in `DataPlace::Document(doc_id)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentLinkMeta {
    pub outline_id: String,
    #[serde(default)]
    pub outline_url: String,
    #[serde(default)]
    pub collection_id: String,
    #[serde(default)]
    pub last_revision: u64,
    #[serde(default)]
    pub base_title: String,
    #[serde(default)]
    pub base_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_text: Option<String>,
}

/// Persistent sync state stored in `DataPlace::Workspace(workspace_id)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSyncState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<OutlineConfig>,
    /// Keyed by Outline document UUID (`outline_id`).
    #[serde(default)]
    pub records_by_outline: BTreeMap<String, SyncedDocRecord>,
    /// RefMD document IDs excluded after remote deletion or explicit unlink.
    #[serde(default)]
    pub excluded_refmd_ids: BTreeSet<String>,
    /// Outline document IDs excluded after explicit unlink so auto-sync doesn't re-import them.
    #[serde(default)]
    pub excluded_outline_ids: BTreeSet<String>,
    #[serde(default)]
    pub last_sync_ms: u64,
}

impl WorkspaceSyncState {
    pub fn find_by_refmd_id(&self, refmd_id: &str) -> Option<&SyncedDocRecord> {
        self.records_by_outline
            .values()
            .find(|rec| rec.refmd_id == refmd_id)
    }

    pub fn remove_by_refmd_id(&mut self, refmd_id: &str) -> Option<SyncedDocRecord> {
        let key = self
            .records_by_outline
            .iter()
            .find(|(_, rec)| rec.refmd_id == refmd_id)
            .map(|(k, _)| k.clone())?;
        self.records_by_outline.remove(&key)
    }
}

pub fn load_effective_config<H: HostApi>(
    host: &H,
    workspace: Option<&str>,
) -> Result<OutlineConfig, Error> {
    let device_cfg = settings_get::<H, OutlineConfig>(host)?.unwrap_or_default();
    if let Some(ws) = workspace
        && !ws.is_empty()
        && let Ok(Some(ws_state)) =
            data_get::<H, WorkspaceSyncState>(host, &DataPlace::Workspace(ws.to_owned()))
        && let Some(mut ws_cfg) = ws_state.config
    {
        if ws_cfg.cached_collections.is_empty() && !device_cfg.cached_collections.is_empty() {
            ws_cfg.cached_collections = device_cfg.cached_collections;
        }
        return ws_cfg.normalized();
    }
    device_cfg.normalized()
}

pub fn save_effective_config<H: HostApi>(
    host: &H,
    workspace: Option<&str>,
    config: &OutlineConfig,
) -> Result<OutlineConfig, Error> {
    let clean = config.clone().normalized()?;
    settings_set(host, &clean)?;
    if let Some(ws) = workspace
        && !ws.is_empty()
    {
        let place = DataPlace::Workspace(ws.to_owned());
        if let Ok(existing) = data_get::<H, WorkspaceSyncState>(host, &place) {
            let mut state = existing.unwrap_or_default();
            state.config = Some(clean.clone());
            let _ = data_set(host, &place, &state);
        }
    }
    Ok(clean)
}

pub fn load_workspace_state<H: HostApi>(
    host: &H,
    workspace: &str,
) -> Result<WorkspaceSyncState, Error> {
    Ok(
        data_get::<H, WorkspaceSyncState>(host, &DataPlace::Workspace(workspace.to_owned()))?
            .unwrap_or_default(),
    )
}

pub fn save_workspace_state<H: HostApi>(
    host: &H,
    workspace: &str,
    state: &WorkspaceSyncState,
) -> Result<(), Error> {
    data_set(host, &DataPlace::Workspace(workspace.to_owned()), state)
}

pub fn load_api_token<H: HostApi>(host: &H) -> Result<Option<String>, Error> {
    Ok(host
        .credential_get(CREDENTIAL_KEY_DEFAULT)?
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty()))
}

pub fn save_api_token<H: HostApi>(host: &H, token: Option<&str>) -> Result<(), Error> {
    let cleaned = token.map(str::trim).filter(|s| !s.is_empty());
    host.credential_set(CREDENTIAL_KEY_DEFAULT, cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_outline_urls_and_extracts_origin() {
        assert_eq!(
            normalize_base_url("https://app.getoutline.com/api/").unwrap(),
            "https://app.getoutline.com"
        );
        assert_eq!(
            normalize_base_url("https://wiki.example.com:8443/outline/api").unwrap(),
            "https://wiki.example.com:8443/outline"
        );
        assert_eq!(
            extract_origin("https://wiki.example.com:8443/outline"),
            "https://wiki.example.com:8443"
        );
        assert!(normalize_base_url("http://insecure.example.com").is_err());
        assert!(normalize_base_url("https://user:pass@wiki.example.com").is_err());
    }

    #[test]
    fn normalizes_folder_paths() {
        assert_eq!(
            normalize_folder_path(" /Outline//Team Docs/ "),
            "Outline/Team Docs"
        );
        assert_eq!(normalize_folder_path("/"), "");
    }
}
