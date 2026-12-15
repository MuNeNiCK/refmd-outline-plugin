//! Synchronization engine between RefMD workspaces and Outline Wiki collections,
//! plus single-note publish, pull, search-import, and unlink operations.

use std::collections::{BTreeMap, BTreeSet};

use refmd_plugin_sdk::Error;
use refmd_plugin_sdk::host::{CreateDocument, DataPlace, DocumentSummary, OpenTarget};
use serde::{Deserialize, Serialize};

use crate::config::{
    DocumentLinkMeta, OutlineConfig, SyncMode, SyncedDocRecord, WorkspaceSyncState,
    load_workspace_state, normalize_folder_path, save_workspace_state,
};
use crate::host_bridge::{HostApi, data_get, data_set, save_text_if_changed};
use crate::merge::{content_hash, merge_three_way, normalize_newlines};
use crate::outline::{CreateOutlineDoc, OutlineClient, OutlineDocument, UpdateOutlineDoc};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSummary {
    pub pulled: usize,
    pub pushed: usize,
    pub created_local: usize,
    pub created_remote: usize,
    pub conflicts: usize,
    pub unlinked_remote_deleted: usize,
}

pub fn is_markdown_kind(kind: &str) -> bool {
    kind.is_empty() || kind == "markdown"
}

pub fn sanitize_title_segment(title: &str) -> String {
    let replaced: String = title
        .trim()
        .chars()
        .map(|ch| if ch == '/' || ch == '\\' { '-' } else { ch })
        .collect();
    if replaced.is_empty() {
        "Untitled".to_owned()
    } else {
        replaced
    }
}

/// Index of workspace folders for resolving and creating nested paths with minimal host calls.
struct FolderIndex {
    by_path: BTreeMap<String, String>,
    by_id: BTreeMap<String, String>,
}

impl FolderIndex {
    fn load<H: HostApi>(host: &H, workspace: &str) -> Result<Self, Error> {
        let folders = host.folders_list(Some(workspace)).unwrap_or_default();
        let mut by_path = BTreeMap::new();
        let mut by_id = BTreeMap::new();

        // Build full paths using `path` when provided by host, or parent chain fallback.
        let raw_by_id: BTreeMap<String, _> =
            folders.iter().map(|f| (f.folder.clone(), f)).collect();

        for folder in &folders {
            let norm_path = if !folder.path.trim().is_empty() {
                normalize_folder_path(&folder.path)
            } else {
                let mut segments = vec![sanitize_title_segment(&folder.title)];
                let mut cur = folder.parent.as_deref();
                let mut guard = 0usize;
                while let Some(pid) = cur {
                    if guard >= 32 {
                        break;
                    }
                    guard += 1;
                    let Some(pf) = raw_by_id.get(pid) else {
                        break;
                    };
                    segments.push(sanitize_title_segment(&pf.title));
                    cur = pf.parent.as_deref();
                }
                segments.reverse();
                normalize_folder_path(&segments.join("/"))
            };

            if !norm_path.is_empty() {
                by_path.insert(norm_path.clone(), folder.folder.clone());
                by_id.insert(folder.folder.clone(), norm_path);
            }
        }

        Ok(Self { by_path, by_id })
    }

    fn folder_path_of_doc(&self, doc: &DocumentSummary) -> String {
        if let Some(pid) = doc.parent.as_deref()
            && let Some(path) = self.by_id.get(pid)
        {
            return path.clone();
        }
        if let Some((dir, _)) = doc.path.rsplit_once('/') {
            return normalize_folder_path(dir);
        }
        String::new()
    }

    fn ensure_path<H: HostApi>(
        &mut self,
        host: &H,
        workspace: &str,
        folder_path: &str,
    ) -> Result<Option<String>, Error> {
        let clean = normalize_folder_path(folder_path);
        if clean.is_empty() {
            return Ok(None);
        }
        if let Some(existing) = self.by_path.get(&clean) {
            return Ok(Some(existing.clone()));
        }

        let mut current_path = String::new();
        let mut parent_id: Option<String> = None;
        for segment in clean.split('/') {
            if !current_path.is_empty() {
                current_path.push('/');
            }
            current_path.push_str(segment);

            if let Some(id) = self.by_path.get(&current_path) {
                parent_id = Some(id.clone());
            } else {
                let created = host.folder_create(workspace, segment, parent_id.as_deref())?;
                self.by_path
                    .insert(current_path.clone(), created.folder.clone());
                self.by_id
                    .insert(created.folder.clone(), current_path.clone());
                parent_id = Some(created.folder);
            }
        }
        Ok(parent_id)
    }
}

fn doc_in_target_scope(doc_folder: &str, target_folder: &str) -> bool {
    if target_folder.is_empty() {
        return true;
    }
    doc_folder == target_folder
        || doc_folder
            .strip_prefix(target_folder)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn relative_subfolder<'a>(doc_folder: &'a str, target_folder: &str) -> &'a str {
    if target_folder.is_empty() {
        return doc_folder;
    }
    if doc_folder == target_folder {
        ""
    } else {
        doc_folder
            .strip_prefix(target_folder)
            .and_then(|s| s.strip_prefix('/'))
            .unwrap_or("")
    }
}

/// Computes the target RefMD folder path for an Outline document based on its
/// `parentDocumentId` ancestor chain.
fn outline_target_folder_for(
    doc: &OutlineDocument,
    remote_by_id: &BTreeMap<String, OutlineDocument>,
    base_folder: &str,
) -> String {
    let mut ancestors = Vec::new();
    let mut cursor = doc.parent_document_id.as_deref();
    let mut visited = BTreeSet::new();
    visited.insert(doc.id.as_str());

    while let Some(pid) = cursor {
        if visited.len() >= 32 || !visited.insert(pid) {
            break;
        }
        let Some(parent_doc) = remote_by_id.get(pid) else {
            break;
        };
        ancestors.push(sanitize_title_segment(&parent_doc.title));
        cursor = parent_doc.parent_document_id.as_deref();
    }
    ancestors.reverse();

    if base_folder.is_empty() {
        ancestors.join("/")
    } else if ancestors.is_empty() {
        base_folder.to_owned()
    } else {
        format!("{base_folder}/{}", ancestors.join("/"))
    }
}

fn build_record_and_meta(
    refmd_id: &str,
    remote: &OutlineDocument,
    synced_title: &str,
    synced_text: &str,
) -> (SyncedDocRecord, DocumentLinkMeta) {
    let norm = normalize_newlines(synced_text);
    let hash = content_hash(&norm);
    let snap = SyncedDocRecord::snapshot_text(&norm);
    let collection_id = remote.collection_id.clone().unwrap_or_default();

    let record = SyncedDocRecord {
        refmd_id: refmd_id.to_owned(),
        outline_id: remote.id.clone(),
        outline_url: remote.url.clone(),
        collection_id: collection_id.clone(),
        parent_outline_id: remote.parent_document_id.clone(),
        last_revision: remote.revision,
        last_updated_at: remote.updated_at.clone(),
        base_title: synced_title.to_owned(),
        base_hash: hash.clone(),
        base_text: snap.clone(),
    };

    let meta = DocumentLinkMeta {
        outline_id: remote.id.clone(),
        outline_url: remote.url.clone(),
        collection_id,
        last_revision: remote.revision,
        base_title: synced_title.to_owned(),
        base_hash: hash,
        base_text: snap,
    };

    (record, meta)
}

fn write_doc_meta<H: HostApi>(host: &H, refmd_id: &str, meta: &DocumentLinkMeta) {
    let _ = data_set(host, &DataPlace::Document(refmd_id.to_owned()), meta);
}

/// Synchronizes `workspace` with the configured Outline collection.
pub fn synchronize_workspace<H: HostApi>(
    host: &H,
    client: &OutlineClient<'_, H>,
    workspace: &str,
    config: &OutlineConfig,
) -> Result<SyncSummary, Error> {
    let collection_id = config.collection_id.trim();
    if collection_id.is_empty() {
        return Err(Error::invalid("No target Outline collection configured"));
    }

    let mut summary = SyncSummary::default();
    let mut state = load_workspace_state(host, workspace)?;
    let mut folders = FolderIndex::load(host, workspace)?;
    let target_folder = normalize_folder_path(&config.target_folder);

    // 1. Fetch remote documents in collection and local Markdown documents in workspace.
    let remote_docs = client.list_collection_documents(collection_id)?;
    let remote_by_id: BTreeMap<String, OutlineDocument> =
        remote_docs.into_iter().map(|d| (d.id.clone(), d)).collect();

    let all_local_docs = host.documents_list(Some(workspace))?;
    let local_by_id: BTreeMap<String, DocumentSummary> = all_local_docs
        .into_iter()
        .filter(|d| is_markdown_kind(&d.kind))
        .map(|d| (d.document.clone(), d))
        .collect();

    // 2. Clean up state records where remote or local side was deleted.
    let tracked_outline_ids: Vec<String> = state.records_by_outline.keys().cloned().collect();
    for outline_id in tracked_outline_ids {
        let Some(rec) = state.records_by_outline.get(&outline_id).cloned() else {
            continue;
        };
        if rec.collection_id != collection_id && !rec.collection_id.is_empty() {
            // Belongs to another collection (e.g., single-note publish); leave untouched.
            continue;
        }
        let has_local = local_by_id.contains_key(&rec.refmd_id);
        let has_remote = remote_by_id.contains_key(&outline_id);

        match (has_local, has_remote) {
            (false, _) => {
                // Deleted locally in RefMD: unlink from sync state without destroying team wiki doc,
                // and mark outline_id excluded so auto-sync doesn't immediately re-import it.
                state.records_by_outline.remove(&outline_id);
                state.excluded_outline_ids.insert(outline_id);
            }
            (true, false) => {
                // Deleted or archived in Outline: keep local note safe and exclude from future pushes.
                state.records_by_outline.remove(&outline_id);
                state.excluded_refmd_ids.insert(rec.refmd_id.clone());
                let _ =
                    host.data_set_raw(&DataPlace::Document(rec.refmd_id), &serde_json::Value::Null);
                summary.unlinked_remote_deleted += 1;
            }
            (true, true) => {}
        }
    }

    // 3. Reconcile already-linked documents present on both sides.
    let active_outline_ids: Vec<String> = state
        .records_by_outline
        .iter()
        .filter(|(oid, _)| remote_by_id.contains_key(*oid))
        .map(|(oid, _)| oid.clone())
        .collect();

    for outline_id in active_outline_ids {
        let rec = state.records_by_outline[&outline_id].clone();
        let Some(remote) = remote_by_id.get(&outline_id) else {
            continue;
        };
        let local_doc = host.document_get(&rec.refmd_id)?;
        let local_norm = normalize_newlines(&local_doc.text);
        let remote_norm = normalize_newlines(&remote.text);
        let local_hash = content_hash(&local_norm);
        let remote_hash = content_hash(&remote_norm);

        let local_changed = local_hash != rec.base_hash || local_doc.title != rec.base_title;
        let remote_changed = remote_hash != rec.base_hash
            || remote.title != rec.base_title
            || remote.parent_document_id != rec.parent_outline_id;

        match (local_changed, remote_changed, config.sync_mode) {
            (false, false, _) => {
                // Neither changed; refresh revision metadata if needed.
            }
            (false, true, mode) if mode.allows_pull() => {
                // Only Outline changed -> update RefMD text, title, and folder placement.
                let desired_title = sanitize_title_segment(&remote.title);
                if local_doc.title != desired_title {
                    host.document_rename(&rec.refmd_id, &desired_title)?;
                }
                let desired_folder =
                    outline_target_folder_for(remote, &remote_by_id, &target_folder);
                if let Some(summary_doc) = local_by_id.get(&rec.refmd_id) {
                    let cur_folder = folders.folder_path_of_doc(summary_doc);
                    if cur_folder != desired_folder {
                        let folder_id = folders.ensure_path(host, workspace, &desired_folder)?;
                        host.document_move(&rec.refmd_id, folder_id.as_deref())?;
                    }
                }
                save_text_if_changed(host, &rec.refmd_id, &remote_norm)?;
                let (new_rec, meta) =
                    build_record_and_meta(&rec.refmd_id, remote, &desired_title, &remote_norm);
                write_doc_meta(host, &rec.refmd_id, &meta);
                state.records_by_outline.insert(outline_id, new_rec);
                summary.pulled += 1;
            }
            (true, false, mode) if mode.allows_push() => {
                // Only RefMD changed -> push update to Outline.
                let updated = client.update_document(&UpdateOutlineDoc {
                    id: &remote.id,
                    title: &local_doc.title,
                    text: &local_norm,
                    publish: None,
                })?;
                let (new_rec, meta) =
                    build_record_and_meta(&rec.refmd_id, &updated, &local_doc.title, &local_norm);
                write_doc_meta(host, &rec.refmd_id, &meta);
                state.records_by_outline.insert(outline_id, new_rec);
                summary.pushed += 1;
            }
            (true, true, SyncMode::Bidirectional) => {
                // Concurrent edits on both sides -> 3-way merge!
                let base = rec.base_text.as_deref().unwrap_or("");
                let merged = merge_three_way(base, &local_norm, &remote_norm);
                let chosen_title = if remote.title != rec.base_title {
                    sanitize_title_segment(&remote.title)
                } else {
                    local_doc.title.clone()
                };

                if local_doc.title != chosen_title {
                    host.document_rename(&rec.refmd_id, &chosen_title)?;
                }
                save_text_if_changed(host, &rec.refmd_id, &merged.text)?;

                if merged.has_conflicts {
                    // Never push unresolved conflict markers to the shared Outline wiki!
                    // Advance base to remote so once the user edits out the markers in RefMD,
                    // the next sync cleanly pushes the resolved text.
                    let (new_rec, meta) =
                        build_record_and_meta(&rec.refmd_id, remote, &chosen_title, &remote_norm);
                    write_doc_meta(host, &rec.refmd_id, &meta);
                    state.records_by_outline.insert(outline_id, new_rec);
                    summary.conflicts += 1;
                } else {
                    let updated = client.update_document(&UpdateOutlineDoc {
                        id: &remote.id,
                        title: &chosen_title,
                        text: &merged.text,
                        publish: None,
                    })?;
                    let (new_rec, meta) =
                        build_record_and_meta(&rec.refmd_id, &updated, &chosen_title, &merged.text);
                    write_doc_meta(host, &rec.refmd_id, &meta);
                    state.records_by_outline.insert(outline_id, new_rec);
                    summary.pulled += 1;
                    summary.pushed += 1;
                }
            }
            (true, true, SyncMode::PullOnly) => {
                let desired_title = sanitize_title_segment(&remote.title);
                if local_doc.title != desired_title {
                    host.document_rename(&rec.refmd_id, &desired_title)?;
                }
                save_text_if_changed(host, &rec.refmd_id, &remote_norm)?;
                let (new_rec, meta) =
                    build_record_and_meta(&rec.refmd_id, remote, &desired_title, &remote_norm);
                write_doc_meta(host, &rec.refmd_id, &meta);
                state.records_by_outline.insert(outline_id, new_rec);
                summary.pulled += 1;
            }
            (true, true, SyncMode::PushOnly) => {
                let updated = client.update_document(&UpdateOutlineDoc {
                    id: &remote.id,
                    title: &local_doc.title,
                    text: &local_norm,
                    publish: None,
                })?;
                let (new_rec, meta) =
                    build_record_and_meta(&rec.refmd_id, &updated, &local_doc.title, &local_norm);
                write_doc_meta(host, &rec.refmd_id, &meta);
                state.records_by_outline.insert(outline_id, new_rec);
                summary.pushed += 1;
            }
            _ => {}
        }
    }

    // Index currently linked RefMD document IDs and unlinked local docs in target scope by `(folder, title)`.
    let mut linked_refmd_ids: BTreeSet<String> = state
        .records_by_outline
        .values()
        .map(|r| r.refmd_id.clone())
        .collect();

    let mut unlinked_local_by_path: BTreeMap<(String, String), String> = BTreeMap::new();
    for doc in local_by_id.values() {
        if linked_refmd_ids.contains(&doc.document)
            || state.excluded_refmd_ids.contains(&doc.document)
        {
            continue;
        }
        let doc_folder = folders.folder_path_of_doc(doc);
        if doc_in_target_scope(&doc_folder, &target_folder) {
            unlinked_local_by_path.insert(
                (doc_folder, sanitize_title_segment(&doc.title)),
                doc.document.clone(),
            );
        }
    }

    // 4. Import new Outline documents (top-down by ancestor depth so parent folders exist cleanly).
    if config.sync_mode.allows_pull() {
        let mut new_remotes: Vec<&OutlineDocument> = remote_by_id
            .values()
            .filter(|d| {
                !state.records_by_outline.contains_key(&d.id)
                    && !state.excluded_outline_ids.contains(&d.id)
            })
            .collect();
        new_remotes.sort_by_key(|d| {
            outline_target_folder_for(d, &remote_by_id, &target_folder)
                .matches('/')
                .count()
        });

        for remote in new_remotes {
            let desired_folder = outline_target_folder_for(remote, &remote_by_id, &target_folder);
            let clean_title = sanitize_title_segment(&remote.title);
            let remote_norm = normalize_newlines(&remote.text);

            // Check if a local unlinked document already exists at the exact same `(folder, title)`.
            if let Some(existing_local_id) =
                unlinked_local_by_path.remove(&(desired_folder.clone(), clean_title.clone()))
            {
                let local_full = host.document_get(&existing_local_id)?;
                let local_norm = normalize_newlines(&local_full.text);
                if local_norm == remote_norm || local_norm.trim().is_empty() {
                    save_text_if_changed(host, &existing_local_id, &remote_norm)?;
                    let (rec, meta) = build_record_and_meta(
                        &existing_local_id,
                        remote,
                        &clean_title,
                        &remote_norm,
                    );
                    write_doc_meta(host, &existing_local_id, &meta);
                    state.records_by_outline.insert(remote.id.clone(), rec);
                    linked_refmd_ids.insert(existing_local_id);
                    summary.pulled += 1;
                } else {
                    let merged = merge_three_way("", &local_norm, &remote_norm);
                    save_text_if_changed(host, &existing_local_id, &merged.text)?;
                    let (rec, meta) = build_record_and_meta(
                        &existing_local_id,
                        remote,
                        &clean_title,
                        &remote_norm,
                    );
                    write_doc_meta(host, &existing_local_id, &meta);
                    state.records_by_outline.insert(remote.id.clone(), rec);
                    linked_refmd_ids.insert(existing_local_id);
                    summary.conflicts += usize::from(merged.has_conflicts);
                }
                continue;
            }

            let folder_id = folders.ensure_path(host, workspace, &desired_folder)?;
            let created = host.document_create(&CreateDocument {
                workspace: workspace.to_owned(),
                title: clean_title.clone(),
                kind: None,
                parent: folder_id,
                text: Some(remote_norm.clone()),
            })?;
            let (rec, meta) =
                build_record_and_meta(&created.document, remote, &clean_title, &remote_norm);
            write_doc_meta(host, &created.document, &meta);
            state.records_by_outline.insert(remote.id.clone(), rec);
            linked_refmd_ids.insert(created.document);
            summary.created_local += 1;
        }
    }

    // 5. Push new local Markdown documents inside `target_folder` to Outline.
    if config.sync_mode.allows_push() {
        // Build lookup from relative note path inside `target_folder` -> `outline_id`
        // so nested subfolders map to parent Outline documents!
        let mut path_to_outline_id: BTreeMap<String, String> = BTreeMap::new();
        for rec in state.records_by_outline.values() {
            if let Some(doc_sum) = local_by_id.get(&rec.refmd_id) {
                let folder = folders.folder_path_of_doc(doc_sum);
                if doc_in_target_scope(&folder, &target_folder) {
                    let rel_dir = relative_subfolder(&folder, &target_folder);
                    let title_seg = sanitize_title_segment(&doc_sum.title);
                    let rel_doc_path = if rel_dir.is_empty() {
                        title_seg
                    } else {
                        format!("{rel_dir}/{title_seg}")
                    };
                    path_to_outline_id.insert(rel_doc_path, rec.outline_id.clone());
                }
            }
        }

        let mut new_locals: Vec<&DocumentSummary> = local_by_id
            .values()
            .filter(|d| {
                !linked_refmd_ids.contains(&d.document)
                    && !state.excluded_refmd_ids.contains(&d.document)
                    && doc_in_target_scope(&folders.folder_path_of_doc(d), &target_folder)
            })
            .collect();
        new_locals.sort_by_key(|d| folders.folder_path_of_doc(d).matches('/').count());

        for local_sum in new_locals {
            let doc_folder = folders.folder_path_of_doc(local_sum);
            let rel_dir = relative_subfolder(&doc_folder, &target_folder);

            // Ensure any intermediate subfolder without a corresponding parent Outline document
            // gets an Outline parent document + linked RefMD index note so hierarchy is preserved.
            let parent_outline_id = if rel_dir.is_empty() {
                None
            } else {
                Some(ensure_outline_parent_chain(
                    host,
                    client,
                    workspace,
                    collection_id,
                    &target_folder,
                    rel_dir,
                    config.publish_on_create,
                    &mut folders,
                    &mut path_to_outline_id,
                    &mut state,
                    &mut summary,
                )?)
            };

            let full = host.document_get(&local_sum.document)?;
            let norm_text = normalize_newlines(&full.text);
            let created_remote = client.create_document(&CreateOutlineDoc {
                title: &full.title,
                text: &norm_text,
                collection_id,
                parent_document_id: parent_outline_id.as_deref(),
                publish: config.publish_on_create,
            })?;

            let title_seg = sanitize_title_segment(&full.title);
            let rel_doc_path = if rel_dir.is_empty() {
                title_seg
            } else {
                format!("{rel_dir}/{title_seg}")
            };
            path_to_outline_id.insert(rel_doc_path, created_remote.id.clone());

            let (rec, meta) = build_record_and_meta(
                &local_sum.document,
                &created_remote,
                &full.title,
                &norm_text,
            );
            write_doc_meta(host, &local_sum.document, &meta);
            state
                .records_by_outline
                .insert(created_remote.id.clone(), rec);
            linked_refmd_ids.insert(local_sum.document.clone());
            summary.created_remote += 1;
        }
    }

    state.last_sync_ms = host.time_now().unwrap_or(state.last_sync_ms);
    save_workspace_state(host, workspace, &state)?;
    Ok(summary)
}

#[allow(clippy::too_many_arguments)]
fn ensure_outline_parent_chain<H: HostApi>(
    host: &H,
    client: &OutlineClient<'_, H>,
    workspace: &str,
    collection_id: &str,
    target_folder: &str,
    rel_dir: &str,
    publish: bool,
    folders: &mut FolderIndex,
    path_to_outline_id: &mut BTreeMap<String, String>,
    state: &mut WorkspaceSyncState,
    summary: &mut SyncSummary,
) -> Result<String, Error> {
    if let Some(existing) = path_to_outline_id.get(rel_dir) {
        return Ok(existing.clone());
    }

    let mut cur_rel = String::new();
    let mut parent_oid: Option<String> = None;

    for segment in rel_dir.split('/') {
        let parent_folder_rel = cur_rel.clone();
        if !cur_rel.is_empty() {
            cur_rel.push('/');
        }
        cur_rel.push_str(segment);

        if let Some(oid) = path_to_outline_id.get(&cur_rel) {
            parent_oid = Some(oid.clone());
            continue;
        }

        let created_remote = client.create_document(&CreateOutlineDoc {
            title: segment,
            text: "",
            collection_id,
            parent_document_id: parent_oid.as_deref(),
            publish,
        })?;

        let local_parent_folder = if target_folder.is_empty() {
            parent_folder_rel
        } else if parent_folder_rel.is_empty() {
            target_folder.to_owned()
        } else {
            format!("{target_folder}/{parent_folder_rel}")
        };
        let folder_id = folders.ensure_path(host, workspace, &local_parent_folder)?;
        let created_local = host.document_create(&CreateDocument {
            workspace: workspace.to_owned(),
            title: segment.to_owned(),
            kind: None,
            parent: folder_id,
            text: Some(String::new()),
        })?;

        let (rec, meta) =
            build_record_and_meta(&created_local.document, &created_remote, segment, "");
        write_doc_meta(host, &created_local.document, &meta);
        state
            .records_by_outline
            .insert(created_remote.id.clone(), rec);
        path_to_outline_id.insert(cur_rel.clone(), created_remote.id.clone());
        parent_oid = Some(created_remote.id);
        summary.created_remote += 1;
    }

    parent_oid.ok_or_else(|| Error::failed("Failed to resolve parent Outline document"))
}

/// Result of publishing or updating a single active note.
pub struct SinglePublishResult {
    pub title: String,
    pub created: bool,
    pub outline_id: String,
}

/// Publishes a single RefMD document to Outline (or updates it if already linked).
pub fn publish_single_document<H: HostApi>(
    host: &H,
    client: &OutlineClient<'_, H>,
    document_id: &str,
    collection_id_for_new: Option<&str>,
    publish_on_create: bool,
) -> Result<SinglePublishResult, Error> {
    let doc = host.document_get(document_id)?;
    if !is_markdown_kind(&doc.kind) {
        return Err(Error::invalid(
            "Only Markdown documents can be published to Outline",
        ));
    }
    let norm_text = normalize_newlines(&doc.text);
    let mut ws_state = load_workspace_state(host, &doc.workspace).unwrap_or_default();

    // Check document-level link metadata or workspace sync state.
    let existing_outline_id =
        data_get::<H, DocumentLinkMeta>(host, &DataPlace::Document(document_id.to_owned()))?
            .map(|m| m.outline_id)
            .filter(|id| !id.is_empty())
            .or_else(|| {
                ws_state
                    .find_by_refmd_id(document_id)
                    .map(|r| r.outline_id.clone())
            });

    if let Some(outline_id) = existing_outline_id {
        let updated = client.update_document(&UpdateOutlineDoc {
            id: &outline_id,
            title: &doc.title,
            text: &norm_text,
            publish: None,
        })?;
        let (rec, meta) = build_record_and_meta(document_id, &updated, &doc.title, &norm_text);
        write_doc_meta(host, document_id, &meta);
        ws_state.excluded_refmd_ids.remove(document_id);
        ws_state.excluded_outline_ids.remove(&updated.id);
        ws_state.records_by_outline.insert(updated.id.clone(), rec);
        let _ = save_workspace_state(host, &doc.workspace, &ws_state);
        return Ok(SinglePublishResult {
            title: doc.title,
            created: false,
            outline_id: updated.id,
        });
    }

    let cid = collection_id_for_new
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::invalid("No Outline collection selected"))?;

    let created = client.create_document(&CreateOutlineDoc {
        title: &doc.title,
        text: &norm_text,
        collection_id: cid,
        parent_document_id: None,
        publish: publish_on_create,
    })?;
    let (rec, meta) = build_record_and_meta(document_id, &created, &doc.title, &norm_text);
    write_doc_meta(host, document_id, &meta);
    ws_state.excluded_refmd_ids.remove(document_id);
    ws_state.excluded_outline_ids.remove(&created.id);
    ws_state.records_by_outline.insert(created.id.clone(), rec);
    let _ = save_workspace_state(host, &doc.workspace, &ws_state);

    Ok(SinglePublishResult {
        title: doc.title,
        created: true,
        outline_id: created.id,
    })
}

/// Pulls the latest version of a linked Outline document into `document_id`.
pub fn pull_single_document<H: HostApi>(
    host: &H,
    client: &OutlineClient<'_, H>,
    document_id: &str,
) -> Result<(String, bool), Error> {
    let doc = host.document_get(document_id)?;
    let mut ws_state = load_workspace_state(host, &doc.workspace).unwrap_or_default();
    let doc_meta =
        data_get::<H, DocumentLinkMeta>(host, &DataPlace::Document(document_id.to_owned()))?;

    let (outline_id, base_text_opt, base_hash) =
        if let Some(rec) = ws_state.find_by_refmd_id(document_id) {
            (
                rec.outline_id.clone(),
                rec.base_text.clone(),
                rec.base_hash.clone(),
            )
        } else if let Some(meta) = doc_meta {
            (meta.outline_id, meta.base_text, meta.base_hash)
        } else {
            return Err(Error::new(
                "not_found",
                "This note is not linked to an Outline document",
            ));
        };

    let remote = client.get_document(&outline_id)?;
    let local_norm = normalize_newlines(&doc.text);
    let remote_norm = normalize_newlines(&remote.text);
    let local_hash = content_hash(&local_norm);

    let (final_text, had_conflict) = if !base_hash.is_empty() && local_hash != base_hash {
        let merged = merge_three_way(
            base_text_opt.as_deref().unwrap_or(""),
            &local_norm,
            &remote_norm,
        );
        (merged.text, merged.has_conflicts)
    } else {
        (remote_norm.clone(), false)
    };

    let desired_title = sanitize_title_segment(&remote.title);
    if doc.title != desired_title {
        host.document_rename(document_id, &desired_title)?;
    }
    save_text_if_changed(host, document_id, &final_text)?;

    let snapshot_basis = if had_conflict {
        &remote_norm
    } else {
        &final_text
    };
    let (rec, meta) = build_record_and_meta(document_id, &remote, &desired_title, snapshot_basis);
    write_doc_meta(host, document_id, &meta);
    ws_state.records_by_outline.insert(remote.id.clone(), rec);
    let _ = save_workspace_state(host, &doc.workspace, &ws_state);

    Ok((desired_title, had_conflict))
}

/// Imports an Outline document by ID into `workspace` (or updates & opens it if
/// already linked) and opens the document tab.
pub fn import_and_open_outline_document<H: HostApi>(
    host: &H,
    client: &OutlineClient<'_, H>,
    workspace: &str,
    target_folder: &str,
    outline_id: &str,
) -> Result<String, Error> {
    let remote = client.get_document(outline_id)?;
    let remote_norm = normalize_newlines(&remote.text);
    let clean_title = sanitize_title_segment(&remote.title);
    let mut ws_state = load_workspace_state(host, workspace).unwrap_or_default();

    // If already linked in this workspace and still exists locally, update & open it.
    if let Some(existing) = ws_state.records_by_outline.get(&remote.id).cloned()
        && host.document_get(&existing.refmd_id).is_ok()
    {
        let _ = pull_single_document(host, client, &existing.refmd_id)?;
        let _ = host.workspace_open(&OpenTarget {
            document: Some(existing.refmd_id),
            place: Some("tab".to_owned()),
            ..OpenTarget::default()
        });
        return Ok(clean_title);
    }

    let mut folders = FolderIndex::load(host, workspace)?;
    let folder_id = folders.ensure_path(host, workspace, target_folder)?;
    let created = host.document_create(&CreateDocument {
        workspace: workspace.to_owned(),
        title: clean_title.clone(),
        kind: None,
        parent: folder_id,
        text: Some(remote_norm.clone()),
    })?;

    let (rec, meta) = build_record_and_meta(&created.document, &remote, &clean_title, &remote_norm);
    write_doc_meta(host, &created.document, &meta);
    ws_state.excluded_outline_ids.remove(&remote.id);
    ws_state.excluded_refmd_ids.remove(&created.document);
    ws_state.records_by_outline.insert(remote.id.clone(), rec);
    save_workspace_state(host, workspace, &ws_state)?;

    let _ = host.workspace_open(&OpenTarget {
        document: Some(created.document),
        place: Some("tab".to_owned()),
        ..OpenTarget::default()
    });
    Ok(clean_title)
}

/// Unlinks `document_id` from Outline without deleting either document.
pub fn unlink_single_document<H: HostApi>(host: &H, document_id: &str) -> Result<String, Error> {
    let doc = host.document_get(document_id)?;
    let mut ws_state = load_workspace_state(host, &doc.workspace).unwrap_or_default();

    let removed = ws_state.remove_by_refmd_id(document_id);
    let doc_meta =
        data_get::<H, DocumentLinkMeta>(host, &DataPlace::Document(document_id.to_owned()))?;

    if removed.is_none() && doc_meta.is_none() {
        return Err(Error::new(
            "not_found",
            "This note is not linked to an Outline document",
        ));
    }

    if let Some(rec) = removed {
        ws_state.excluded_outline_ids.insert(rec.outline_id);
    } else if let Some(meta) = doc_meta {
        ws_state.excluded_outline_ids.insert(meta.outline_id);
    }
    ws_state.excluded_refmd_ids.insert(document_id.to_owned());
    save_workspace_state(host, &doc.workspace, &ws_state)?;
    host.data_set_raw(
        &DataPlace::Document(document_id.to_owned()),
        &serde_json::Value::Null,
    )?;
    Ok(doc.title)
}

/// Clears exclusions in `workspace` so previously unlinked/excluded documents sync again.
pub fn reinclude_excluded_notes<H: HostApi>(host: &H, workspace: &str) -> Result<(), Error> {
    let mut state = load_workspace_state(host, workspace)?;
    state.excluded_refmd_ids.clear();
    state.excluded_outline_ids.clear();
    save_workspace_state(host, workspace, &state)
}
