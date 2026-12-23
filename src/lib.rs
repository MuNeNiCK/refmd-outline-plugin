//! Outline Wiki collection synchronization plugin for RefMD (`me.munenick.outline`).

pub mod config;
pub mod host_bridge;
pub mod images;
pub mod merge;
pub mod outline;
pub mod sync;

use std::collections::BTreeMap;

use refmd_sdk::host::ViewAnswer;
use refmd_sdk::{Error, Plugin, view_key};
use serde_json::{Value, json};

use crate::config::{
    CachedCollection, OutlineConfig, SyncMode, list_configured_workspaces, load_api_token,
    load_config, load_workspace_configured, load_workspace_state, normalize_base_url,
    normalize_folder_path, sanitize_api_token, save_api_token, save_config, save_workspace_state,
};
use crate::host_bridge::{HostApi, SdkHost};
use crate::outline::{CollectionSnapshot, OutlineClient};
use crate::sync::{synchronize_workspace_with_cache, synchronize_workspace_with_options};

refmd_sdk::manifest!(include_str!("../manifest.json"));

refmd_sdk::locales! {
    "en" => include_str!("../locales/en.json"),
    "ja" => include_str!("../locales/ja.json"),
}

refmd_sdk::templates! {
    "settings" => include_str!("../templates/settings.html"),
}

refmd_sdk::style!(include_str!("../style.css"));

refmd_sdk::plugin!(crate::OutlinePlugin);

#[derive(Clone, Debug, Default)]
struct SettingsDraft {
    workspace: Option<String>,
    config: OutlineConfig,
    saved_base_url: String,
    pending_token: String,
    status_message: String,
    status_kind: String,
    continuing: bool,
    continue_until_ms: u64,
    synced_count: usize,
    remote_total: usize,
    remaining_images: usize,
}

#[derive(Default)]
pub struct OutlinePlugin {
    language: String,
    active_workspace: Option<String>,
    settings_views: BTreeMap<String, SettingsDraft>,
    /// Cached remote collection snapshot reused across automatic continuation
    /// chunks so chunk 2..N don't re-fetch `collections.documents`/`documents.list`
    /// or rescan all already-synced documents from the beginning.
    cached_snapshot: Option<(String, String, CollectionSnapshot)>,
    command_continuing: bool,
    stop_requested: bool,
}

impl Plugin for OutlinePlugin {
    fn handle(&mut self, method: &str, params: Value) -> Result<Value, Error> {
        self.handle_with_host(&SdkHost, method, params)
    }
}

impl OutlinePlugin {
    fn lang(&self) -> &str {
        if self.language.is_empty() {
            "en"
        } else {
            &self.language
        }
    }

    pub fn handle_with_host<H: HostApi>(
        &mut self,
        host: &H,
        method: &str,
        params: Value,
    ) -> Result<Value, Error> {
        if let Some(lang) = params["language"].as_str().filter(|s| !s.is_empty()) {
            self.language = lang.to_owned();
        }
        if let Some(ws) = params["workspace"].as_str().filter(|s| !s.is_empty()) {
            self.active_workspace = Some(ws.to_owned());
        }

        match method {
            "plugin.activate" => Ok(Value::Null),
            "command.run" => self.handle_command(host, &params),
            "view.open" => self.handle_view_open(host, &params),
            "view.event" => self.handle_view_event(host, &params),
            "view.theme" => self.handle_view_theme(host, &params),
            "view.close" => {
                let key = view_key(&params);
                self.settings_views.remove(&key);
                if !self.command_continuing && !self.settings_views.values().any(|d| d.continuing) {
                    self.cached_snapshot = None;
                }
                Ok(Value::Null)
            }
            "task.run" if params["task"] == "auto-sync" => self.handle_auto_sync_task(host),
            _ => Err(Error::new("not_found", method)),
        }
    }

    fn resolve_workspace<H: HostApi>(&self, host: &H, params: &Value) -> Option<String> {
        if let Some(ws) = params["workspace"].as_str().filter(|s| !s.is_empty()) {
            return Some(ws.to_owned());
        }
        if let Some(doc_id) = params["document"].as_str().filter(|s| !s.is_empty())
            && let Ok(doc) = host.document_get(doc_id)
            && !doc.workspace.is_empty()
        {
            return Some(doc.workspace);
        }
        if let Some(ws) = self.active_workspace.as_ref().filter(|s| !s.is_empty()) {
            return Some(ws.clone());
        }
        host.documents_list(None)
            .ok()
            .and_then(|docs| docs.into_iter().next().map(|d| d.workspace))
            .or_else(|| {
                host.folders_list(None)
                    .ok()
                    .and_then(|folders| folders.into_iter().next().map(|f| f.workspace))
            })
    }

    fn client_for<'a, H: HostApi>(
        &self,
        host: &'a H,
        workspace: Option<&str>,
        config: &OutlineConfig,
        override_token: Option<&str>,
    ) -> Result<OutlineClient<'a, H>, Error> {
        let token = match override_token.and_then(sanitize_api_token) {
            Some(tok) => tok,
            None => load_api_token(host, workspace)?
                .ok_or_else(|| Error::invalid(locale::t(self.lang(), "error.missing_token")))?,
        };
        Ok(OutlineClient::new(host, config.base_url.clone(), token))
    }

    fn notify_best_effort<H: HostApi>(&self, host: &H, body: &str) {
        let title = locale::t(self.lang(), "notify.title");
        let _ = host.notify(&title, body);
    }

    fn handle_command<H: HostApi>(&mut self, host: &H, params: &Value) -> Result<Value, Error> {
        let cmd = params["command"].as_str().unwrap_or_default();
        if cmd != "sync-now" {
            return Err(Error::new("not_found", cmd));
        }

        if self.stop_requested && self.command_continuing {
            self.stop_requested = false;
            self.command_continuing = false;
            self.cached_snapshot = None;
            return Ok(Value::Null);
        }
        self.stop_requested = false;

        let ws = self
            .resolve_workspace(host, params)
            .ok_or_else(|| Error::invalid(locale::t(self.lang(), "error.missing_workspace")))?;
        let cfg = load_config(host, Some(&ws))?;
        if cfg.collection_id.trim().is_empty() {
            let msg = locale::t(self.lang(), "error.missing_collection");
            self.notify_best_effort(host, &msg);
            return Err(Error::invalid(msg));
        }
        let client = self.client_for(host, Some(&ws), &cfg, None)?;
        let is_continuation = self.command_continuing;
        let mut cache = self.take_cached_snapshot(&ws, &cfg.collection_id, is_continuation);
        let summary = match synchronize_workspace_with_cache(
            host,
            &client,
            &ws,
            &cfg,
            self.lang(),
            &mut cache,
            is_continuation,
        ) {
            Ok(s) => s,
            Err(err) => {
                self.command_continuing = false;
                self.cached_snapshot = None;
                return Err(err);
            }
        };
        if summary.should_continue() {
            self.command_continuing = true;
            if let Some(snap) = cache {
                self.cached_snapshot = Some((ws, cfg.collection_id, snap));
            }
            let delay_ms = summary.continue_delay_ms.max(100);
            return Ok(json!({ "continue": true, "delay_ms": delay_ms }));
        }
        self.command_continuing = false;
        self.cached_snapshot = None;
        let msg = self.format_sync_summary(&summary);
        self.notify_best_effort(host, &msg);
        Ok(Value::Null)
    }

    fn take_cached_snapshot(
        &mut self,
        workspace: &str,
        collection_id: &str,
        is_continuation: bool,
    ) -> Option<CollectionSnapshot> {
        if !is_continuation {
            self.cached_snapshot = None;
            return None;
        }
        let matches = self
            .cached_snapshot
            .as_ref()
            .is_some_and(|(w, c, _)| w == workspace && c == collection_id);
        if matches {
            self.cached_snapshot.take().map(|(_, _, snap)| snap)
        } else {
            self.cached_snapshot = None;
            None
        }
    }

    fn handle_view_open<H: HostApi>(&mut self, host: &H, params: &Value) -> Result<Value, Error> {
        let key = view_key(params);
        let view_name = params["view"].as_str().unwrap_or_default();
        let place = params["place"].as_str().unwrap_or_default();

        if place == "settings" || view_name == "settings" {
            let workspace = self.resolve_workspace(host, params);
            // Single `DataPlace::Workspace` read for both config and status counts.
            let ws_state = workspace
                .as_deref()
                .filter(|s| !s.is_empty())
                .and_then(|ws| load_workspace_state(host, ws).ok());
            let cfg = match ws_state.as_ref().and_then(|st| st.config.clone()) {
                Some(ws_cfg) => ws_cfg.normalized()?,
                None => crate::config::load_config_from_settings(host, workspace.as_deref())?,
            };
            let saved_base_url = cfg.base_url.clone();
            let (synced_count, remote_total) = ws_state
                .map(|st| {
                    let col_id = cfg.collection_id.trim();
                    let synced = st
                        .records_by_outline
                        .values()
                        .filter(|r| {
                            col_id.is_empty()
                                || r.collection_id.is_empty()
                                || r.collection_id == col_id
                        })
                        .count();
                    let total = st.last_remote_total.max(synced);
                    (synced, total)
                })
                .unwrap_or((0, 0));
            let draft = SettingsDraft {
                workspace,
                config: cfg,
                saved_base_url,
                synced_count,
                remote_total,
                ..SettingsDraft::default()
            };
            self.settings_views.insert(key.clone(), draft);
            return self.render_settings_view(host, &key);
        }

        Err(Error::new("not_found", view_name))
    }

    fn handle_view_theme<H: HostApi>(&mut self, host: &H, params: &Value) -> Result<Value, Error> {
        let key = view_key(params);
        if self.settings_views.contains_key(&key) {
            return self.render_settings_view(host, &key);
        }
        Ok(Value::Null)
    }

    fn handle_view_event<H: HostApi>(&mut self, host: &H, params: &Value) -> Result<Value, Error> {
        let key = view_key(params);
        let view_name = params["view"].as_str().unwrap_or_default();

        if view_name == "settings" || self.settings_views.contains_key(&key) {
            let resolved_ws = self.resolve_workspace(host, params);
            if !self.settings_views.contains_key(&key) {
                let cfg = load_config(host, resolved_ws.as_deref())?;
                let saved_base_url = cfg.base_url.clone();
                self.settings_views.insert(
                    key.clone(),
                    SettingsDraft {
                        workspace: resolved_ws,
                        config: cfg,
                        saved_base_url,
                        ..SettingsDraft::default()
                    },
                );
            } else if let Some(ws) = resolved_ws
                && let Some(draft) = self.settings_views.get_mut(&key)
                && draft.workspace.is_none()
            {
                draft.workspace = Some(ws);
            }
            self.apply_settings_event(host, &key, &params["event"]);
            return self.render_settings_view(host, &key);
        }

        Err(Error::new("not_found", view_name))
    }

    /// Persists the current draft config (and pending API token if present).
    /// Always saves `OutlineConfig` first so URL/folder/mode changes are never
    /// lost if `credentials` is not yet granted.
    fn persist_draft<H: HostApi>(
        host: &H,
        draft: &mut SettingsDraft,
    ) -> Result<Option<String>, Error> {
        let clean_url = normalize_base_url(&draft.config.base_url)?;
        if !draft.saved_base_url.is_empty() && clean_url != draft.saved_base_url {
            draft.config.cached_collections.clear();
        }
        draft.config.base_url = clean_url;
        let saved = save_config(host, draft.workspace.as_deref(), &draft.config)?;
        draft.saved_base_url = saved.base_url.clone();
        draft.config = saved;

        let mut persisted_token = None;
        if let Some(tok) = sanitize_api_token(&draft.pending_token) {
            save_api_token(host, draft.workspace.as_deref(), Some(&tok))?;
            draft.pending_token.clear();
            persisted_token = Some(tok);
        }
        Ok(persisted_token)
    }

    fn apply_settings_event<H: HostApi>(&mut self, host: &H, key: &str, event: &Value) {
        let lang = self.lang().to_owned();
        let Some(mut draft) = self.settings_views.get(key).cloned() else {
            return;
        };

        // 1. Merge changed form fields from `event.fields` and `event.target` + `event.value`.
        if let Some(fields) = event["fields"].as_object() {
            merge_fields_into_draft(&mut draft, fields);
        }
        let target = event["target"].as_str().unwrap_or_default();
        let event_type = event["type"].as_str().unwrap_or_default();
        if event_type == "change" || event_type == "input" {
            let mut single = serde_json::Map::new();
            single.insert(target.to_owned(), event["value"].clone());
            merge_fields_into_draft(&mut draft, &single);
        }

        // 2. Handle button actions vs field changes.
        match target {
            "btn-forget-token" if event_type == "click" => {
                draft.pending_token.clear();
                match save_api_token(host, draft.workspace.as_deref(), None) {
                    Ok(()) => {
                        draft.status_kind = "ok".to_owned();
                        draft.status_message = locale::t(&lang, "settings.token_cleared");
                    }
                    Err(err) => {
                        draft.status_kind = "err".to_owned();
                        draft.status_message = err.message;
                    }
                }
            }
            "btn-connect" if event_type == "click" => {
                let typed_token = match Self::persist_draft(host, &mut draft) {
                    Ok(tok) => tok,
                    Err(err) => {
                        draft.status_kind = "err".to_owned();
                        draft.status_message = err.message;
                        self.settings_views.insert(key.to_owned(), draft);
                        return;
                    }
                };

                match self.run_connect_and_load_collections(
                    host,
                    draft.workspace.as_deref(),
                    &draft.config,
                    typed_token.as_deref(),
                ) {
                    Ok((auth, cols)) => {
                        let count = cols.len().to_string();
                        draft.config.cached_collections = cols;
                        if draft.config.collection_id.is_empty()
                            && draft.config.cached_collections.len() == 1
                        {
                            draft.config.collection_id =
                                draft.config.cached_collections[0].id.clone();
                            draft.config.collection_name =
                                draft.config.cached_collections[0].name.clone();
                        }
                        if let Ok(saved) =
                            save_config(host, draft.workspace.as_deref(), &draft.config)
                        {
                            draft.saved_base_url = saved.base_url.clone();
                            draft.config = saved;
                        }
                        draft.status_kind = "ok".to_owned();
                        draft.status_message = locale::t_with(
                            &lang,
                            "settings.connected_as",
                            &[
                                ("team", &auth.team_name),
                                ("user", &auth.user_name),
                                ("count", &count),
                            ],
                        );
                    }
                    Err(err) => {
                        draft.status_kind = "err".to_owned();
                        draft.status_message = err.message;
                    }
                }
            }
            "btn-save-settings" if event_type == "click" => {
                match Self::persist_draft(host, &mut draft) {
                    Ok(_) => {
                        draft.status_kind = "ok".to_owned();
                        draft.status_message = locale::t(&lang, "settings.saved_ok");
                    }
                    Err(err) => {
                        draft.status_kind = "err".to_owned();
                        draft.status_message = err.message;
                    }
                }
            }
            "btn-reset-state" if event_type == "click" => {
                let res = (|| -> Result<(), Error> {
                    let ws = draft
                        .workspace
                        .clone()
                        .or_else(|| self.resolve_workspace(host, &Value::Null))
                        .ok_or_else(|| {
                            Error::invalid(locale::t(&lang, "error.missing_workspace"))
                        })?;
                    let mut st = load_workspace_state(host, &ws)?;
                    st.records_by_outline.clear();
                    st.excluded_outline_ids.clear();
                    st.excluded_refmd_ids.clear();
                    st.last_sync_ms = 0;
                    st.last_remote_total = 0;
                    save_workspace_state(host, &ws, &st)?;
                    Ok(())
                })();
                match res {
                    Ok(()) => {
                        draft.continuing = false;
                        draft.continue_until_ms = 0;
                        draft.synced_count = 0;
                        draft.remote_total = 0;
                        draft.remaining_images = 0;
                        if self.command_continuing {
                            self.stop_requested = true;
                        }
                        self.cached_snapshot = None;
                        draft.status_kind = "ok".to_owned();
                        draft.status_message = locale::t(&lang, "settings.state_reset");
                    }
                    Err(err) => {
                        draft.status_kind = "err".to_owned();
                        draft.status_message = err.message;
                    }
                }
            }
            "btn-stop-sync" if event_type == "click" => {
                draft.continuing = false;
                draft.continue_until_ms = 0;
                if self.command_continuing {
                    self.stop_requested = true;
                }
                self.cached_snapshot = None;
                draft.status_kind = "ok".to_owned();
                draft.status_message = locale::t(&lang, "settings.sync_stopped");
            }
            "btn-sync-now" if event_type == "click" => {
                self.stop_requested = false;
                self.run_settings_sync_chunk(host, &mut draft, &lang, false);
            }
            "sync-continue" if event_type == "end" && draft.continuing => {
                self.run_settings_sync_chunk(host, &mut draft, &lang, true);
            }
            _ if event_type == "change" => {
                if let Err(err) = Self::persist_draft(host, &mut draft) {
                    draft.status_kind = "err".to_owned();
                    draft.status_message = err.message;
                } else if !draft.continuing {
                    draft.status_kind.clear();
                    draft.status_message.clear();
                }
            }
            _ => {}
        }
        self.settings_views.insert(key.to_owned(), draft);
    }

    fn run_settings_sync_chunk<H: HostApi>(
        &mut self,
        host: &H,
        draft: &mut SettingsDraft,
        lang: &str,
        is_continuation: bool,
    ) {
        let mut cache = None;
        let mut resolved_ws = String::new();
        let res = (|| -> Result<sync::SyncSummary, Error> {
            let typed_token = Self::persist_draft(host, draft)?;
            if draft.config.collection_id.trim().is_empty() {
                return Err(Error::invalid(locale::t(lang, "error.missing_collection")));
            }
            let ws = draft
                .workspace
                .clone()
                .or_else(|| self.resolve_workspace(host, &Value::Null))
                .ok_or_else(|| Error::invalid(locale::t(lang, "error.missing_workspace")))?;
            resolved_ws = ws.clone();
            cache = self.take_cached_snapshot(&ws, &draft.config.collection_id, is_continuation);
            let client = self.client_for(host, Some(&ws), &draft.config, typed_token.as_deref())?;
            synchronize_workspace_with_cache(
                host,
                &client,
                &ws,
                &draft.config,
                lang,
                &mut cache,
                is_continuation,
            )
        })();
        match res {
            Ok(summary) => {
                let msg = self.format_sync_summary(&summary);
                draft.synced_count = summary.synced_total;
                draft.remote_total = summary.remote_total.max(summary.synced_total);
                draft.remaining_images = summary.remaining_images;
                if summary.should_continue() {
                    draft.continuing = true;
                    let delay_ms = summary.continue_delay_ms.max(500);
                    // Strictly monotonic `until` so RefMD's `fired_timers` set
                    // never collides with the previous chunk's timer key.
                    draft.continue_until_ms = host
                        .time_now()
                        .unwrap_or(0)
                        .saturating_add(delay_ms)
                        .max(draft.continue_until_ms.saturating_add(1));
                    if let Some(snap) = cache {
                        self.cached_snapshot =
                            Some((resolved_ws, draft.config.collection_id.clone(), snap));
                    }
                } else {
                    draft.continuing = false;
                    draft.continue_until_ms = 0;
                    self.cached_snapshot = None;
                    self.notify_best_effort(host, &msg);
                }
                draft.status_kind = if summary.paused_for_permission {
                    "err".to_owned()
                } else {
                    "ok".to_owned()
                };
                draft.status_message = msg;
            }
            Err(err) => {
                draft.continuing = false;
                draft.continue_until_ms = 0;
                self.cached_snapshot = None;
                draft.status_kind = "err".to_owned();
                draft.status_message = err.message;
            }
        }
    }

    fn run_connect_and_load_collections<H: HostApi>(
        &self,
        host: &H,
        workspace: Option<&str>,
        cfg: &OutlineConfig,
        token_override: Option<&str>,
    ) -> Result<(crate::outline::AuthInfo, Vec<CachedCollection>), Error> {
        let client = self.client_for(host, workspace, cfg, token_override)?;
        let auth = client.auth_info()?;
        let cols = client
            .list_collections()?
            .into_iter()
            .map(|c| CachedCollection {
                id: c.id,
                name: c.name,
            })
            .collect();
        Ok((auth, cols))
    }

    fn render_settings_view<H: HostApi>(&self, host: &H, key: &str) -> Result<Value, Error> {
        let draft = self.settings_views.get(key).cloned().unwrap_or_default();
        let has_token = load_api_token(host, draft.workspace.as_deref())
            .ok()
            .flatten()
            .is_some();

        let synced_count = draft.synced_count;
        let remote_total = draft.remote_total.max(synced_count);
        let sync_percent = (synced_count * 100)
            .checked_div(remote_total)
            .unwrap_or(0)
            .min(100);

        ViewAnswer::new(
            "settings",
            json!({
                "base_url": draft.config.base_url,
                "has_token": has_token,
                "collection_id": draft.config.collection_id,
                "collections": draft.config.cached_collections,
                "target_folder": draft.config.target_folder,
                "sync_mode": draft.config.sync_mode.as_str(),
                "auto_sync": draft.config.auto_sync,
                "status_message": draft.status_message,
                "status_kind": draft.status_kind,
                "has_sync_status": remote_total > 0,
                "synced_count": synced_count,
                "remote_total": remote_total,
                "remaining_images": draft.remaining_images,
                "sync_percent": sync_percent,
                "continuing": draft.continuing,
                "continue_until_ms": draft.continue_until_ms,
            }),
        )
        .to_value()
    }

    fn handle_auto_sync_task<H: HostApi>(&self, host: &H) -> Result<Value, Error> {
        // Never race with an active manual continuation sync.
        if self.command_continuing || self.settings_views.values().any(|d| d.continuing) {
            return Ok(Value::Null);
        }

        let mut workspaces: std::collections::BTreeSet<String> =
            list_configured_workspaces(host).into_iter().collect();
        if let Some(active) = self.active_workspace.as_ref().filter(|s| !s.is_empty()) {
            workspaces.insert(active.clone());
        }

        const AUTO_SYNC_TOTAL_BUDGET_MS: u64 = 15_000;
        let started_ms = host.time_now().unwrap_or(0);

        for ws in workspaces {
            let elapsed = host
                .time_now()
                .unwrap_or(started_ms)
                .saturating_sub(started_ms);
            if started_ms > 0 && elapsed >= AUTO_SYNC_TOTAL_BUDGET_MS {
                break;
            }
            let remaining_budget = AUTO_SYNC_TOTAL_BUDGET_MS.saturating_sub(elapsed).max(1_000);
            let Ok(Some(cfg)) = load_workspace_configured(host, &ws) else {
                continue;
            };
            if !cfg.auto_sync || cfg.collection_id.trim().is_empty() {
                continue;
            }
            let Ok(Some(token)) = load_api_token(host, Some(&ws)) else {
                continue;
            };
            let client = OutlineClient::new(host, cfg.base_url.clone(), token);
            let mut cache = None;
            if let Ok(summary) = synchronize_workspace_with_options(
                host,
                &client,
                &ws,
                &cfg,
                self.lang(),
                &mut cache,
                false,
                remaining_budget,
            ) && summary.conflicts > 0
            {
                let msg = locale::t_with(
                    self.lang(),
                    "notify.sync_conflicts",
                    &[("conflicts", &summary.conflicts.to_string())],
                );
                self.notify_best_effort(host, &msg);
            }
        }

        Ok(Value::Null)
    }

    fn format_sync_summary(&self, summary: &sync::SyncSummary) -> String {
        let mut msg = locale::t_with(
            self.lang(),
            "notify.sync_done",
            &[
                ("synced_total", &summary.synced_total.to_string()),
                ("remote_total", &summary.remote_total.to_string()),
                ("pulled", &summary.pulled.to_string()),
                ("pushed", &summary.pushed.to_string()),
                ("created_local", &summary.created_local.to_string()),
                ("created_remote", &summary.created_remote.to_string()),
            ],
        );
        if summary.conflicts > 0 {
            let suffix = locale::t_with(
                self.lang(),
                "notify.sync_conflicts",
                &[("conflicts", &summary.conflicts.to_string())],
            );
            msg.push(' ');
            msg.push_str(&suffix);
        }
        if summary.images_imported > 0 {
            let suffix = locale::t_with(
                self.lang(),
                "notify.images_imported",
                &[("count", &summary.images_imported.to_string())],
            );
            msg.push(' ');
            msg.push_str(&suffix);
        }
        if summary.images_failed > 0 {
            let suffix = locale::t_with(
                self.lang(),
                "notify.images_failed",
                &[("count", &summary.images_failed.to_string())],
            );
            msg.push(' ');
            msg.push_str(&suffix);
        }
        if !summary.denied_origins.is_empty() {
            let origins = summary
                .denied_origins
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let suffix = locale::t_with(
                self.lang(),
                "notify.sync_denied_origins",
                &[("origins", &origins)],
            );
            msg.push(' ');
            msg.push_str(&suffix);
        }
        if summary.failed_remote > 0 {
            let suffix = locale::t_with(
                self.lang(),
                "notify.sync_failed_remote",
                &[("count", &summary.failed_remote.to_string())],
            );
            msg.push(' ');
            msg.push_str(&suffix);
        }
        if summary.remaining > 0 {
            let suffix = locale::t_with(
                self.lang(),
                "notify.sync_remaining",
                &[("remaining", &summary.remaining.to_string())],
            );
            msg.push(' ');
            msg.push_str(&suffix);
        }
        if let Some(err) = &summary.last_image_error
            && !summary.paused_for_permission
        {
            msg.push_str(" (");
            msg.push_str(err);
            msg.push(')');
        }
        if summary.remaining_images > 0 && !summary.paused_for_permission {
            let suffix = locale::t_with(
                self.lang(),
                "notify.sync_remaining_images",
                &[("remaining", &summary.remaining_images.to_string())],
            );
            msg.push(' ');
            msg.push_str(&suffix);
        }
        msg
    }
}

fn merge_fields_into_draft(draft: &mut SettingsDraft, fields: &serde_json::Map<String, Value>) {
    if let Some(url) = fields.get("field-base-url").and_then(Value::as_str) {
        draft.config.base_url = url.trim().to_owned();
    }
    if let Some(tok) = fields.get("field-api-token").and_then(Value::as_str)
        && let Some(clean) = sanitize_api_token(tok)
    {
        draft.pending_token = clean;
    }
    if let Some(col_sel) = fields
        .get("field-collection-select")
        .and_then(Value::as_str)
    {
        draft.config.collection_id = col_sel.trim().to_owned();
        if let Some(found) = draft
            .config
            .cached_collections
            .iter()
            .find(|c| c.id == draft.config.collection_id)
        {
            draft.config.collection_name = found.name.clone();
        } else {
            draft.config.collection_name.clear();
        }
    } else if let Some(col_manual) = fields.get("field-collection-id").and_then(Value::as_str) {
        draft.config.collection_id = col_manual.trim().to_owned();
        draft.config.collection_name.clear();
    }
    if let Some(folder) = fields.get("field-target-folder").and_then(Value::as_str) {
        draft.config.target_folder = normalize_folder_path(folder);
    }
    if let Some(mode) = fields.get("field-sync-mode").and_then(Value::as_str) {
        draft.config.sync_mode = SyncMode::from_str_lossy(mode);
    }
    if let Some(auto) = fields.get("field-auto-sync").and_then(Value::as_bool) {
        draft.config.auto_sync = auto;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use refmd_sdk::host::{
        CreateAttachment, CreateDocument, CreatedAttachment, CreatedDocument, CreatedFolder,
        DataPlace, Document, DocumentSummary, EditDocument, FetchRequest, FetchResponse,
        FolderSummary,
    };

    use super::*;
    use crate::sync::synchronize_workspace;

    #[derive(Clone, Debug)]
    struct MockLocalDoc {
        id: String,
        workspace: String,
        title: String,
        parent: Option<String>,
        kind: String,
        text: String,
    }

    #[derive(Clone, Debug)]
    struct MockRemoteDoc {
        id: String,
        title: String,
        text: String,
        collection_id: String,
        parent_document_id: Option<String>,
        revision: u64,
        url: String,
    }

    #[derive(Clone, Debug)]
    struct MockAttachment {
        name: String,
        media_type: String,
        content_base64: String,
    }

    #[derive(Clone, Debug)]
    struct MockRemoteImage {
        content_type: String,
        filename: String,
        bytes: Vec<u8>,
        redirect_to: Option<String>,
    }

    #[derive(Default)]
    struct MockState {
        next_id: u64,
        docs: BTreeMap<String, MockLocalDoc>,
        folders: BTreeMap<String, FolderSummary>,
        attachments: Vec<MockAttachment>,
        workspace_data: BTreeMap<String, Value>,
        doc_data: BTreeMap<String, Value>,
        credentials: BTreeMap<String, String>,
        deny_credentials: bool,
        deny_network: bool,
        deny_redirect_origin: bool,
        rate_limit_images_remaining: usize,
        settings: Value,
        notifications: Vec<(String, String)>,
        progress_updates: Vec<(String, Option<u64>, Option<u64>)>,
        omit_parent_in_documents_list: bool,
        documents_list_page_limit: Option<usize>,
        archived_doc_ids: std::collections::BTreeSet<String>,
        omit_from_documents_list: std::collections::BTreeSet<String>,
        clock_ms: u64,
        clock_step_ms: u64,
        remote_collections: Vec<(String, String)>,
        remote_docs: BTreeMap<String, MockRemoteDoc>,
        remote_images: BTreeMap<String, MockRemoteImage>,
        redirect_blobs: BTreeMap<String, MockRemoteImage>,
        auth_header_leaked: bool,
    }

    #[derive(Default)]
    struct MockHost {
        state: RefCell<MockState>,
    }

    impl MockHost {
        fn new() -> Self {
            let host = Self::default();
            {
                let mut st = host.state.borrow_mut();
                st.settings = Value::Null;
                st.remote_collections
                    .push(("col-eng".into(), "Engineering".into()));
                st.remote_collections
                    .push(("col-ops".into(), "Operations".into()));
            }
            host
        }

        fn add_remote_doc(
            &self,
            id: &str,
            collection_id: &str,
            parent: Option<&str>,
            title: &str,
            text: &str,
        ) {
            let mut st = self.state.borrow_mut();
            st.remote_docs.insert(
                id.to_owned(),
                MockRemoteDoc {
                    id: id.to_owned(),
                    title: title.to_owned(),
                    text: text.to_owned(),
                    collection_id: collection_id.to_owned(),
                    parent_document_id: parent.map(str::to_owned),
                    revision: 1,
                    url: format!("/doc/{id}"),
                },
            );
        }

        fn add_remote_image(
            &self,
            attachment_id: &str,
            filename: &str,
            content_type: &str,
            bytes: Vec<u8>,
            cross_origin_redirect: Option<&str>,
        ) {
            let mut st = self.state.borrow_mut();
            if let Some(target_url) = cross_origin_redirect {
                st.redirect_blobs.insert(
                    target_url.to_owned(),
                    MockRemoteImage {
                        content_type: content_type.to_owned(),
                        filename: filename.to_owned(),
                        bytes: bytes.clone(),
                        redirect_to: None,
                    },
                );
            }
            st.remote_images.insert(
                attachment_id.to_owned(),
                MockRemoteImage {
                    content_type: content_type.to_owned(),
                    filename: filename.to_owned(),
                    bytes,
                    redirect_to: cross_origin_redirect.map(str::to_owned),
                },
            );
        }
    }

    impl HostApi for MockHost {
        fn documents_list(&self, workspace: Option<&str>) -> Result<Vec<DocumentSummary>, Error> {
            let st = self.state.borrow();
            Ok(st
                .docs
                .values()
                .filter(|d| workspace.is_none_or(|ws| d.workspace == ws))
                .map(|d| {
                    let fpath = d
                        .parent
                        .as_ref()
                        .and_then(|pid| st.folders.get(pid))
                        .map(|f| f.path.clone())
                        .unwrap_or_default();
                    let full_path = if fpath.is_empty() {
                        d.title.clone()
                    } else {
                        format!("{fpath}/{}", d.title)
                    };
                    DocumentSummary {
                        document: d.id.clone(),
                        workspace: d.workspace.clone(),
                        title: d.title.clone(),
                        path: full_path,
                        kind: d.kind.clone(),
                        parent: d.parent.clone(),
                    }
                })
                .collect())
        }

        fn folders_list(&self, workspace: Option<&str>) -> Result<Vec<FolderSummary>, Error> {
            let st = self.state.borrow();
            Ok(st
                .folders
                .values()
                .filter(|f| workspace.is_none_or(|ws| f.workspace == ws))
                .cloned()
                .collect())
        }

        fn document_get(&self, document: &str) -> Result<Document, Error> {
            let st = self.state.borrow();
            let d = st
                .docs
                .get(document)
                .ok_or_else(|| Error::new("not_found", "doc missing"))?;
            Ok(Document {
                document: d.id.clone(),
                workspace: d.workspace.clone(),
                title: d.title.clone(),
                kind: d.kind.clone(),
                text: d.text.clone(),
            })
        }

        fn document_create(&self, request: &CreateDocument) -> Result<CreatedDocument, Error> {
            let mut st = self.state.borrow_mut();
            st.next_id += 1;
            let id = format!("{}.doc{}", request.workspace, st.next_id);
            st.docs.insert(
                id.clone(),
                MockLocalDoc {
                    id: id.clone(),
                    workspace: request.workspace.clone(),
                    title: request.title.clone(),
                    parent: request.parent.clone(),
                    kind: request.kind.clone().unwrap_or_default(),
                    text: request.text.clone().unwrap_or_default(),
                },
            );
            Ok(CreatedDocument { document: id })
        }

        fn document_edit(&self, request: &EditDocument) -> Result<(), Error> {
            let mut st = self.state.borrow_mut();
            let doc = st
                .docs
                .get_mut(&request.document)
                .ok_or_else(|| Error::new("not_found", "doc missing"))?;
            if let Some(full) = &request.text {
                doc.text = full.clone();
            } else if let (Some(start), Some(end), Some(ins)) =
                (request.start, request.end, &request.insert)
            {
                doc.text.replace_range(start..end, ins);
            }
            Ok(())
        }

        fn document_rename(&self, document: &str, title: &str) -> Result<(), Error> {
            let mut st = self.state.borrow_mut();
            let doc = st
                .docs
                .get_mut(document)
                .ok_or_else(|| Error::new("not_found", "doc missing"))?;
            doc.title = title.to_owned();
            Ok(())
        }

        fn document_move(&self, document: &str, parent: Option<&str>) -> Result<(), Error> {
            let mut st = self.state.borrow_mut();
            let doc = st
                .docs
                .get_mut(document)
                .ok_or_else(|| Error::new("not_found", "doc missing"))?;
            doc.parent = parent.map(str::to_owned);
            Ok(())
        }

        fn folder_create(
            &self,
            workspace: &str,
            title: &str,
            parent: Option<&str>,
        ) -> Result<CreatedFolder, Error> {
            let mut st = self.state.borrow_mut();
            st.next_id += 1;
            let id = format!("{workspace}.fld{}", st.next_id);
            let parent_path = parent
                .and_then(|pid| st.folders.get(pid))
                .map(|f| f.path.clone())
                .unwrap_or_default();
            let path = if parent_path.is_empty() {
                title.to_owned()
            } else {
                format!("{parent_path}/{title}")
            };
            st.folders.insert(
                id.clone(),
                FolderSummary {
                    folder: id.clone(),
                    workspace: workspace.to_owned(),
                    title: title.to_owned(),
                    path,
                    parent: parent.map(str::to_owned),
                },
            );
            Ok(CreatedFolder { folder: id })
        }

        fn attachment_create(
            &self,
            request: &CreateAttachment,
        ) -> Result<CreatedAttachment, Error> {
            let mut st = self.state.borrow_mut();
            st.next_id += 1;
            let att_id = format!("att-{}", st.next_id);
            let url = format!("./attachments/{}-{}", att_id, request.name);
            let link = if request.media_type.starts_with("image/") {
                format!("![{}]({url})", request.name)
            } else {
                format!("[{}]({url})", request.name)
            };
            st.attachments.push(MockAttachment {
                name: request.name.clone(),
                media_type: request.media_type.clone(),
                content_base64: request.content.clone(),
            });
            Ok(CreatedAttachment {
                attachment: att_id,
                link,
            })
        }

        fn data_get_raw(&self, place: &DataPlace) -> Result<Value, Error> {
            let st = self.state.borrow();
            Ok(match place {
                DataPlace::Workspace(ws) => {
                    st.workspace_data.get(ws).cloned().unwrap_or(Value::Null)
                }
                DataPlace::Document(doc) | DataPlace::TypeDocument(doc) => {
                    st.doc_data.get(doc).cloned().unwrap_or(Value::Null)
                }
            })
        }

        fn data_set_raw(&self, place: &DataPlace, value: &Value) -> Result<(), Error> {
            let mut st = self.state.borrow_mut();
            match place {
                DataPlace::Workspace(ws) => {
                    if value.is_null() {
                        st.workspace_data.remove(ws);
                    } else {
                        st.workspace_data.insert(ws.clone(), value.clone());
                    }
                }
                DataPlace::Document(doc) | DataPlace::TypeDocument(doc) => {
                    if value.is_null() {
                        st.doc_data.remove(doc);
                    } else {
                        st.doc_data.insert(doc.clone(), value.clone());
                    }
                }
            }
            Ok(())
        }

        fn credential_get(&self, name: &str) -> Result<Option<String>, Error> {
            let st = self.state.borrow();
            if st.deny_credentials {
                return Err(Error::new("denied", "credentials is not granted"));
            }
            Ok(st.credentials.get(name).cloned())
        }

        fn credential_set(&self, name: &str, value: Option<&str>) -> Result<(), Error> {
            let mut st = self.state.borrow_mut();
            if st.deny_credentials {
                return Err(Error::new("denied", "credentials is not granted"));
            }
            match value {
                Some(v) => {
                    st.credentials.insert(name.to_owned(), v.to_owned());
                }
                None => {
                    st.credentials.remove(name);
                }
            }
            Ok(())
        }

        fn fetch(&self, request: &FetchRequest) -> Result<FetchResponse, Error> {
            if self.state.borrow().deny_network {
                return Err(Error::new("denied", "network:user denied"));
            }

            // Cross-origin presigned storage GET (must NOT include Outline Bearer header!).
            if let Some(blob) = self
                .state
                .borrow()
                .redirect_blobs
                .get(&request.url)
                .cloned()
            {
                if self.state.borrow().deny_redirect_origin {
                    return Err(Error::new("denied", "network:user denied for redirect"));
                }
                if request.headers.contains_key("Authorization") {
                    self.state.borrow_mut().auth_header_leaked = true;
                }
                return Ok(FetchResponse {
                    status: 200,
                    headers: json!({
                        "content-type": blob.content_type,
                        "content-disposition": format!("inline; filename=\"{}\"", blob.filename),
                    }),
                    body: Some(STANDARD.encode(&blob.bytes)),
                });
            }

            let auth = request
                .headers
                .get("Authorization")
                .cloned()
                .unwrap_or_default();
            if auth != "Bearer ol_api_secret" {
                return Ok(FetchResponse {
                    status: 401,
                    headers: json!({}),
                    body: Some(
                        STANDARD.encode(r#"{"ok":false,"message":"Authentication required"}"#),
                    ),
                });
            }

            // Attachment redirect GET.
            if request.method.as_deref() == Some("GET")
                && request.url.contains("/api/attachments.redirect?id=")
            {
                if self.state.borrow().rate_limit_images_remaining > 0 {
                    self.state.borrow_mut().rate_limit_images_remaining -= 1;
                    return Ok(FetchResponse {
                        status: 429,
                        headers: json!({ "retry-after": "2" }),
                        body: Some(STANDARD.encode(r#"{"ok":false,"message":"Rate limited"}"#)),
                    });
                }
                let att_id = request
                    .url
                    .split("id=")
                    .nth(1)
                    .unwrap_or_default()
                    .split('&')
                    .next()
                    .unwrap_or_default();
                let img = self.state.borrow().remote_images.get(att_id).cloned();
                let Some(img) = img else {
                    return Ok(FetchResponse {
                        status: 404,
                        headers: json!({}),
                        body: Some(STANDARD.encode(r#"{"ok":false,"message":"Not found"}"#)),
                    });
                };
                if let Some(target) = img.redirect_to {
                    return Ok(FetchResponse {
                        status: 302,
                        headers: json!({ "location": target }),
                        body: Some(String::new()),
                    });
                }
                return Ok(FetchResponse {
                    status: 200,
                    headers: json!({
                        "content-type": img.content_type,
                        "content-disposition": format!("attachment; filename=\"{}\"", img.filename),
                    }),
                    body: Some(STANDARD.encode(&img.bytes)),
                });
            }

            let body_bytes = request
                .body
                .as_deref()
                .map(|b| STANDARD.decode(b).unwrap())
                .unwrap_or_default();
            let payload: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
            let endpoint = request.url.rsplit("/api/").next().unwrap_or_default();

            let mut st = self.state.borrow_mut();
            let resp_json = match endpoint {
                "auth.info" => json!({
                    "data": {
                        "user": { "id": "u1", "name": "MuNeNiCK" },
                        "team": { "id": "t1", "name": "Personal Wiki" }
                    }
                }),
                "collections.list" => {
                    let data: Vec<Value> = st
                        .remote_collections
                        .iter()
                        .map(|(id, name)| json!({ "id": id, "name": name }))
                        .collect();
                    json!({ "data": data })
                }
                "collections.documents" => {
                    let cid = payload["id"].as_str().unwrap_or_default();
                    let docs_in_col: Vec<MockRemoteDoc> = st
                        .remote_docs
                        .values()
                        .filter(|d| d.collection_id == cid && !st.archived_doc_ids.contains(&d.id))
                        .cloned()
                        .collect();
                    fn build_tree(docs: &[MockRemoteDoc], parent: Option<&str>) -> Vec<Value> {
                        docs.iter()
                            .filter(|d| d.parent_document_id.as_deref() == parent)
                            .map(|d| {
                                json!({
                                    "id": d.id,
                                    "title": d.title,
                                    "url": d.url,
                                    "children": build_tree(docs, Some(&d.id)),
                                })
                            })
                            .collect()
                    }
                    json!({ "data": build_tree(&docs_in_col, None) })
                }
                "documents.info" => {
                    let id = payload["id"].as_str().unwrap_or_default();
                    let doc = st.remote_docs.get(id).expect("remote doc exists");
                    json!({ "data": remote_to_json(doc) })
                }
                "documents.list" => {
                    let cid = payload["collectionId"].as_str();
                    let offset = payload["offset"].as_u64().unwrap_or(0) as usize;
                    let req_limit = payload["limit"].as_u64().unwrap_or(100) as usize;
                    let eff_limit = st
                        .documents_list_page_limit
                        .map_or(req_limit, |cap| req_limit.min(cap));
                    let omit_parent = st.omit_parent_in_documents_list;
                    let docs: Vec<Value> = st
                        .remote_docs
                        .values()
                        .filter(|d| {
                            cid.is_none_or(|c| d.collection_id == c)
                                && !st.omit_from_documents_list.contains(&d.id)
                        })
                        .skip(offset)
                        .take(eff_limit)
                        .map(|d| {
                            let mut val = remote_to_json(d);
                            if omit_parent {
                                val["parentDocumentId"] = Value::Null;
                            }
                            if st.archived_doc_ids.contains(&d.id) {
                                val["archivedAt"] = json!("2026-01-01T00:00:00.000Z");
                            }
                            val
                        })
                        .collect();
                    json!({
                        "data": docs,
                        "pagination": {
                            "limit": eff_limit,
                            "offset": offset,
                            "nextPath": format!("/api/documents.list?limit={eff_limit}&offset={}", offset + eff_limit)
                        }
                    })
                }
                "documents.create" => {
                    st.next_id += 1;
                    let id = format!("out-{}", st.next_id);
                    let doc = MockRemoteDoc {
                        id: id.clone(),
                        title: payload["title"].as_str().unwrap_or("Untitled").to_owned(),
                        text: payload["text"].as_str().unwrap_or_default().to_owned(),
                        collection_id: payload["collectionId"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                        parent_document_id: payload["parentDocumentId"].as_str().map(str::to_owned),
                        revision: 1,
                        url: format!("/doc/{id}"),
                    };
                    let val = remote_to_json(&doc);
                    st.remote_docs.insert(id, doc);
                    json!({ "data": val })
                }
                "documents.update" => {
                    let id = payload["id"].as_str().unwrap_or_default();
                    let doc = st.remote_docs.get_mut(id).expect("remote doc exists");
                    if let Some(title) = payload["title"].as_str() {
                        doc.title = title.to_owned();
                    }
                    if let Some(text) = payload["text"].as_str() {
                        doc.text = text.to_owned();
                    }
                    doc.revision += 1;
                    json!({ "data": remote_to_json(doc) })
                }
                other => panic!("unexpected endpoint: {other}"),
            };

            Ok(FetchResponse {
                status: 200,
                headers: json!({ "content-type": "application/json" }),
                body: Some(STANDARD.encode(serde_json::to_vec(&resp_json).unwrap())),
            })
        }

        fn notify(&self, title: &str, body: &str) -> Result<(), Error> {
            self.state
                .borrow_mut()
                .notifications
                .push((title.to_owned(), body.to_owned()));
            Ok(())
        }

        fn progress_set(&self, label: &str, current: Option<u64>, total: Option<u64>) {
            self.state
                .borrow_mut()
                .progress_updates
                .push((label.to_owned(), current, total));
        }

        fn settings_get_raw(&self) -> Result<Value, Error> {
            Ok(self.state.borrow().settings.clone())
        }

        fn settings_set_raw(&self, value: &Value) -> Result<(), Error> {
            self.state.borrow_mut().settings = value.clone();
            Ok(())
        }

        fn time_now(&self) -> Result<u64, Error> {
            let mut st = self.state.borrow_mut();
            if st.clock_ms == 0 {
                st.clock_ms = 1_765_000_000_000;
            } else {
                st.clock_ms += st.clock_step_ms;
            }
            Ok(st.clock_ms)
        }
    }

    fn remote_to_json(d: &MockRemoteDoc) -> Value {
        json!({
            "id": d.id,
            "urlId": d.id,
            "url": d.url,
            "title": d.title,
            "text": d.text,
            "collectionId": d.collection_id,
            "parentDocumentId": d.parent_document_id,
            "revision": d.revision,
            "updatedAt": "2026-12-15T07:00:00.000Z",
        })
    }

    #[test]
    fn settings_flow_and_bidirectional_sync_with_three_way_merge() {
        let host = MockHost::new();
        host.add_remote_doc(
            "out-arch",
            "col-eng",
            None,
            "Architecture",
            "# System\n\nPart 1: Initial\n\nPart 2: Initial\n",
        );
        host.add_remote_doc(
            "out-api",
            "col-eng",
            Some("out-arch"),
            "API Spec",
            "POST /api/documents.list",
        );

        let mut plugin = OutlinePlugin::default();
        plugin
            .handle_with_host(
                &host,
                "plugin.activate",
                json!({ "language": "ja", "capabilities": [] }),
            )
            .unwrap();

        let opened = plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "s1", "view": "settings", "place": "settings", "workspace": "ws1" }),
            )
            .unwrap();
        assert_eq!(opened["template"], "settings");
        assert_eq!(opened["data"]["has_token"], false);

        let after_connect = plugin
            .handle_with_host(
                &host,
                "view.event",
                json!({
                    "instance": "s1",
                    "view": "settings",
                    "workspace": "ws1",
                    "event": {
                        "target": "btn-connect",
                        "type": "click",
                        "fields": {
                            "field-base-url": "https://wiki.example.com/api/",
                            "field-api-token": "Bearer ol_api_secret"
                        }
                    }
                }),
            )
            .unwrap();
        assert_eq!(after_connect["data"]["status_kind"], "ok");
        assert_eq!(after_connect["data"]["has_token"], true);
        assert_eq!(
            after_connect["data"]["base_url"],
            "https://wiki.example.com"
        );

        let after_save = plugin
            .handle_with_host(
                &host,
                "view.event",
                json!({
                    "instance": "s1",
                    "view": "settings",
                    "workspace": "ws1",
                    "event": {
                        "target": "btn-save-settings",
                        "type": "click",
                        "fields": {
                            "field-collection-select": "col-eng",
                            "field-target-folder": "Outline"
                        }
                    }
                }),
            )
            .unwrap();
        assert_eq!(after_save["data"]["status_kind"], "ok");

        plugin
            .handle_with_host(
                &host,
                "command.run",
                json!({ "command": "sync-now", "workspace": "ws1" }),
            )
            .unwrap();

        let listed = host.documents_list(Some("ws1")).unwrap();
        assert_eq!(listed.len(), 2);
        let arch_doc = listed.iter().find(|d| d.title == "Architecture").unwrap();
        let api_doc = listed.iter().find(|d| d.title == "API Spec").unwrap();
        assert_eq!(arch_doc.path, "Outline/Architecture");
        assert_eq!(api_doc.path, "Outline/Architecture/API Spec");

        let outline_folder_id = arch_doc.parent.clone();
        host.document_create(&CreateDocument {
            workspace: "ws1".into(),
            title: "Runbook".into(),
            kind: None,
            parent: outline_folder_id,
            text: Some("Deploy checklist".into()),
        })
        .unwrap();

        host.document_edit(&EditDocument::replace_all(
            &arch_doc.document,
            "# System\n\nPart 1: Edited in RefMD\n\nPart 2: Initial\n",
        ))
        .unwrap();
        {
            let mut st = host.state.borrow_mut();
            let remote_arch = st.remote_docs.get_mut("out-arch").unwrap();
            remote_arch.text = "# System\n\nPart 1: Initial\n\nPart 2: Edited in Outline\n".into();
            remote_arch.revision += 1;
        }

        plugin
            .handle_with_host(
                &host,
                "command.run",
                json!({ "command": "sync-now", "workspace": "ws1" }),
            )
            .unwrap();

        let merged_expected = "# System\n\nPart 1: Edited in RefMD\n\nPart 2: Edited in Outline\n";
        assert_eq!(
            host.document_get(&arch_doc.document).unwrap().text,
            merged_expected
        );
        assert_eq!(
            host.state.borrow().remote_docs["out-arch"].text,
            merged_expected
        );
        assert!(
            host.state
                .borrow()
                .remote_docs
                .values()
                .any(|d| d.title == "Runbook" && d.text == "Deploy checklist")
        );

        host.document_edit(&EditDocument::replace_all(
            &api_doc.document,
            "POST /api/v2/local",
        ))
        .unwrap();
        {
            let mut st = host.state.borrow_mut();
            let remote_api = st.remote_docs.get_mut("out-api").unwrap();
            remote_api.text = "POST /api/v2/remote".into();
            remote_api.revision += 1;
        }

        plugin
            .handle_with_host(
                &host,
                "command.run",
                json!({ "command": "sync-now", "workspace": "ws1" }),
            )
            .unwrap();

        let local_conflict = host.document_get(&api_doc.document).unwrap().text;
        assert!(local_conflict.contains("<<<<<<< RefMD"));
        assert!(local_conflict.contains(">>>>>>> Outline"));
        assert_eq!(
            host.state.borrow().remote_docs["out-api"].text,
            "POST /api/v2/remote",
        );
    }

    #[test]
    fn workspaces_have_isolated_configs_and_url_persists_when_connect_fails() {
        let host = MockHost::new();
        let mut plugin = OutlinePlugin::default();

        // Configure ws-a with https://a.example.com.
        plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "sa", "view": "settings", "place": "settings", "workspace": "ws-a" }),
            )
            .unwrap();
        plugin
            .handle_with_host(
                &host,
                "view.event",
                json!({
                    "instance": "sa",
                    "view": "settings",
                    "workspace": "ws-a",
                    "event": {
                        "target": "field-base-url",
                        "type": "change",
                        "value": "https://a.example.com/",
                        "fields": { "field-base-url": "https://a.example.com/" }
                    }
                }),
            )
            .unwrap();

        // Open ws-b: must NOT inherit ws-a's URL, and must keep its own URL even if credentials fail on Connect.
        host.state.borrow_mut().deny_credentials = true;
        let open_b = plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "sb", "view": "settings", "place": "settings", "workspace": "ws-b" }),
            )
            .unwrap();
        assert_eq!(open_b["data"]["base_url"], config::DEFAULT_BASE_URL);

        let failed_connect = plugin
            .handle_with_host(
                &host,
                "view.event",
                json!({
                    "instance": "sb",
                    "view": "settings",
                    "workspace": "ws-b",
                    "event": {
                        "target": "btn-connect",
                        "type": "click",
                        "fields": {
                            "field-base-url": "https://b.example.com",
                            "field-api-token": "ol_api_secret"
                        }
                    }
                }),
            )
            .unwrap();
        assert_eq!(failed_connect["data"]["status_kind"], "err");

        plugin
            .handle_with_host(&host, "view.close", json!({ "instance": "sa" }))
            .unwrap();
        plugin
            .handle_with_host(&host, "view.close", json!({ "instance": "sb" }))
            .unwrap();

        let reopen_a = plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "sa2", "view": "settings", "place": "settings", "workspace": "ws-a" }),
            )
            .unwrap();
        let reopen_b = plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "sb2", "view": "settings", "place": "settings", "workspace": "ws-b" }),
            )
            .unwrap();
        assert_eq!(reopen_a["data"]["base_url"], "https://a.example.com");
        assert_eq!(reopen_b["data"]["base_url"], "https://b.example.com");
    }

    #[test]
    fn imports_outline_images_including_cross_origin_redirect_and_restores_on_push() {
        let host = MockHost::new();
        let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];
        host.add_remote_image(
            "img-local",
            "diagram.png",
            "image/png",
            png_bytes.clone(),
            None,
        );
        host.add_remote_image(
            "img-s3",
            "photo.png",
            "image/png",
            png_bytes,
            Some("https://s3.storage.test/bucket/photo.png?sig=xyz"),
        );
        host.add_remote_doc(
            "out-doc",
            "col-eng",
            None,
            "With Images",
            concat!(
                "# Specs\n\n",
                "![Diagram](/api/attachments.redirect?id=img-local \" =800x600\")\n",
                "![Photo](https://wiki.example.com/api/attachments.redirect?id=img-s3)\n",
            ),
        );

        let mut plugin = OutlinePlugin::default();
        plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "s1", "view": "settings", "place": "settings", "workspace": "ws1" }),
            )
            .unwrap();
        let synced = plugin
            .handle_with_host(
                &host,
                "view.event",
                json!({
                    "instance": "s1",
                    "view": "settings",
                    "workspace": "ws1",
                    "event": {
                        "target": "btn-sync-now",
                        "type": "click",
                        "fields": {
                            "field-base-url": "https://wiki.example.com",
                            "field-api-token": "ol_api_secret",
                            "field-collection-id": "col-eng",
                            "field-target-folder": "Outline"
                        }
                    }
                }),
            )
            .unwrap();
        assert_eq!(synced["data"]["status_kind"], "ok");
        assert!(
            !host.state.borrow().auth_header_leaked,
            "Bearer token must never be sent to cross-origin S3 URL"
        );
        {
            let st = host.state.borrow();
            assert_eq!(st.attachments.len(), 2);
            assert_eq!(st.attachments[0].name, "diagram.png");
            assert_eq!(st.attachments[0].media_type, "image/png");
            assert!(!st.attachments[0].content_base64.is_empty());
            assert_eq!(st.attachments[1].name, "photo.png");
        }

        let doc = host.documents_list(Some("ws1")).unwrap().pop().unwrap();
        let local_text = host.document_get(&doc.document).unwrap().text;
        assert!(local_text.contains("![Diagram](./attachments/"));
        assert!(local_text.contains("![Photo](./attachments/"));
        assert!(!local_text.contains("/api/attachments.redirect"));

        // Re-sync with no edits -> must NOT duplicate attachments!
        plugin
            .handle_with_host(
                &host,
                "command.run",
                json!({ "command": "sync-now", "workspace": "ws1" }),
            )
            .unwrap();
        assert_eq!(host.state.borrow().attachments.len(), 2);

        // Edit text in RefMD while keeping both images -> pushing to Outline must restore Outline attachment URLs!
        let edited = format!("{local_text}\nAdded note in RefMD\n");
        host.document_edit(&EditDocument::replace_all(&doc.document, &edited))
            .unwrap();
        plugin
            .handle_with_host(
                &host,
                "command.run",
                json!({ "command": "sync-now", "workspace": "ws1" }),
            )
            .unwrap();

        let pushed_remote = host.state.borrow().remote_docs["out-doc"].text.clone();
        assert!(pushed_remote.contains("![Diagram](/api/attachments.redirect?id=img-local)"));
        assert!(pushed_remote.contains("![Photo](/api/attachments.redirect?id=img-s3)"));
        assert!(pushed_remote.contains("Added note in RefMD"));
    }

    #[test]
    fn sync_auto_creates_target_folder_even_when_outline_collection_is_empty() {
        let host = MockHost::new();
        let mut plugin = OutlinePlugin::default();
        plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "s1", "view": "settings", "place": "settings", "workspace": "ws1" }),
            )
            .unwrap();

        let synced = plugin
            .handle_with_host(
                &host,
                "view.event",
                json!({
                    "instance": "s1",
                    "view": "settings",
                    "workspace": "ws1",
                    "event": {
                        "target": "btn-sync-now",
                        "type": "click",
                        "fields": {
                            "field-base-url": "https://wiki.example.com",
                            "field-api-token": "ol_api_secret",
                            "field-collection-id": "col-eng",
                            "field-target-folder": "Wiki/Outline"
                        }
                    }
                }),
            )
            .unwrap();
        assert_eq!(synced["data"]["status_kind"], "ok");

        let folders = host.folders_list(Some("ws1")).unwrap();
        assert!(folders.iter().any(|f| f.path == "Wiki"));
        assert!(folders.iter().any(|f| f.path == "Wiki/Outline"));
    }

    #[test]
    fn preserves_nested_hierarchy_via_collections_documents_tree_and_reports_progress() {
        let host = MockHost::new();
        host.state.borrow_mut().omit_parent_in_documents_list = true;
        host.add_remote_doc("d-root", "col-eng", None, "Engineering", "Root content");
        host.add_remote_doc(
            "d-child",
            "col-eng",
            Some("d-root"),
            "Backend",
            "Child content",
        );
        host.add_remote_doc(
            "d-grand",
            "col-eng",
            Some("d-child"),
            "Auth",
            "Grandchild content",
        );

        let mut plugin = OutlinePlugin::default();
        plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "s1", "view": "settings", "place": "settings", "workspace": "ws1" }),
            )
            .unwrap();
        plugin
            .handle_with_host(
                &host,
                "view.event",
                json!({
                    "instance": "s1",
                    "view": "settings",
                    "workspace": "ws1",
                    "event": {
                        "target": "btn-sync-now",
                        "type": "click",
                        "fields": {
                            "field-base-url": "https://wiki.example.com",
                            "field-api-token": "ol_api_secret",
                            "field-collection-id": "col-eng",
                            "field-target-folder": "Outline"
                        }
                    }
                }),
            )
            .unwrap();

        let listed = host.documents_list(Some("ws1")).unwrap();
        assert_eq!(listed.len(), 3);
        let root = listed.iter().find(|d| d.title == "Engineering").unwrap();
        let child = listed.iter().find(|d| d.title == "Backend").unwrap();
        let grand = listed.iter().find(|d| d.title == "Auth").unwrap();
        assert_eq!(root.path, "Outline/Engineering");
        assert_eq!(child.path, "Outline/Engineering/Backend");
        assert_eq!(grand.path, "Outline/Engineering/Backend/Auth");

        let updates = &host.state.borrow().progress_updates;
        assert!(updates.len() >= 5);
        assert!(
            updates
                .iter()
                .any(|(_, cur, tot)| *cur == Some(1) && *tot == Some(3))
        );
        assert!(
            updates
                .iter()
                .any(|(_, cur, tot)| *cur == Some(3) && *tot == Some(3))
        );
        assert_eq!(updates.last().unwrap().0, "");
    }

    #[test]
    fn paginates_past_archived_page_and_fetches_missing_tree_nodes_with_hierarchy() {
        let host = MockHost::new();
        {
            let mut st = host.state.borrow_mut();
            st.documents_list_page_limit = Some(2);
            st.omit_parent_in_documents_list = true;
            st.archived_doc_ids.insert("d-1-arch1".into());
            st.archived_doc_ids.insert("d-2-arch2".into());
            st.omit_from_documents_list.insert("d-4-grand".into());
        }
        host.add_remote_doc("d-0-root", "col-eng", None, "Handbook", "Root");
        host.add_remote_doc("d-1-arch1", "col-eng", None, "Old1", "Archived 1");
        host.add_remote_doc("d-2-arch2", "col-eng", None, "Old2", "Archived 2");
        host.add_remote_doc(
            "d-3-child",
            "col-eng",
            Some("d-0-root"),
            "Onboarding",
            "Child",
        );
        host.add_remote_doc(
            "d-4-grand",
            "col-eng",
            Some("d-3-child"),
            "Laptop",
            "Grandchild fetched via documents.info",
        );

        let cfg = OutlineConfig {
            base_url: "https://wiki.example.com".into(),
            collection_id: "col-eng".into(),
            target_folder: "Outline".into(),
            sync_mode: SyncMode::PullOnly,
            ..OutlineConfig::default()
        };
        let client = OutlineClient::new(&host, cfg.base_url.clone(), "ol_api_secret");
        let summary = synchronize_workspace(&host, &client, "ws1", &cfg, "en").unwrap();

        // All 3 active docs imported (page 2 had only archived docs; d-4-grand was absent from documents.list).
        // Note: d-1-arch1 and d-2-arch2 are in `tree` as active in MockHost's get_document unless archived,
        // so verify the 3 target docs have exact nested paths.
        assert_eq!(summary.remaining, 0);
        assert_eq!(summary.failed_remote, 0);

        let listed = host.documents_list(Some("ws1")).unwrap();
        let root = listed.iter().find(|d| d.title == "Handbook").unwrap();
        let child = listed.iter().find(|d| d.title == "Onboarding").unwrap();
        let grand = listed.iter().find(|d| d.title == "Laptop").unwrap();
        assert_eq!(root.path, "Outline/Handbook");
        assert_eq!(child.path, "Outline/Handbook/Onboarding");
        assert_eq!(grand.path, "Outline/Handbook/Onboarding/Laptop");
    }

    #[test]
    fn yields_on_time_budget_with_checkpoint_and_resumes_cleanly() {
        let host = MockHost::new();
        {
            let mut st = host.state.borrow_mut();
            st.clock_ms = 1_000_000;
            // Advance 6s per time_now() call so first sync yields after importing 1 doc
            // under the 15s chunk budget.
            st.clock_step_ms = 6_000;
        }
        host.add_remote_doc("d1", "col-eng", None, "Parent", "Root body");
        host.add_remote_doc("d2", "col-eng", Some("d1"), "Child A", "Body A");
        host.add_remote_doc("d3", "col-eng", Some("d1"), "Child B", "Body B");
        host.add_remote_doc("d4", "col-eng", Some("d2"), "Grandchild", "Body G");

        let cfg = OutlineConfig {
            base_url: "https://wiki.example.com".into(),
            collection_id: "col-eng".into(),
            target_folder: "Outline".into(),
            sync_mode: SyncMode::PullOnly,
            ..OutlineConfig::default()
        };
        let client = OutlineClient::new(&host, cfg.base_url.clone(), "ol_api_secret");

        let first = synchronize_workspace(&host, &client, "ws1", &cfg, "en").unwrap();
        assert!(first.created_local >= 1);
        assert!(first.remaining >= 1);
        assert_eq!(first.remote_total, 4);
        assert_eq!(first.synced_total, first.created_local);
        assert_eq!(first.created_local + first.remaining, 4);

        // Second sync resumes from checkpointed state and imports all remaining nested docs,
        // reporting continuous overall progress (e.g. 3/4, 4/4) instead of resetting to 1/2.
        host.state.borrow_mut().progress_updates.clear();
        host.state.borrow_mut().clock_step_ms = 1_000;
        let second = synchronize_workspace(&host, &client, "ws1", &cfg, "en").unwrap();
        assert_eq!(second.remaining, 0);
        assert_eq!(second.remote_total, 4);
        assert_eq!(second.synced_total, 4);
        assert_eq!(first.created_local + second.created_local, 4);
        assert!(
            host.state
                .borrow()
                .progress_updates
                .iter()
                .any(|(_, cur, tot)| *cur == Some(4) && *tot == Some(4))
        );

        let listed = host.documents_list(Some("ws1")).unwrap();
        assert_eq!(listed.len(), 4);
        assert_eq!(
            listed
                .iter()
                .find(|d| d.title == "Grandchild")
                .unwrap()
                .path,
            "Outline/Parent/Child A/Grandchild"
        );
    }

    #[test]
    fn pull_only_reimports_locally_deleted_docs_and_reset_state_clears_exclusions() {
        let host = MockHost::new();
        host.add_remote_doc("d1", "col-eng", None, "Spec", "Content");

        // 1. PullOnly: deleting locally does NOT blacklist the doc.
        let pull_cfg = OutlineConfig {
            base_url: "https://wiki.example.com".into(),
            collection_id: "col-eng".into(),
            target_folder: "Outline".into(),
            sync_mode: SyncMode::PullOnly,
            ..OutlineConfig::default()
        };
        let client = OutlineClient::new(&host, pull_cfg.base_url.clone(), "ol_api_secret");
        let s1 = synchronize_workspace(&host, &client, "ws1", &pull_cfg, "en").unwrap();
        assert_eq!(s1.created_local, 1);

        host.state.borrow_mut().docs.clear();
        let s2 = synchronize_workspace(&host, &client, "ws1", &pull_cfg, "en").unwrap();
        assert_eq!(s2.created_local, 1);
        assert_eq!(host.documents_list(Some("ws1")).unwrap().len(), 1);

        // 2. Bidirectional: deleting locally blacklists it until btn-reset-state is clicked.
        let mut plugin = OutlinePlugin::default();
        plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "s1", "view": "settings", "place": "settings", "workspace": "ws1" }),
            )
            .unwrap();
        let bidi_cfg = OutlineConfig {
            sync_mode: SyncMode::Bidirectional,
            ..pull_cfg
        };
        host.state.borrow_mut().docs.clear();
        let s3 = synchronize_workspace(&host, &client, "ws1", &bidi_cfg, "en").unwrap();
        assert_eq!(s3.created_local, 0);

        let reset = plugin
            .handle_with_host(
                &host,
                "view.event",
                json!({
                    "instance": "s1",
                    "view": "settings",
                    "workspace": "ws1",
                    "event": { "target": "btn-reset-state", "type": "click" }
                }),
            )
            .unwrap();
        assert_eq!(reset["data"]["status_kind"], "ok");

        let s4 = synchronize_workspace(&host, &client, "ws1", &bidi_cfg, "en").unwrap();
        assert_eq!(s4.created_local, 1);
    }

    #[test]
    fn failed_images_are_skipped_and_continuation_completes_without_infinite_loop() {
        let host = MockHost::new();
        host.add_remote_doc(
            "d-broken",
            "col-eng",
            None,
            "Broken Images",
            "![missing](/api/attachments.redirect?id=missing-404)",
        );

        let cfg = OutlineConfig {
            base_url: "https://wiki.example.com".into(),
            collection_id: "col-eng".into(),
            target_folder: "Outline".into(),
            sync_mode: SyncMode::PullOnly,
            ..OutlineConfig::default()
        };
        let client = OutlineClient::new(&host, cfg.base_url.clone(), "ol_api_secret");

        // First sync imports the document and attempts the 404 image once -> recorded as skipped.
        let mut cache = None;
        let first =
            synchronize_workspace_with_cache(&host, &client, "ws1", &cfg, "en", &mut cache, false)
                .unwrap();
        assert_eq!(first.created_local, 1);
        assert_eq!(first.images_failed, 1);
        assert_eq!(first.remaining_images, 0);
        assert!(!first.has_more());

        // Second sync must NOT retry the 404 image again!
        let second =
            synchronize_workspace_with_cache(&host, &client, "ws1", &cfg, "en", &mut cache, false)
                .unwrap();
        assert_eq!(second.images_failed, 0);
        assert_eq!(second.remaining_images, 0);
        assert!(!second.has_more());
    }

    #[test]
    fn rate_limit_and_denied_redirect_do_not_permanently_blacklist_images() {
        let host = MockHost::new();
        let png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];
        host.add_remote_image(
            "img-s3",
            "shot.png",
            "image/png",
            png,
            Some("https://s3.example.com/bucket/shot.png"),
        );
        host.add_remote_doc(
            "d-img",
            "col-eng",
            None,
            "With S3 Image",
            "![shot](/api/attachments.redirect?id=img-s3)",
        );

        let cfg = OutlineConfig {
            base_url: "https://wiki.example.com".into(),
            collection_id: "col-eng".into(),
            target_folder: "Outline".into(),
            sync_mode: SyncMode::PullOnly,
            ..OutlineConfig::default()
        };
        let client = OutlineClient::new(&host, cfg.base_url.clone(), "ol_api_secret");

        // 1. Simulate HTTP 429 rate limit -> yields with backoff, does NOT blacklist.
        host.state.borrow_mut().rate_limit_images_remaining = 1;
        let mut cache = None;
        let s1 =
            synchronize_workspace_with_cache(&host, &client, "ws1", &cfg, "en", &mut cache, false)
                .unwrap();
        assert_eq!(s1.created_local, 1);
        assert_eq!(s1.images_imported, 0);
        assert_eq!(s1.images_failed, 0);
        assert_eq!(s1.remaining_images, 1);
        assert_eq!(s1.continue_delay_ms, 2_000);
        assert!(s1.should_continue());

        // 2. Simulate denied S3 redirect origin -> pauses for permission, surfaces exact origin, does NOT blacklist.
        host.state.borrow_mut().deny_redirect_origin = true;
        let s2 =
            synchronize_workspace_with_cache(&host, &client, "ws1", &cfg, "en", &mut cache, true)
                .unwrap();
        assert!(s2.paused_for_permission);
        assert!(!s2.should_continue());
        assert!(s2.denied_origins.contains("https://s3.example.com"));
        assert_eq!(s2.images_failed, 0);

        // 3. User grants S3 origin and syncs again -> image imports cleanly!
        host.state.borrow_mut().deny_redirect_origin = false;
        let s3 =
            synchronize_workspace_with_cache(&host, &client, "ws1", &cfg, "en", &mut cache, false)
                .unwrap();
        assert_eq!(s3.images_imported, 1);
        assert_eq!(s3.remaining_images, 0);
        assert!(!s3.has_more());
    }
}
