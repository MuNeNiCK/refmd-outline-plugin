//! Outline Wiki bidirectional synchronization, note publishing, and search-import
//! plugin for RefMD (`me.munenick.outline`).

pub mod config;
pub mod host_bridge;
pub mod merge;
pub mod outline;
pub mod sync;

use std::collections::BTreeMap;

use refmd_plugin_sdk::host::{OpenTarget, ViewAnswer};
use refmd_plugin_sdk::{Error, Plugin, view_key};
use serde_json::{Value, json};

use crate::config::{
    CachedCollection, OutlineConfig, SyncMode, load_api_token, load_effective_config,
    load_workspace_state, normalize_base_url, normalize_folder_path, save_api_token,
    save_effective_config,
};
use crate::host_bridge::{HostApi, SdkHost};
use crate::outline::OutlineClient;
use crate::sync::{
    import_and_open_outline_document, is_markdown_kind, publish_single_document,
    pull_single_document, reinclude_excluded_notes, synchronize_workspace, unlink_single_document,
};

refmd_plugin_sdk::manifest!(include_str!("../manifest.json"));

refmd_plugin_sdk::locales! {
    "en" => include_str!("../locales/en.json"),
    "ja" => include_str!("../locales/ja.json"),
}

refmd_plugin_sdk::templates! {
    "settings" => include_str!("../templates/settings.html"),
    "panel" => include_str!("../templates/panel.html"),
}

refmd_plugin_sdk::style!(include_str!("../style.css"));

refmd_plugin_sdk::plugin!(crate::OutlinePlugin);

const CHOICE_PUBLISH_PREFIX: &str = "publish-collection:";
const CHOICE_SEARCH_PREFIX: &str = "search-outline:";

#[derive(Clone, Debug, Default)]
struct SettingsDraft {
    workspace: Option<String>,
    config: OutlineConfig,
    pending_token: String,
    status_message: String,
    status_kind: String,
}

#[derive(Clone, Debug, Default)]
struct PanelState {
    workspace: Option<String>,
    status_message: String,
    status_kind: String,
}

#[derive(Default)]
pub struct OutlinePlugin {
    language: String,
    active_workspace: Option<String>,
    settings_views: BTreeMap<String, SettingsDraft>,
    panel_views: BTreeMap<String, PanelState>,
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
            "choice.query" => self.handle_choice_query(host, &params),
            "choice.chosen" => self.handle_choice_chosen(host, &params),
            "view.open" => self.handle_view_open(host, &params),
            "view.event" => self.handle_view_event(host, &params),
            "view.theme" => self.handle_view_theme(host, &params),
            "view.close" => {
                let key = view_key(&params);
                self.settings_views.remove(&key);
                self.panel_views.remove(&key);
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
        config: &OutlineConfig,
        override_token: Option<&str>,
    ) -> Result<OutlineClient<'a, H>, Error> {
        let token = match override_token.map(str::trim).filter(|s| !s.is_empty()) {
            Some(tok) => tok.to_owned(),
            None => load_api_token(host)?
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
        let workspace = self.resolve_workspace(host, params);

        match cmd {
            "open-panel" => {
                host.workspace_open(&OpenTarget {
                    view: Some("outline-panel".to_owned()),
                    place: Some("sidebar".to_owned()),
                    ..OpenTarget::default()
                })?;
                Ok(Value::Null)
            }
            "sync-now" => {
                let ws = workspace.ok_or_else(|| Error::invalid("No active workspace found"))?;
                let cfg = load_effective_config(host, Some(&ws))?;
                if cfg.collection_id.trim().is_empty() {
                    let msg = locale::t(self.lang(), "error.missing_collection");
                    self.notify_best_effort(host, &msg);
                    return Err(Error::invalid(msg));
                }
                let client = self.client_for(host, &cfg, None)?;
                let summary = synchronize_workspace(host, &client, &ws, &cfg)?;
                let msg = self.format_sync_summary(&summary);
                self.notify_best_effort(host, &msg);
                Ok(Value::Null)
            }
            "publish-note" => {
                let doc_id = params["document"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        Error::invalid(locale::t(self.lang(), "error.missing_document"))
                    })?;
                let cfg = load_effective_config(host, workspace.as_deref())?;
                let client = self.client_for(host, &cfg, None)?;

                if cfg.collection_id.trim().is_empty() {
                    // Check if document is already linked; if not, open collection picker!
                    if let Ok(res) =
                        publish_single_document(host, &client, doc_id, None, cfg.publish_on_create)
                    {
                        let key = if res.created {
                            "notify.published"
                        } else {
                            "notify.updated"
                        };
                        let msg = locale::t_with(self.lang(), key, &[("title", &res.title)]);
                        self.notify_best_effort(host, &msg);
                        return Ok(Value::Null);
                    }
                    return self.open_collection_choice(host, &cfg, doc_id);
                }

                let res = publish_single_document(
                    host,
                    &client,
                    doc_id,
                    Some(&cfg.collection_id),
                    cfg.publish_on_create,
                )?;
                let key = if res.created {
                    "notify.published"
                } else {
                    "notify.updated"
                };
                let msg = locale::t_with(self.lang(), key, &[("title", &res.title)]);
                self.notify_best_effort(host, &msg);
                Ok(Value::Null)
            }
            "publish-to-collection" => {
                let doc_id = params["document"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        Error::invalid(locale::t(self.lang(), "error.missing_document"))
                    })?;
                let cfg = load_effective_config(host, workspace.as_deref())?;
                self.open_collection_choice(host, &cfg, doc_id)
            }
            "pull-note" => {
                let doc_id = params["document"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        Error::invalid(locale::t(self.lang(), "error.missing_document"))
                    })?;
                let cfg = load_effective_config(host, workspace.as_deref())?;
                let client = self.client_for(host, &cfg, None)?;
                let (title, had_conflict) = pull_single_document(host, &client, doc_id)?;
                let msg = if had_conflict {
                    locale::t_with(self.lang(), "notify.sync_conflicts", &[("conflicts", "1")])
                } else {
                    locale::t_with(self.lang(), "notify.pulled", &[("title", &title)])
                };
                self.notify_best_effort(host, &msg);
                Ok(Value::Null)
            }
            "unlink-note" => {
                let doc_id = params["document"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        Error::invalid(locale::t(self.lang(), "error.missing_document"))
                    })?;
                let title = unlink_single_document(host, doc_id)?;
                let msg = locale::t_with(self.lang(), "notify.unlinked", &[("title", &title)]);
                self.notify_best_effort(host, &msg);
                Ok(Value::Null)
            }
            "search-import" => {
                let ws = workspace.ok_or_else(|| Error::invalid("No active workspace found"))?;
                let cfg = load_effective_config(host, Some(&ws))?;
                let client = self.client_for(host, &cfg, None)?;
                let initial_hits = client.search_documents("", None, 25)?;
                let items: Vec<Value> = initial_hits
                    .into_iter()
                    .map(|hit| {
                        json!({
                            "id": hit.document.id,
                            "label": hit.document.title,
                            "detail": hit.context_snippet,
                        })
                    })
                    .collect();
                Ok(json!({
                    "choice": {
                        "id": format!("{CHOICE_SEARCH_PREFIX}{ws}"),
                        "placeholder": locale::t(self.lang(), "choice.search_outline"),
                        "search": "dynamic",
                        "items": items,
                    }
                }))
            }
            _ => Err(Error::new("not_found", cmd)),
        }
    }

    fn open_collection_choice<H: HostApi>(
        &self,
        host: &H,
        cfg: &OutlineConfig,
        doc_id: &str,
    ) -> Result<Value, Error> {
        let client = self.client_for(host, cfg, None)?;
        let collections = client.list_collections()?;
        let items: Vec<Value> = collections
            .into_iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "label": c.name,
                    "detail": c.description.unwrap_or_default(),
                })
            })
            .collect();
        Ok(json!({
            "choice": {
                "id": format!("{CHOICE_PUBLISH_PREFIX}{doc_id}"),
                "placeholder": locale::t(self.lang(), "choice.pick_collection"),
                "search": "filter",
                "items": items,
            }
        }))
    }

    fn handle_choice_query<H: HostApi>(&self, host: &H, params: &Value) -> Result<Value, Error> {
        let choice_id = params["choice"].as_str().unwrap_or_default();
        let query = params["query"].as_str().unwrap_or_default();

        if let Some(ws) = choice_id.strip_prefix(CHOICE_SEARCH_PREFIX) {
            let cfg = load_effective_config(host, Some(ws))?;
            let client = self.client_for(host, &cfg, None)?;
            let hits = client.search_documents(query, None, 25)?;
            let items: Vec<Value> = hits
                .into_iter()
                .map(|hit| {
                    json!({
                        "id": hit.document.id,
                        "label": hit.document.title,
                        "detail": hit.context_snippet,
                    })
                })
                .collect();
            return Ok(json!({ "items": items }));
        }

        Err(Error::new("not_found", choice_id))
    }

    fn handle_choice_chosen<H: HostApi>(&self, host: &H, params: &Value) -> Result<Value, Error> {
        let choice_id = params["choice"].as_str().unwrap_or_default();
        let item_id = params["item"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::invalid("No item chosen"))?;

        if let Some(doc_id) = choice_id.strip_prefix(CHOICE_PUBLISH_PREFIX) {
            let doc = host.document_get(doc_id)?;
            let cfg = load_effective_config(host, Some(&doc.workspace))?;
            let client = self.client_for(host, &cfg, None)?;
            let res = publish_single_document(
                host,
                &client,
                doc_id,
                Some(item_id),
                cfg.publish_on_create,
            )?;
            let key = if res.created {
                "notify.published"
            } else {
                "notify.updated"
            };
            let msg = locale::t_with(self.lang(), key, &[("title", &res.title)]);
            self.notify_best_effort(host, &msg);
            return Ok(Value::Null);
        }

        if let Some(ws) = choice_id.strip_prefix(CHOICE_SEARCH_PREFIX) {
            let cfg = load_effective_config(host, Some(ws))?;
            let client = self.client_for(host, &cfg, None)?;
            let title =
                import_and_open_outline_document(host, &client, ws, &cfg.target_folder, item_id)?;
            let msg = locale::t_with(self.lang(), "notify.imported", &[("title", &title)]);
            self.notify_best_effort(host, &msg);
            return Ok(Value::Null);
        }

        Err(Error::new("not_found", choice_id))
    }

    fn handle_view_open<H: HostApi>(&mut self, host: &H, params: &Value) -> Result<Value, Error> {
        let key = view_key(params);
        let view_name = params["view"].as_str().unwrap_or_default();
        let place = params["place"].as_str().unwrap_or_default();
        let workspace = self.resolve_workspace(host, params);

        if place == "settings" || view_name == "settings" {
            let cfg = load_effective_config(host, workspace.as_deref())?;
            let draft = SettingsDraft {
                workspace,
                config: cfg,
                pending_token: String::new(),
                status_message: String::new(),
                status_kind: String::new(),
            };
            self.settings_views.insert(key.clone(), draft);
            return self.render_settings_view(host, &key);
        }

        if view_name == "outline-panel" {
            let state = PanelState {
                workspace,
                status_message: String::new(),
                status_kind: String::new(),
            };
            self.panel_views.insert(key.clone(), state);
            return self.render_panel_view(host, &key);
        }

        Err(Error::new("not_found", view_name))
    }

    fn handle_view_theme<H: HostApi>(&mut self, host: &H, params: &Value) -> Result<Value, Error> {
        let key = view_key(params);
        if self.settings_views.contains_key(&key) {
            return self.render_settings_view(host, &key);
        }
        if self.panel_views.contains_key(&key) {
            return self.render_panel_view(host, &key);
        }
        Ok(Value::Null)
    }

    fn handle_view_event<H: HostApi>(&mut self, host: &H, params: &Value) -> Result<Value, Error> {
        let key = view_key(params);
        let view_name = params["view"].as_str().unwrap_or_default();
        let workspace = self.resolve_workspace(host, params);

        if view_name == "settings" || self.settings_views.contains_key(&key) {
            if !self.settings_views.contains_key(&key) {
                let cfg = load_effective_config(host, workspace.as_deref())?;
                self.settings_views.insert(
                    key.clone(),
                    SettingsDraft {
                        workspace,
                        config: cfg,
                        ..SettingsDraft::default()
                    },
                );
            }
            self.apply_settings_event(host, &key, &params["event"]);
            return self.render_settings_view(host, &key);
        }

        if view_name == "outline-panel" || self.panel_views.contains_key(&key) {
            if !self.panel_views.contains_key(&key) {
                self.panel_views.insert(
                    key.clone(),
                    PanelState {
                        workspace,
                        ..PanelState::default()
                    },
                );
            }
            self.apply_panel_event(host, &key, &params["event"]);
            return self.render_panel_view(host, &key);
        }

        Err(Error::new("not_found", view_name))
    }

    fn apply_settings_event<H: HostApi>(&mut self, host: &H, key: &str, event: &Value) {
        let lang = self.lang().to_owned();
        let Some(mut draft) = self.settings_views.get(key).cloned() else {
            return;
        };

        // 1. Merge any changed form fields from `event.fields` and `event.target` + `event.value`
        // so intermediate `change` events never lose unsaved typing in other fields.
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

        // 2. Handle button actions.
        match target {
            "btn-forget-token" if event_type == "click" => {
                draft.pending_token.clear();
                match save_api_token(host, None) {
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
            "btn-test-connection" if event_type == "click" => {
                match normalize_base_url(&draft.config.base_url) {
                    Ok(clean_url) => {
                        draft.config.base_url = clean_url;
                        let typed_tok = std::mem::take(&mut draft.pending_token);
                        if !typed_tok.trim().is_empty()
                            && let Err(err) = save_api_token(host, Some(&typed_tok))
                        {
                            draft.status_kind = "err".to_owned();
                            draft.status_message = err.message;
                            self.settings_views.insert(key.to_owned(), draft);
                            return;
                        }
                        let token_override =
                            (!typed_tok.trim().is_empty()).then_some(typed_tok.as_str());

                        match self.run_test_and_load_collections(
                            host,
                            &draft.config,
                            token_override,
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
                                let _ = save_effective_config(
                                    host,
                                    draft.workspace.as_deref(),
                                    &draft.config,
                                );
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
                    Err(err) => {
                        draft.status_kind = "err".to_owned();
                        draft.status_message = err.message;
                    }
                }
            }
            "btn-load-collections" if event_type == "click" => {
                match normalize_base_url(&draft.config.base_url) {
                    Ok(clean_url) => {
                        draft.config.base_url = clean_url;
                        let typed_tok = std::mem::take(&mut draft.pending_token);
                        if !typed_tok.trim().is_empty() {
                            let _ = save_api_token(host, Some(&typed_tok));
                        }
                        let token_override =
                            (!typed_tok.trim().is_empty()).then_some(typed_tok.as_str());

                        match self
                            .client_for(host, &draft.config, token_override)
                            .and_then(|c| c.list_collections())
                        {
                            Ok(cols) => {
                                draft.config.cached_collections = cols
                                    .into_iter()
                                    .map(|c| CachedCollection {
                                        id: c.id,
                                        name: c.name,
                                    })
                                    .collect();
                                let count = draft.config.cached_collections.len().to_string();
                                let _ = save_effective_config(
                                    host,
                                    draft.workspace.as_deref(),
                                    &draft.config,
                                );
                                draft.status_kind = "ok".to_owned();
                                draft.status_message = locale::t_with(
                                    &lang,
                                    "settings.collections_loaded",
                                    &[("count", &count)],
                                );
                            }
                            Err(err) => {
                                draft.status_kind = "err".to_owned();
                                draft.status_message = err.message;
                            }
                        }
                    }
                    Err(err) => {
                        draft.status_kind = "err".to_owned();
                        draft.status_message = err.message;
                    }
                }
            }
            "btn-save-settings" if event_type == "click" => {
                let typed_tok = std::mem::take(&mut draft.pending_token);
                if !typed_tok.trim().is_empty()
                    && let Err(err) = save_api_token(host, Some(&typed_tok))
                {
                    draft.status_kind = "err".to_owned();
                    draft.status_message = err.message;
                    self.settings_views.insert(key.to_owned(), draft);
                    return;
                }
                match save_effective_config(host, draft.workspace.as_deref(), &draft.config) {
                    Ok(saved) => {
                        draft.config = saved;
                        draft.status_kind = "ok".to_owned();
                        draft.status_message = locale::t(&lang, "settings.saved_ok");
                    }
                    Err(err) => {
                        draft.status_kind = "err".to_owned();
                        draft.status_message = err.message;
                    }
                }
            }
            _ => {}
        }
        self.settings_views.insert(key.to_owned(), draft);
    }

    fn run_test_and_load_collections<H: HostApi>(
        &self,
        host: &H,
        cfg: &OutlineConfig,
        token_override: Option<&str>,
    ) -> Result<(crate::outline::AuthInfo, Vec<CachedCollection>), Error> {
        let client = self.client_for(host, cfg, token_override)?;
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
        let has_token =
            !draft.pending_token.trim().is_empty() || load_api_token(host).ok().flatten().is_some();
        let origin = draft.config.origin();
        let origin_hint =
            locale::t_with(self.lang(), "settings.origin_hint", &[("origin", &origin)]);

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
                "publish_on_create": draft.config.publish_on_create,
                "origin_hint": origin_hint,
                "status_message": draft.status_message,
                "status_kind": draft.status_kind,
            }),
        )
        .to_value()
    }

    fn apply_panel_event<H: HostApi>(&mut self, host: &H, key: &str, event: &Value) {
        let lang = self.lang().to_owned();
        let target = event["target"].as_str().unwrap_or_default();
        let event_type = event["type"].as_str().unwrap_or_default();
        if event_type != "click" {
            return;
        }

        let ws_opt = self
            .panel_views
            .get(key)
            .and_then(|p| p.workspace.clone())
            .or_else(|| self.resolve_workspace(host, &Value::Null));

        match target {
            "panel-sync-now" => {
                let res = (|| -> Result<String, Error> {
                    let ws = ws_opt.ok_or_else(|| Error::invalid("No active workspace"))?;
                    let cfg = load_effective_config(host, Some(&ws))?;
                    if cfg.collection_id.trim().is_empty() {
                        return Err(Error::invalid(locale::t(&lang, "error.missing_collection")));
                    }
                    let client = self.client_for(host, &cfg, None)?;
                    let summary = synchronize_workspace(host, &client, &ws, &cfg)?;
                    let msg = self.format_sync_summary(&summary);
                    self.notify_best_effort(host, &msg);
                    Ok(msg)
                })();
                if let Some(panel) = self.panel_views.get_mut(key) {
                    match res {
                        Ok(msg) => {
                            panel.status_kind = "ok".to_owned();
                            panel.status_message = msg;
                        }
                        Err(err) => {
                            panel.status_kind = "err".to_owned();
                            panel.status_message = err.message;
                        }
                    }
                }
            }
            "panel-test" => {
                let res = (|| -> Result<String, Error> {
                    let cfg = load_effective_config(host, ws_opt.as_deref())?;
                    let (auth, cols) = self.run_test_and_load_collections(host, &cfg, None)?;
                    Ok(locale::t_with(
                        &lang,
                        "settings.connected_as",
                        &[
                            ("team", &auth.team_name),
                            ("user", &auth.user_name),
                            ("count", &cols.len().to_string()),
                        ],
                    ))
                })();
                if let Some(panel) = self.panel_views.get_mut(key) {
                    match res {
                        Ok(msg) => {
                            panel.status_kind = "ok".to_owned();
                            panel.status_message = msg;
                        }
                        Err(err) => {
                            panel.status_kind = "err".to_owned();
                            panel.status_message = err.message;
                        }
                    }
                }
            }
            "panel-reinclude" => {
                if let Some(ws) = ws_opt {
                    let res = reinclude_excluded_notes(host, &ws);
                    if let Some(panel) = self.panel_views.get_mut(key) {
                        match res {
                            Ok(()) => {
                                panel.status_kind = "ok".to_owned();
                                panel.status_message = locale::t(&lang, "settings.saved_ok");
                            }
                            Err(err) => {
                                panel.status_kind = "err".to_owned();
                                panel.status_message = err.message;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn render_panel_view<H: HostApi>(&self, host: &H, key: &str) -> Result<Value, Error> {
        let panel = self.panel_views.get(key).cloned().unwrap_or_default();
        let ws = panel
            .workspace
            .clone()
            .or_else(|| self.resolve_workspace(host, &Value::Null));
        let cfg = load_effective_config(host, ws.as_deref()).unwrap_or_default();
        let has_token = load_api_token(host).ok().flatten().is_some();
        let configured = has_token && !cfg.collection_id.trim().is_empty();

        let ws_state = match ws.as_deref() {
            Some(w) => load_workspace_state(host, w).unwrap_or_default(),
            None => Default::default(),
        };

        let local_docs: BTreeMap<String, _> = match ws.as_deref() {
            Some(w) => host
                .documents_list(Some(w))
                .unwrap_or_default()
                .into_iter()
                .filter(|d| is_markdown_kind(&d.kind))
                .map(|d| (d.document.clone(), d))
                .collect(),
            None => BTreeMap::new(),
        };

        let dummy_client = OutlineClient::new(host, cfg.base_url.clone(), String::new());
        let mut linked_docs: Vec<Value> = ws_state
            .records_by_outline
            .values()
            .filter_map(|rec| {
                let doc = local_docs.get(&rec.refmd_id)?;
                let ext = dummy_client
                    .external_doc_url(&rec.outline_url)
                    .unwrap_or_default();
                Some(json!({
                    "refmd_id": rec.refmd_id,
                    "title": doc.title,
                    "path": if doc.path.is_empty() { doc.title.clone() } else { doc.path.clone() },
                    "revision": rec.last_revision,
                    "external_url": ext,
                }))
            })
            .collect();
        linked_docs.sort_by(|a, b| {
            a["path"]
                .as_str()
                .unwrap_or_default()
                .cmp(b["path"].as_str().unwrap_or_default())
        });

        let collection_label = if !cfg.collection_name.is_empty() {
            cfg.collection_name.clone()
        } else if !cfg.collection_id.is_empty() {
            cfg.collection_id.clone()
        } else {
            "—".to_owned()
        };

        let mode_key = match cfg.sync_mode {
            SyncMode::Bidirectional => "settings.mode_bidirectional",
            SyncMode::PullOnly => "settings.mode_pull_only",
            SyncMode::PushOnly => "settings.mode_push_only",
        };

        ViewAnswer::new(
            "panel",
            json!({
                "configured": configured,
                "base_url": cfg.base_url,
                "collection_label": collection_label,
                "target_folder": cfg.target_folder,
                "mode_label": locale::t(self.lang(), mode_key),
                "tracked_count": linked_docs.len(),
                "excluded_count": ws_state.excluded_refmd_ids.len() + ws_state.excluded_outline_ids.len(),
                "last_sync_ms": ws_state.last_sync_ms,
                "linked_docs": linked_docs,
                "status_message": panel.status_message,
                "status_kind": panel.status_kind,
            }),
        )
        .to_value()
    }

    fn handle_auto_sync_task<H: HostApi>(&self, host: &H) -> Result<Value, Error> {
        let Some(token) = load_api_token(host)? else {
            return Ok(Value::Null);
        };

        // Discover all accessible workspaces from documents and folders.
        let mut workspaces = std::collections::BTreeSet::new();
        if let Ok(docs) = host.documents_list(None) {
            for d in docs {
                if !d.workspace.is_empty() {
                    workspaces.insert(d.workspace);
                }
            }
        }
        if let Ok(folders) = host.folders_list(None) {
            for f in folders {
                if !f.workspace.is_empty() {
                    workspaces.insert(f.workspace);
                }
            }
        }
        if let Some(active) = self.active_workspace.as_ref().filter(|s| !s.is_empty()) {
            workspaces.insert(active.clone());
        }

        for ws in workspaces {
            let Ok(cfg) = load_effective_config(host, Some(&ws)) else {
                continue;
            };
            if !cfg.auto_sync || cfg.collection_id.trim().is_empty() {
                continue;
            }
            let client = OutlineClient::new(host, cfg.base_url.clone(), token.clone());
            if let Ok(summary) = synchronize_workspace(host, &client, &ws, &cfg)
                && summary.conflicts > 0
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
        if summary.conflicts > 0 {
            return locale::t_with(
                self.lang(),
                "notify.sync_conflicts",
                &[("conflicts", &summary.conflicts.to_string())],
            );
        }
        locale::t_with(
            self.lang(),
            "notify.sync_done",
            &[
                ("pulled", &summary.pulled.to_string()),
                ("pushed", &summary.pushed.to_string()),
                ("created_local", &summary.created_local.to_string()),
                ("created_remote", &summary.created_remote.to_string()),
            ],
        )
    }
}

fn merge_fields_into_draft(draft: &mut SettingsDraft, fields: &serde_json::Map<String, Value>) {
    if let Some(url) = fields.get("field-base-url").and_then(Value::as_str) {
        draft.config.base_url = url.trim().to_owned();
    }
    if let Some(tok) = fields.get("field-api-token").and_then(Value::as_str)
        && !tok.trim().is_empty()
    {
        draft.pending_token = tok.trim().to_owned();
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
        }
    }
    if let Some(col_manual) = fields.get("field-collection-id").and_then(Value::as_str)
        && !fields.contains_key("field-collection-select")
    {
        draft.config.collection_id = col_manual.trim().to_owned();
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
    if let Some(pub_new) = fields
        .get("field-publish-on-create")
        .and_then(Value::as_bool)
    {
        draft.config.publish_on_create = pub_new;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use refmd_plugin_sdk::host::{
        CreateDocument, CreatedDocument, CreatedFolder, DataPlace, Document, DocumentSummary,
        EditDocument, FetchRequest, FetchResponse, FolderSummary, OpenTarget,
    };

    use super::*;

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

    #[derive(Default)]
    struct MockState {
        next_id: u64,
        docs: BTreeMap<String, MockLocalDoc>,
        folders: BTreeMap<String, FolderSummary>,
        workspace_data: BTreeMap<String, Value>,
        doc_data: BTreeMap<String, Value>,
        credentials: BTreeMap<String, String>,
        settings: Value,
        notifications: Vec<(String, String)>,
        opened: Vec<OpenTarget>,
        remote_collections: Vec<(String, String)>,
        remote_docs: BTreeMap<String, MockRemoteDoc>,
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

        fn folder_path(&self, folder_id: Option<&str>) -> String {
            let Some(fid) = folder_id else {
                return String::new();
            };
            let st = self.state.borrow();
            st.folders
                .get(fid)
                .map(|f| f.path.clone())
                .unwrap_or_default()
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
            Ok(self.state.borrow().credentials.get(name).cloned())
        }

        fn credential_set(&self, name: &str, value: Option<&str>) -> Result<(), Error> {
            let mut st = self.state.borrow_mut();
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
                "documents.list" => {
                    let cid = payload["collectionId"].as_str();
                    let offset = payload["offset"].as_u64().unwrap_or(0) as usize;
                    let limit = payload["limit"].as_u64().unwrap_or(100) as usize;
                    let docs: Vec<Value> = st
                        .remote_docs
                        .values()
                        .filter(|d| cid.is_none_or(|c| d.collection_id == c))
                        .skip(offset)
                        .take(limit)
                        .map(remote_to_json)
                        .collect();
                    json!({ "data": docs })
                }
                "documents.info" => {
                    let id = payload["id"].as_str().unwrap_or_default();
                    let Some(doc) = st.remote_docs.get(id) else {
                        return Ok(FetchResponse {
                            status: 404,
                            headers: json!({}),
                            body: Some(STANDARD.encode(r#"{"ok":false,"message":"Not found"}"#)),
                        });
                    };
                    json!({ "data": remote_to_json(doc) })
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
                "documents.search" => {
                    let q = payload["query"].as_str().unwrap_or_default().to_lowercase();
                    let hits: Vec<Value> = st
                        .remote_docs
                        .values()
                        .filter(|d| {
                            d.title.to_lowercase().contains(&q)
                                || d.text.to_lowercase().contains(&q)
                        })
                        .map(|d| {
                            json!({
                                "context": format!("Matched <b>{}</b>", d.title),
                                "document": remote_to_json(d),
                            })
                        })
                        .collect();
                    json!({ "data": hits })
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

        fn workspace_open(&self, target: &OpenTarget) -> Result<(), Error> {
            self.state.borrow_mut().opened.push(target.clone());
            Ok(())
        }

        fn settings_get_raw(&self) -> Result<Value, Error> {
            Ok(self.state.borrow().settings.clone())
        }

        fn settings_set_raw(&self, value: &Value) -> Result<(), Error> {
            self.state.borrow_mut().settings = value.clone();
            Ok(())
        }

        fn time_now(&self) -> Result<u64, Error> {
            Ok(1_765_000_000_000)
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

        // 1. Open settings view, test connection with typed URL + token, select collection, and save.
        let opened = plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "s1", "view": "settings", "place": "settings", "workspace": "ws1" }),
            )
            .unwrap();
        assert_eq!(opened["template"], "settings");
        assert_eq!(opened["data"]["has_token"], false);

        let after_test = plugin
            .handle_with_host(
                &host,
                "view.event",
                json!({
                    "instance": "s1",
                    "view": "settings",
                    "workspace": "ws1",
                    "event": {
                        "target": "btn-test-connection",
                        "type": "click",
                        "fields": {
                            "field-base-url": "https://app.getoutline.com/",
                            "field-api-token": "ol_api_secret"
                        }
                    }
                }),
            )
            .unwrap();
        assert_eq!(after_test["data"]["has_token"], true);
        assert_eq!(
            after_test["data"]["collections"].as_array().unwrap().len(),
            2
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

        // 2. Run initial sync -> imports both `Outline/Architecture` and nested `Outline/Architecture/API Spec`.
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

        // 3. Create a new local note inside `Outline` AND make concurrent non-overlapping edits
        // to `Architecture` on both RefMD and Outline!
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

        // Verify clean 3-way merge propagated to BOTH RefMD and Outline, and Runbook pushed to Outline!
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

        // 4. Test conflicting edits -> conflict markers written locally in RefMD, NOT pushed to Outline!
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
            "conflict markers must never overwrite the live Outline document"
        );
    }

    #[test]
    fn search_import_and_publish_to_collection_choices_work() {
        let host = MockHost::new();
        host.credential_set(config::CREDENTIAL_KEY_DEFAULT, Some("ol_api_secret"))
            .unwrap();
        host.add_remote_doc(
            "out-onboard",
            "col-ops",
            None,
            "Onboarding Guide",
            "Welcome aboard!",
        );

        // Create a standalone local note outside the sync folder and publish it via collection picker.
        let standalone = host
            .document_create(&CreateDocument {
                workspace: "ws1".into(),
                title: "Incident Postmortem".into(),
                kind: None,
                parent: None,
                text: Some("Root cause analysis".into()),
            })
            .unwrap();

        let mut plugin = OutlinePlugin::default();
        let choice = plugin
            .handle_with_host(
                &host,
                "command.run",
                json!({
                    "command": "publish-to-collection",
                    "workspace": "ws1",
                    "document": standalone.document,
                }),
            )
            .unwrap();
        let choice_id = choice["choice"]["id"].as_str().unwrap().to_owned();
        assert_eq!(choice["choice"]["items"].as_array().unwrap().len(), 2);

        plugin
            .handle_with_host(
                &host,
                "choice.chosen",
                json!({ "choice": choice_id, "item": "col-ops" }),
            )
            .unwrap();
        assert!(
            host.state
                .borrow()
                .remote_docs
                .values()
                .any(|d| d.title == "Incident Postmortem" && d.collection_id == "col-ops")
        );

        // Dynamic search & import choice flow.
        let search_choice = plugin
            .handle_with_host(
                &host,
                "command.run",
                json!({ "command": "search-import", "workspace": "ws1" }),
            )
            .unwrap();
        let search_id = search_choice["choice"]["id"].as_str().unwrap().to_owned();

        let queried = plugin
            .handle_with_host(
                &host,
                "choice.query",
                json!({ "choice": search_id, "query": "Onboarding" }),
            )
            .unwrap();
        let items = queried["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], "out-onboard");
        assert_eq!(items[0]["detail"], "Matched Onboarding Guide");

        plugin
            .handle_with_host(
                &host,
                "choice.chosen",
                json!({ "choice": search_id, "item": "out-onboard" }),
            )
            .unwrap();

        let opened = &host.state.borrow().opened;
        assert_eq!(opened.len(), 1);
        let imported_doc_id = opened[0].document.as_deref().unwrap().to_owned();
        let imported_doc = host.document_get(&imported_doc_id).unwrap();
        assert_eq!(imported_doc.title, "Onboarding Guide");
        assert_eq!(imported_doc.text, "Welcome aboard!");
        let parent_id = host.state.borrow().docs[&imported_doc_id].parent.clone();
        assert_eq!(host.folder_path(parent_id.as_deref()), "Outline");
    }
}
