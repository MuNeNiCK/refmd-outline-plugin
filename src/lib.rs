//! Outline Wiki collection synchronization plugin for RefMD (`me.munenick.outline`).

pub mod config;
pub mod host_bridge;
pub mod merge;
pub mod outline;
pub mod sync;

use std::collections::BTreeMap;

use refmd_plugin_sdk::host::ViewAnswer;
use refmd_plugin_sdk::{Error, Plugin, view_key};
use serde_json::{Value, json};

use crate::config::{
    CachedCollection, OutlineConfig, SyncMode, load_api_token, load_config, normalize_base_url,
    normalize_folder_path, sanitize_api_token, save_api_token, save_config,
};
use crate::host_bridge::{HostApi, SdkHost};
use crate::outline::OutlineClient;
use crate::sync::synchronize_workspace;

refmd_plugin_sdk::manifest!(include_str!("../manifest.json"));

refmd_plugin_sdk::locales! {
    "en" => include_str!("../locales/en.json"),
    "ja" => include_str!("../locales/ja.json"),
}

refmd_plugin_sdk::templates! {
    "settings" => include_str!("../templates/settings.html"),
}

refmd_plugin_sdk::style!(include_str!("../style.css"));

refmd_plugin_sdk::plugin!(crate::OutlinePlugin);

#[derive(Clone, Debug, Default)]
struct SettingsDraft {
    workspace: Option<String>,
    config: OutlineConfig,
    saved_base_url: String,
    pending_token: String,
    status_message: String,
    status_kind: String,
}

#[derive(Default)]
pub struct OutlinePlugin {
    language: String,
    active_workspace: Option<String>,
    settings_views: BTreeMap<String, SettingsDraft>,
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
        let token = match override_token.and_then(sanitize_api_token) {
            Some(tok) => tok,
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
        if cmd != "sync-now" {
            return Err(Error::new("not_found", cmd));
        }

        let ws = self
            .resolve_workspace(host, params)
            .ok_or_else(|| Error::invalid(locale::t(self.lang(), "error.missing_workspace")))?;
        let cfg = load_config(host, Some(&ws))?;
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

    fn handle_view_open<H: HostApi>(&mut self, host: &H, params: &Value) -> Result<Value, Error> {
        let key = view_key(params);
        let view_name = params["view"].as_str().unwrap_or_default();
        let place = params["place"].as_str().unwrap_or_default();

        if place == "settings" || view_name == "settings" {
            let workspace = self.resolve_workspace(host, params);
            let cfg = load_config(host, workspace.as_deref())?;
            let saved_base_url = cfg.base_url.clone();
            let draft = SettingsDraft {
                workspace,
                config: cfg,
                saved_base_url,
                pending_token: String::new(),
                status_message: String::new(),
                status_kind: String::new(),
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
            if !self.settings_views.contains_key(&key) {
                let workspace = self.resolve_workspace(host, params);
                let cfg = load_config(host, workspace.as_deref())?;
                let saved_base_url = cfg.base_url.clone();
                self.settings_views.insert(
                    key.clone(),
                    SettingsDraft {
                        workspace,
                        config: cfg,
                        saved_base_url,
                        ..SettingsDraft::default()
                    },
                );
            }
            self.apply_settings_event(host, &key, &params["event"]);
            return self.render_settings_view(host, &key);
        }

        Err(Error::new("not_found", view_name))
    }

    /// Persists the current draft config (and pending API token if present).
    /// Always saves `OutlineConfig` via `settings.set` first so URL/folder/mode
    /// changes are never lost if `credentials` is not yet granted.
    fn persist_draft<H: HostApi>(
        host: &H,
        draft: &mut SettingsDraft,
    ) -> Result<Option<String>, Error> {
        let clean_url = normalize_base_url(&draft.config.base_url)?;
        if !draft.saved_base_url.is_empty() && clean_url != draft.saved_base_url {
            draft.config.cached_collections.clear();
        }
        draft.config.base_url = clean_url;
        let saved = save_config(host, &draft.config)?;
        draft.saved_base_url = saved.base_url.clone();
        draft.config = saved;

        let mut persisted_token = None;
        if let Some(tok) = sanitize_api_token(&draft.pending_token) {
            save_api_token(host, Some(&tok))?;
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
            "btn-connect" if event_type == "click" => {
                // Save URL & config first so a failing token or network call never loses typed settings.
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
                        if let Ok(saved) = save_config(host, &draft.config) {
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
            "btn-sync-now" if event_type == "click" => {
                let res = (|| -> Result<String, Error> {
                    let typed_token = Self::persist_draft(host, &mut draft)?;
                    if draft.config.collection_id.trim().is_empty() {
                        return Err(Error::invalid(locale::t(&lang, "error.missing_collection")));
                    }
                    let ws = draft
                        .workspace
                        .clone()
                        .or_else(|| self.resolve_workspace(host, &Value::Null))
                        .ok_or_else(|| {
                            Error::invalid(locale::t(&lang, "error.missing_workspace"))
                        })?;
                    let client = self.client_for(host, &draft.config, typed_token.as_deref())?;
                    let summary = synchronize_workspace(host, &client, &ws, &draft.config)?;
                    let msg = self.format_sync_summary(&summary);
                    self.notify_best_effort(host, &msg);
                    Ok(msg)
                })();
                match res {
                    Ok(msg) => {
                        draft.status_kind = "ok".to_owned();
                        draft.status_message = msg;
                    }
                    Err(err) => {
                        draft.status_kind = "err".to_owned();
                        draft.status_message = err.message;
                    }
                }
            }
            _ if event_type == "change" => {
                // Auto-save valid edits immediately so closing Settings never loses URL/settings.
                if let Err(err) = Self::persist_draft(host, &mut draft) {
                    draft.status_kind = "err".to_owned();
                    draft.status_message = err.message;
                } else {
                    draft.status_kind.clear();
                    draft.status_message.clear();
                }
            }
            _ => {}
        }
        self.settings_views.insert(key.to_owned(), draft);
    }

    fn run_connect_and_load_collections<H: HostApi>(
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
        let has_token = load_api_token(host).ok().flatten().is_some();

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
            }),
        )
        .to_value()
    }

    fn handle_auto_sync_task<H: HostApi>(&self, host: &H) -> Result<Value, Error> {
        let Some(token) = load_api_token(host)? else {
            return Ok(Value::Null);
        };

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
            let Ok(cfg) = load_config(host, Some(&ws)) else {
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
    use refmd_plugin_sdk::host::{
        CreateDocument, CreatedDocument, CreatedFolder, DataPlace, Document, DocumentSummary,
        EditDocument, FetchRequest, FetchResponse, FolderSummary,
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
        deny_credentials: bool,
        deny_network: bool,
        settings: Value,
        notifications: Vec<(String, String)>,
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

        // 1. Open settings view, connect with typed URL + token (with accidental "Bearer " prefix),
        // select collection, and save.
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
        assert_eq!(
            after_connect["data"]["collections"]
                .as_array()
                .unwrap()
                .len(),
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
    fn url_persists_on_change_and_even_when_connect_fails_or_reopened_across_workspaces() {
        let host = MockHost::new();
        // Seed a stale legacy v0.1.0 workspace config in `ws-old` to prove it never overrides `settings.get`.
        let stale_ws_state = config::WorkspaceSyncState {
            config: Some(OutlineConfig {
                base_url: "https://stale.example.com".into(),
                ..OutlineConfig::default()
            }),
            ..Default::default()
        };
        config::save_workspace_state(&host, "ws-old", &stale_ws_state).unwrap();

        let mut plugin = OutlinePlugin::default();

        // 1. Open settings WITHOUT a workspace (typical personal plugin Settings flow) and type a custom URL.
        plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "s1", "view": "settings", "place": "settings" }),
            )
            .unwrap();

        // Simulate `change` event on URL field -> must persist immediately without clicking Save.
        plugin
            .handle_with_host(
                &host,
                "view.event",
                json!({
                    "instance": "s1",
                    "view": "settings",
                    "event": {
                        "target": "field-base-url",
                        "type": "change",
                        "value": "https://memo.example.org/",
                        "fields": { "field-base-url": "https://memo.example.org/" }
                    }
                }),
            )
            .unwrap();

        // Close and reopen Settings in `ws-old` -> must still show `https://memo.example.org`, NOT stale ws config.
        plugin
            .handle_with_host(&host, "view.close", json!({ "instance": "s1" }))
            .unwrap();
        let reopened = plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "s2", "view": "settings", "place": "settings", "workspace": "ws-old" }),
            )
            .unwrap();
        assert_eq!(reopened["data"]["base_url"], "https://memo.example.org");

        // 2. Even when credentials/network are denied during Connect, a new URL typed into the form must persist!
        host.state.borrow_mut().deny_credentials = true;
        let failed_connect = plugin
            .handle_with_host(
                &host,
                "view.event",
                json!({
                    "instance": "s2",
                    "view": "settings",
                    "event": {
                        "target": "btn-connect",
                        "type": "click",
                        "fields": {
                            "field-base-url": "https://outline.internal.test",
                            "field-api-token": "ol_api_secret"
                        }
                    }
                }),
            )
            .unwrap();
        assert_eq!(failed_connect["data"]["status_kind"], "err");
        assert_eq!(failed_connect["data"]["has_token"], false);

        plugin
            .handle_with_host(&host, "view.close", json!({ "instance": "s2" }))
            .unwrap();
        let reopened_after_err = plugin
            .handle_with_host(
                &host,
                "view.open",
                json!({ "instance": "s3", "view": "settings", "place": "settings" }),
            )
            .unwrap();
        assert_eq!(
            reopened_after_err["data"]["base_url"],
            "https://outline.internal.test"
        );
    }

    #[test]
    fn sync_now_button_inside_settings_runs_sync() {
        let host = MockHost::new();
        host.add_remote_doc("out-1", "col-eng", None, "Hello", "From Outline");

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
        assert_eq!(host.documents_list(Some("ws1")).unwrap().len(), 1);
    }
}
