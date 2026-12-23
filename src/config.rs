//! Plugin configuration, URL normalization, per-workspace sync state, and
//! per-document Outline link metadata.

use std::collections::{BTreeMap, BTreeSet};

use refmd_sdk::Error;
use refmd_sdk::host::DataPlace;
use serde::{Deserialize, Serialize};

use crate::host_bridge::{HostApi, data_get, data_set, settings_set};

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

/// Cached collection item for the settings dropdown.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedCollection {
    pub id: String,
    pub name: String,
}

/// Per-workspace Outline synchronization configuration.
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
}

/// Device-local fallback settings envelope keyed by workspace ID so settings
/// still persist reliably even before workspace data permissions are granted
/// or when opened without a workspace parameter.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct StoredSettingsEnvelope {
    #[serde(default)]
    by_workspace: BTreeMap<String, OutlineConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default: Option<OutlineConfig>,
}

fn load_settings_envelope<H: HostApi>(host: &H) -> Result<StoredSettingsEnvelope, Error> {
    let raw = host.settings_get_raw()?;
    if raw.is_null() {
        return Ok(StoredSettingsEnvelope::default());
    }
    if raw.get("by_workspace").is_some() || raw.get("default").is_some() {
        return serde_json::from_value(raw).map_err(|e| Error::failed(e.to_string()));
    }
    // Migrate legacy v0.1.0 / v0.1.1 flat `OutlineConfig` stored directly in settings.
    if let Ok(legacy) = serde_json::from_value::<OutlineConfig>(raw) {
        return Ok(StoredSettingsEnvelope {
            by_workspace: BTreeMap::new(),
            default: Some(legacy),
        });
    }
    Ok(StoredSettingsEnvelope::default())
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

/// Trims whitespace and strips an accidental leading `Bearer ` prefix from an
/// Outline API key.
pub fn sanitize_api_token(raw: &str) -> Option<String> {
    let mut token = raw.trim();
    if token.eq_ignore_ascii_case("bearer") {
        return None;
    }
    if token.len() >= 7 && token[..7].eq_ignore_ascii_case("bearer ") {
        token = token[7..].trim();
    }
    if token.is_empty() {
        None
    } else {
        Some(token.to_owned())
    }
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
    /// Legacy v0.1.8 fields — kept for backward-compatible deserialization only;
    /// new writes store attachment maps per-document in `DocumentLinkMeta` to keep
    /// `WorkspaceSyncState` tiny and fast.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub imported_attachments: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub skipped_attachments: BTreeSet<String>,
    /// True once all Outline images referenced by this document's current
    /// revision have been imported or permanently skipped.
    #[serde(default)]
    pub images_done: bool,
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
    /// Maps Outline attachment UUID -> RefMD local attachment URL for this document.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub imported_attachments: BTreeMap<String, String>,
    /// Outline attachment UUIDs permanently skipped for this document.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub skipped_attachments: BTreeSet<String>,
}

/// Persistent sync state stored in `DataPlace::Workspace(workspace_id)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSyncState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<OutlineConfig>,
    /// Keyed by Outline document UUID (`outline_id`).
    #[serde(default)]
    pub records_by_outline: BTreeMap<String, SyncedDocRecord>,
    /// RefMD document IDs excluded after remote deletion.
    #[serde(default)]
    pub excluded_refmd_ids: BTreeSet<String>,
    /// Outline document IDs excluded after local deletion so auto-sync doesn't re-import them.
    #[serde(default)]
    pub excluded_outline_ids: BTreeSet<String>,
    #[serde(default)]
    pub last_sync_ms: u64,
    /// Total active Outline documents observed in the target collection during the most recent sync.
    #[serde(default)]
    pub last_remote_total: usize,
}

/// Loads configuration strictly from local plugin settings (skipping the
/// `DataPlace::Workspace` read when the caller already loaded `WorkspaceSyncState`).
pub fn load_config_from_settings<H: HostApi>(
    host: &H,
    workspace: Option<&str>,
) -> Result<OutlineConfig, Error> {
    let env = load_settings_envelope(host)?;
    if let Some(ws) = workspace.filter(|s| !s.is_empty())
        && let Some(cfg) = env.by_workspace.get(ws)
    {
        return cfg.clone().normalized();
    }
    if let Some(cfg) = env.default {
        return cfg.normalized();
    }
    OutlineConfig::default().normalized()
}

/// Loads configuration for `workspace` (if provided).
///
/// Priority when `workspace` is `Some(ws)`:
/// 1. `DataPlace::Workspace(ws)` (`ws_state.config`) — shared per-workspace config.
/// 2. `settings.by_workspace[ws]` — device-local cache if workspace data is not yet writable.
/// 3. `settings.default` — legacy v0.1.0 / v0.1.1 fallback.
pub fn load_config<H: HostApi>(host: &H, workspace: Option<&str>) -> Result<OutlineConfig, Error> {
    let env = load_settings_envelope(host)?;
    if let Some(ws) = workspace.filter(|s| !s.is_empty()) {
        if let Ok(Some(ws_state)) =
            data_get::<H, WorkspaceSyncState>(host, &DataPlace::Workspace(ws.to_owned()))
            && let Some(ws_cfg) = ws_state.config
        {
            return ws_cfg.normalized();
        }
        if let Some(cfg) = env.by_workspace.get(ws) {
            return cfg.clone().normalized();
        }
        if let Some(cfg) = env.default {
            return cfg.normalized();
        }
        return OutlineConfig::default().normalized();
    }

    if let Some(cfg) = env.default {
        return cfg.normalized();
    }
    OutlineConfig::default().normalized()
}

/// Lists workspace IDs explicitly configured in device settings (`by_workspace`),
/// avoiding global `documents_list(None)` / `folders_list(None)` scans during `auto-sync`.
pub fn list_configured_workspaces<H: HostApi>(host: &H) -> Vec<String> {
    load_settings_envelope(host)
        .map(|env| env.by_workspace.into_keys().collect())
        .unwrap_or_default()
}

/// Loads configuration strictly configured for `workspace` (used by background
/// `auto-sync` so unconfigured workspaces are never touched).
pub fn load_workspace_configured<H: HostApi>(
    host: &H,
    workspace: &str,
) -> Result<Option<OutlineConfig>, Error> {
    if workspace.is_empty() {
        return Ok(None);
    }
    if let Ok(Some(ws_state)) =
        data_get::<H, WorkspaceSyncState>(host, &DataPlace::Workspace(workspace.to_owned()))
        && let Some(ws_cfg) = ws_state.config
    {
        return Ok(Some(ws_cfg.normalized()?));
    }
    let env = load_settings_envelope(host)?;
    if let Some(cfg) = env.by_workspace.get(workspace) {
        return Ok(Some(cfg.clone().normalized()?));
    }
    Ok(None)
}

/// Normalizes and persists `config` for `workspace`.
///
/// Writes to `DataPlace::Workspace(ws)` when `workspace` is known and permitted,
/// and always persists to device `settings` (`by_workspace[ws]` or `default`) so
/// edits survive even before workspace permissions are granted.
pub fn save_config<H: HostApi>(
    host: &H,
    workspace: Option<&str>,
    config: &OutlineConfig,
) -> Result<OutlineConfig, Error> {
    let clean = config.clone().normalized()?;
    let mut env = load_settings_envelope(host).unwrap_or_default();

    if let Some(ws) = workspace.filter(|s| !s.is_empty()) {
        env.by_workspace.insert(ws.to_owned(), clean.clone());
        let place = DataPlace::Workspace(ws.to_owned());
        if let Ok(existing) = data_get::<H, WorkspaceSyncState>(host, &place) {
            let mut state = existing.unwrap_or_default();
            state.config = Some(clean.clone());
            let _ = data_set(host, &place, &state);
        }
    } else {
        env.default = Some(clean.clone());
    }

    settings_set(host, &env)?;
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

fn workspace_credential_key(workspace: &str) -> String {
    format!("{CREDENTIAL_KEY_DEFAULT}:{workspace}")
}

/// Loads the Outline API token for `workspace` (falling back to the legacy
/// unscoped key when upgrading from v0.1.0 / v0.1.1).
pub fn load_api_token<H: HostApi>(
    host: &H,
    workspace: Option<&str>,
) -> Result<Option<String>, Error> {
    if let Some(ws) = workspace.filter(|s| !s.is_empty())
        && let Some(tok) = host
            .credential_get(&workspace_credential_key(ws))?
            .and_then(|s| sanitize_api_token(&s))
    {
        return Ok(Some(tok));
    }
    Ok(host
        .credential_get(CREDENTIAL_KEY_DEFAULT)?
        .and_then(|s| sanitize_api_token(&s)))
}

/// Saves or clears the Outline API token for `workspace` on this device.
pub fn save_api_token<H: HostApi>(
    host: &H,
    workspace: Option<&str>,
    token: Option<&str>,
) -> Result<(), Error> {
    let cleaned = token.and_then(sanitize_api_token);
    if let Some(ws) = workspace.filter(|s| !s.is_empty()) {
        host.credential_set(&workspace_credential_key(ws), cleaned.as_deref())?;
        if cleaned.is_none() {
            // Also clear legacy unscoped fallback so "Forget API key" fully clears state.
            let _ = host.credential_set(CREDENTIAL_KEY_DEFAULT, None);
        }
        return Ok(());
    }
    host.credential_set(CREDENTIAL_KEY_DEFAULT, cleaned.as_deref())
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

    #[test]
    fn sanitizes_api_tokens() {
        assert_eq!(
            sanitize_api_token("  ol_api_12345  ").as_deref(),
            Some("ol_api_12345")
        );
        assert_eq!(
            sanitize_api_token("Bearer ol_api_12345").as_deref(),
            Some("ol_api_12345")
        );
        assert_eq!(
            sanitize_api_token("  bearer   ol_api_12345 ").as_deref(),
            Some("ol_api_12345")
        );
        assert_eq!(sanitize_api_token("   "), None);
        assert_eq!(sanitize_api_token("Bearer   "), None);
    }
}
