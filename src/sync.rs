//! Synchronization engine between RefMD workspaces and Outline Wiki collections.

use std::collections::{BTreeMap, BTreeSet};

use refmd_sdk::Error;
use refmd_sdk::host::{CreateDocument, DataPlace, DocumentSummary};
use serde::{Deserialize, Serialize};

use crate::config::{
    DocumentLinkMeta, OutlineConfig, SyncMode, SyncedDocRecord, WorkspaceSyncState,
    load_workspace_state, normalize_folder_path, save_workspace_state,
};
use crate::host_bridge::{HostApi, data_get, data_set, save_text_if_changed};
use crate::images::{
    has_unimported_outline_images, import_outline_images, import_outline_images_budgeted,
    localize_known_outline_images, outline_attachment_ids_in, restore_outline_image_urls,
};
use crate::merge::{content_hash, merge_three_way, normalize_newlines};
use crate::outline::{
    CollectionSnapshot, CreateOutlineDoc, OutlineClient, OutlineDocument, OutlineTreeEntry,
    UpdateOutlineDoc,
};

/// Soft wall-clock budget per sync chunk (25 seconds, safely below RefMD's
/// untouched 60-second sandbox deadline).
const SYNC_TIME_BUDGET_MS: u64 = 25_000;
/// Cap newly imported documents per chunk so WASM CPU stays well under RefMD's
/// 2-second per-request CPU budget.
const MAX_DOCS_PER_CHUNK: usize = 80;
/// Cap downloaded images and total base64 bytes per chunk so WASM JSON/base64
/// processing never approaches RefMD's 2-second CPU budget or 128 MiB byte cap.
const MAX_IMAGES_PER_CHUNK: usize = 8;
const MAX_IMAGE_BYTES_PER_CHUNK: usize = 6 * 1024 * 1024;
const CHECKPOINT_INTERVAL: usize = 20;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSummary {
    pub pulled: usize,
    pub pushed: usize,
    pub created_local: usize,
    pub created_remote: usize,
    pub conflicts: usize,
    pub unlinked_remote_deleted: usize,
    pub images_imported: usize,
    pub images_failed: usize,
    #[serde(default)]
    pub remaining: usize,
    #[serde(default)]
    pub remaining_images: usize,
    #[serde(default)]
    pub failed_remote: usize,
    #[serde(default)]
    pub remote_total: usize,
    #[serde(default)]
    pub synced_total: usize,
}

impl SyncSummary {
    pub fn has_more(&self) -> bool {
        self.remaining > 0 || self.remaining_images > 0
    }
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
        let folders = host.folders_list(Some(workspace))?;
        let mut by_path = BTreeMap::new();
        let mut by_id = BTreeMap::new();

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

/// Computes the target RefMD folder path for an Outline document ID based on its
/// ancestor chain in `collections.documents` (`tree`) and `remote_by_id`.
fn outline_target_folder_for_id(
    doc_id: &str,
    fallback_parent: Option<&str>,
    remote_by_id: &BTreeMap<String, OutlineDocument>,
    tree: &BTreeMap<String, OutlineTreeEntry>,
    base_folder: &str,
) -> String {
    let mut ancestors = Vec::new();
    let mut cursor = tree
        .get(doc_id)
        .and_then(|entry| entry.parent_id.as_deref())
        .or(fallback_parent);
    let mut visited = BTreeSet::new();
    visited.insert(doc_id);

    while let Some(pid) = cursor {
        if visited.len() >= 32 || !visited.insert(pid) {
            break;
        }
        let (parent_title, next_parent) = if let Some(parent_doc) = remote_by_id.get(pid) {
            let next = tree
                .get(pid)
                .and_then(|e| e.parent_id.as_deref())
                .or(parent_doc.parent_document_id.as_deref());
            (parent_doc.title.as_str(), next)
        } else if let Some(entry) = tree.get(pid) {
            (entry.title.as_str(), entry.parent_id.as_deref())
        } else {
            break;
        };
        ancestors.push(sanitize_title_segment(parent_title));
        cursor = next_parent;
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

fn outline_target_folder_for(
    doc: &OutlineDocument,
    remote_by_id: &BTreeMap<String, OutlineDocument>,
    tree: &BTreeMap<String, OutlineTreeEntry>,
    base_folder: &str,
) -> String {
    outline_target_folder_for_id(
        &doc.id,
        doc.parent_document_id.as_deref(),
        remote_by_id,
        tree,
        base_folder,
    )
}

fn ensure_doc_folder<H: HostApi>(
    host: &H,
    workspace: &str,
    folders: &mut FolderIndex,
    local_by_id: &BTreeMap<String, DocumentSummary>,
    refmd_id: &str,
    desired_folder: &str,
) -> Result<bool, Error> {
    if let Some(summary_doc) = local_by_id.get(refmd_id) {
        let cur_folder = folders.folder_path_of_doc(summary_doc);
        if cur_folder != desired_folder {
            let folder_id = folders.ensure_path(host, workspace, desired_folder)?;
            host.document_move(refmd_id, folder_id.as_deref())?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn budget_exceeded<H: HostApi>(host: &H, started_ms: u64) -> bool {
    if started_ms == 0 {
        return false;
    }
    let now = host.time_now().unwrap_or(started_ms);
    now.saturating_sub(started_ms) >= SYNC_TIME_BUDGET_MS
}

fn maybe_checkpoint<H: HostApi>(
    host: &H,
    workspace: &str,
    state: &mut WorkspaceSyncState,
    dirty_since_checkpoint: &mut usize,
) -> Result<(), Error> {
    *dirty_since_checkpoint += 1;
    if *dirty_since_checkpoint >= CHECKPOINT_INTERVAL {
        state.last_sync_ms = host.time_now().unwrap_or(state.last_sync_ms);
        save_workspace_state(host, workspace, state)?;
        *dirty_since_checkpoint = 0;
    }
    Ok(())
}

fn build_record_and_meta(
    refmd_id: &str,
    remote: &OutlineDocument,
    synced_title: &str,
    synced_text: &str,
    imported_attachments: BTreeMap<String, String>,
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
        // `base_text` is persisted per-document in `DocumentLinkMeta` rather than
        // duplicated into `WorkspaceSyncState`, keeping workspace checkpoints tiny
        // and fast even for collections with hundreds of documents.
        base_text: None,
        imported_attachments,
        skipped_attachments: BTreeSet::new(),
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
    lang: &str,
) -> Result<SyncSummary, Error> {
    let mut cache = None;
    synchronize_workspace_with_cache(host, client, workspace, config, lang, &mut cache, false)
}

/// Synchronizes `workspace` with the configured Outline collection, optionally
/// reusing a cached `CollectionSnapshot` and skipping Phase 3 full rescanning
/// on automatic continuation chunks.
pub fn synchronize_workspace_with_cache<H: HostApi>(
    host: &H,
    client: &OutlineClient<'_, H>,
    workspace: &str,
    config: &OutlineConfig,
    lang: &str,
    cached_snapshot: &mut Option<CollectionSnapshot>,
    is_continuation: bool,
) -> Result<SyncSummary, Error> {
    let collection_id = config.collection_id.trim();
    if collection_id.is_empty() {
        return Err(Error::invalid("No target Outline collection configured"));
    }

    if !is_continuation {
        host.progress_set(&crate::locale::t(lang, "progress.fetching"), None, None);
    }

    let started_ms = host.time_now().unwrap_or(0);
    let mut dirty_since_checkpoint = 0usize;
    let mut summary = SyncSummary::default();
    let mut state = load_workspace_state(host, workspace)?;
    let mut folders = FolderIndex::load(host, workspace)?;
    let target_folder = normalize_folder_path(&config.target_folder);

    // Ensure the configured target folder exists in RefMD even when the
    // Outline collection is empty or sync is push-only.
    if !target_folder.is_empty() {
        let _ = folders.ensure_path(host, workspace, &target_folder)?;
    }

    // 1. Fetch remote documents (with authoritative tree hierarchy) or reuse
    // cached snapshot during automatic multi-chunk continuation.
    let snapshot = if is_continuation && let Some(cached) = cached_snapshot.take() {
        cached
    } else {
        client.list_collection_documents(collection_id)?
    };
    let mut remote_by_id = snapshot.docs;
    let tree = snapshot.tree;
    let missing_tree_ids = snapshot.missing_tree_ids;
    let mut all_remote_ids: BTreeSet<String> = remote_by_id.keys().cloned().collect();
    for id in tree.keys() {
        all_remote_ids.insert(id.clone());
    }
    let remote_total = all_remote_ids.len();
    summary.remote_total = remote_total;
    state.last_remote_total = remote_total;

    let all_local_docs = host.documents_list(Some(workspace))?;
    let local_by_id: BTreeMap<String, DocumentSummary> = all_local_docs
        .into_iter()
        .filter(|d| is_markdown_kind(&d.kind))
        .map(|d| (d.document.clone(), d))
        .collect();

    // 2. Clean up state records where remote or local side was deleted (skip on continuation).
    if !is_continuation {
        let tracked_outline_ids: Vec<String> = state.records_by_outline.keys().cloned().collect();
        for outline_id in tracked_outline_ids {
            let Some(rec) = state.records_by_outline.get(&outline_id).cloned() else {
                continue;
            };
            if rec.collection_id != collection_id && !rec.collection_id.is_empty() {
                continue;
            }
            let has_local = local_by_id.contains_key(&rec.refmd_id);
            let has_remote = all_remote_ids.contains(&outline_id);

            match (has_local, has_remote) {
                (false, _) => {
                    state.records_by_outline.remove(&outline_id);
                    // In PullOnly mode Outline is the source of truth, so locally deleted
                    // documents should be re-imported on the next sync rather than blacklisted.
                    if config.sync_mode != SyncMode::PullOnly {
                        state.excluded_outline_ids.insert(outline_id);
                    }
                }
                (true, false) => {
                    state.records_by_outline.remove(&outline_id);
                    state.excluded_refmd_ids.insert(rec.refmd_id.clone());
                    let _ = host
                        .data_set_raw(&DataPlace::Document(rec.refmd_id), &serde_json::Value::Null);
                    summary.unlinked_remote_deleted += 1;
                }
                (true, true) => {}
            }
        }
    }

    // 3. Reconcile already-linked documents present on both sides.
    // On continuation chunks, Phase 3 already completed in Chunk 1 so we jump
    // directly to remaining new documents (Phase 4) and pending images (Phase 4.5).
    let active_outline_ids: Vec<String> = if is_continuation {
        Vec::new()
    } else {
        state
            .records_by_outline
            .iter()
            .filter(|(oid, _)| all_remote_ids.contains(*oid))
            .map(|(oid, _)| oid.clone())
            .collect()
    };

    let mut yielded = false;
    let active_total = active_outline_ids.len();
    for (idx, outline_id) in active_outline_ids.into_iter().enumerate() {
        if budget_exceeded(host, started_ms) {
            summary.remaining += active_total - idx;
            yielded = true;
            break;
        }
        let rec = state.records_by_outline[&outline_id].clone();
        if !remote_by_id.contains_key(&outline_id) {
            match client.get_document(&outline_id) {
                Ok(mut fetched) if fetched.is_active() => {
                    if let Some(entry) = tree.get(&outline_id) {
                        fetched.parent_document_id = entry.parent_id.clone();
                    }
                    if fetched.collection_id.is_none() {
                        fetched.collection_id = Some(collection_id.to_owned());
                    }
                    remote_by_id.insert(outline_id.clone(), fetched);
                }
                Ok(_) => continue,
                Err(_) => {
                    summary.failed_remote += 1;
                    continue;
                }
            }
        }
        let Some(remote) = remote_by_id.get(&outline_id).cloned() else {
            continue;
        };

        // Fast path in PullOnly mode: if remote metadata (revision, updatedAt,
        // title, parent) is unchanged and the local folder already matches,
        // skip loading full local document text altogether.
        if config.sync_mode == SyncMode::PullOnly
            && remote.revision == rec.last_revision
            && remote.updated_at == rec.last_updated_at
            && remote.title == rec.base_title
            && remote.parent_document_id == rec.parent_outline_id
        {
            let desired_folder =
                outline_target_folder_for(&remote, &remote_by_id, &tree, &target_folder);
            if ensure_doc_folder(
                host,
                workspace,
                &mut folders,
                &local_by_id,
                &rec.refmd_id,
                &desired_folder,
            )? {
                summary.pulled += 1;
            }
            continue;
        }

        host.progress_set(
            &crate::locale::t_with(lang, "progress.syncing_doc", &[("title", &remote.title)]),
            Some(idx as u64 + 1),
            Some(remote_total.max(active_total) as u64),
        );
        let local_doc = host.document_get(&rec.refmd_id)?;
        let local_norm = normalize_newlines(&local_doc.text);
        let remote_norm = normalize_newlines(&remote.text);
        let remote_localized = localize_known_outline_images(
            &remote_norm,
            client.base_url(),
            &rec.imported_attachments,
        );
        let local_hash = content_hash(&local_norm);
        let remote_hash = content_hash(&remote_localized);

        let local_changed = local_hash != rec.base_hash || local_doc.title != rec.base_title;
        let remote_changed = remote_hash != rec.base_hash
            || remote.title != rec.base_title
            || remote.parent_document_id != rec.parent_outline_id;

        match (local_changed, remote_changed, config.sync_mode) {
            (false, false, _) => {
                // Re-home documents whose folder doesn't match Outline's hierarchy
                // (e.g. previously imported flat). Pending images are imported in Phase 4.5.
                if config.sync_mode.allows_pull() {
                    let desired_folder =
                        outline_target_folder_for(&remote, &remote_by_id, &tree, &target_folder);
                    let moved = ensure_doc_folder(
                        host,
                        workspace,
                        &mut folders,
                        &local_by_id,
                        &rec.refmd_id,
                        &desired_folder,
                    )?;
                    if moved {
                        let (new_rec, meta) = build_record_and_meta(
                            &rec.refmd_id,
                            &remote,
                            &local_doc.title,
                            &local_norm,
                            rec.imported_attachments.clone(),
                        );
                        write_doc_meta(host, &rec.refmd_id, &meta);
                        state.records_by_outline.insert(outline_id, new_rec);
                        summary.pulled += 1;
                        maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
                    }
                }
            }
            (false, true, mode) if mode.allows_pull() => {
                let desired_title = sanitize_title_segment(&remote.title);
                if local_doc.title != desired_title {
                    host.document_rename(&rec.refmd_id, &desired_title)?;
                }
                let desired_folder =
                    outline_target_folder_for(&remote, &remote_by_id, &tree, &target_folder);
                let _ = ensure_doc_folder(
                    host,
                    workspace,
                    &mut folders,
                    &local_by_id,
                    &rec.refmd_id,
                    &desired_folder,
                )?;
                let mut imported_map = rec.imported_attachments.clone();
                let (final_remote, img_ok, img_err) = import_outline_images(
                    host,
                    client,
                    &rec.refmd_id,
                    &remote_norm,
                    &mut imported_map,
                );
                summary.images_imported += img_ok;
                summary.images_failed += img_err;

                save_text_if_changed(host, &rec.refmd_id, &final_remote)?;
                let (new_rec, meta) = build_record_and_meta(
                    &rec.refmd_id,
                    &remote,
                    &desired_title,
                    &final_remote,
                    imported_map,
                );
                write_doc_meta(host, &rec.refmd_id, &meta);
                state.records_by_outline.insert(outline_id, new_rec);
                summary.pulled += 1;
                maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
            }
            (true, false, mode) if mode.allows_push() => {
                let push_text = restore_outline_image_urls(&local_norm, &rec.imported_attachments);
                let updated = client.update_document(&UpdateOutlineDoc {
                    id: &remote.id,
                    title: &local_doc.title,
                    text: &push_text,
                    publish: None,
                })?;
                let (new_rec, meta) = build_record_and_meta(
                    &rec.refmd_id,
                    &updated,
                    &local_doc.title,
                    &local_norm,
                    rec.imported_attachments,
                );
                write_doc_meta(host, &rec.refmd_id, &meta);
                state.records_by_outline.insert(outline_id, new_rec);
                summary.pushed += 1;
                maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
            }
            (true, true, SyncMode::Bidirectional) => {
                let desired_folder =
                    outline_target_folder_for(&remote, &remote_by_id, &tree, &target_folder);
                let _ = ensure_doc_folder(
                    host,
                    workspace,
                    &mut folders,
                    &local_by_id,
                    &rec.refmd_id,
                    &desired_folder,
                )?;
                let mut imported_map = rec.imported_attachments.clone();
                let (final_remote, img_ok, img_err) = import_outline_images(
                    host,
                    client,
                    &rec.refmd_id,
                    &remote_norm,
                    &mut imported_map,
                );
                summary.images_imported += img_ok;
                summary.images_failed += img_err;

                let base_owned = rec.base_text.clone().or_else(|| {
                    data_get::<H, DocumentLinkMeta>(
                        host,
                        &DataPlace::Document(rec.refmd_id.clone()),
                    )
                    .ok()
                    .flatten()
                    .and_then(|m| m.base_text)
                });
                let base = base_owned.as_deref().unwrap_or("");
                let merged = merge_three_way(base, &local_norm, &final_remote);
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
                    let (new_rec, meta) = build_record_and_meta(
                        &rec.refmd_id,
                        &remote,
                        &chosen_title,
                        &final_remote,
                        imported_map,
                    );
                    write_doc_meta(host, &rec.refmd_id, &meta);
                    state.records_by_outline.insert(outline_id, new_rec);
                    summary.conflicts += 1;
                } else {
                    let push_text = restore_outline_image_urls(&merged.text, &imported_map);
                    let updated = client.update_document(&UpdateOutlineDoc {
                        id: &remote.id,
                        title: &chosen_title,
                        text: &push_text,
                        publish: None,
                    })?;
                    let (new_rec, meta) = build_record_and_meta(
                        &rec.refmd_id,
                        &updated,
                        &chosen_title,
                        &merged.text,
                        imported_map,
                    );
                    write_doc_meta(host, &rec.refmd_id, &meta);
                    state.records_by_outline.insert(outline_id, new_rec);
                    summary.pulled += 1;
                    summary.pushed += 1;
                }
                maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
            }
            (true, true, SyncMode::PullOnly) => {
                let desired_title = sanitize_title_segment(&remote.title);
                if local_doc.title != desired_title {
                    host.document_rename(&rec.refmd_id, &desired_title)?;
                }
                let desired_folder =
                    outline_target_folder_for(&remote, &remote_by_id, &tree, &target_folder);
                let _ = ensure_doc_folder(
                    host,
                    workspace,
                    &mut folders,
                    &local_by_id,
                    &rec.refmd_id,
                    &desired_folder,
                )?;
                let mut imported_map = rec.imported_attachments.clone();
                let (final_remote, img_ok, img_err) = import_outline_images(
                    host,
                    client,
                    &rec.refmd_id,
                    &remote_norm,
                    &mut imported_map,
                );
                summary.images_imported += img_ok;
                summary.images_failed += img_err;

                save_text_if_changed(host, &rec.refmd_id, &final_remote)?;
                let (new_rec, meta) = build_record_and_meta(
                    &rec.refmd_id,
                    &remote,
                    &desired_title,
                    &final_remote,
                    imported_map,
                );
                write_doc_meta(host, &rec.refmd_id, &meta);
                state.records_by_outline.insert(outline_id, new_rec);
                summary.pulled += 1;
                maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
            }
            (true, true, SyncMode::PushOnly) => {
                let push_text = restore_outline_image_urls(&local_norm, &rec.imported_attachments);
                let updated = client.update_document(&UpdateOutlineDoc {
                    id: &remote.id,
                    title: &local_doc.title,
                    text: &push_text,
                    publish: None,
                })?;
                let (new_rec, meta) = build_record_and_meta(
                    &rec.refmd_id,
                    &updated,
                    &local_doc.title,
                    &local_norm,
                    rec.imported_attachments,
                );
                write_doc_meta(host, &rec.refmd_id, &meta);
                state.records_by_outline.insert(outline_id, new_rec);
                summary.pushed += 1;
                maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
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
        let mut new_remote_ids: Vec<String> = all_remote_ids
            .iter()
            .filter(|id| {
                !state.records_by_outline.contains_key(*id)
                    && !state.excluded_outline_ids.contains(*id)
            })
            .cloned()
            .collect();
        new_remote_ids.sort_by_key(|id| {
            let fallback_parent = remote_by_id
                .get(id)
                .and_then(|d| d.parent_document_id.as_deref());
            outline_target_folder_for_id(id, fallback_parent, &remote_by_id, &tree, &target_folder)
                .matches('/')
                .count()
        });

        if yielded {
            summary.remaining += new_remote_ids.len();
        } else {
            let import_total = new_remote_ids.len();
            let already_synced_count = state
                .records_by_outline
                .keys()
                .filter(|id| all_remote_ids.contains(*id))
                .count();
            let progress_total = remote_total.max(already_synced_count + import_total);
            for (idx, remote_id) in new_remote_ids.into_iter().enumerate() {
                if idx >= MAX_DOCS_PER_CHUNK || budget_exceeded(host, started_ms) {
                    summary.remaining += import_total - idx;
                    yielded = true;
                    break;
                }
                if !remote_by_id.contains_key(&remote_id) {
                    match client.get_document(&remote_id) {
                        Ok(mut fetched) if fetched.is_active() => {
                            if let Some(entry) = tree.get(&remote_id) {
                                fetched.parent_document_id = entry.parent_id.clone();
                            }
                            if fetched.collection_id.is_none() {
                                fetched.collection_id = Some(collection_id.to_owned());
                            }
                            remote_by_id.insert(remote_id.clone(), fetched);
                        }
                        Ok(_) => continue,
                        Err(_) => {
                            summary.failed_remote += 1;
                            continue;
                        }
                    }
                }
                let Some(remote) = remote_by_id.get(&remote_id).cloned() else {
                    continue;
                };
                host.progress_set(
                    &crate::locale::t_with(
                        lang,
                        "progress.importing_doc",
                        &[("title", &remote.title)],
                    ),
                    Some((already_synced_count + idx + 1) as u64),
                    Some(progress_total as u64),
                );
                let desired_folder =
                    outline_target_folder_for(&remote, &remote_by_id, &tree, &target_folder);
                let clean_title = sanitize_title_segment(&remote.title);
                let remote_norm = normalize_newlines(&remote.text);

                if let Some(existing_local_id) =
                    unlinked_local_by_path.remove(&(desired_folder.clone(), clean_title.clone()))
                {
                    let local_full = host.document_get(&existing_local_id)?;
                    let local_norm = normalize_newlines(&local_full.text);
                    if local_norm == remote_norm || local_norm.trim().is_empty() {
                        save_text_if_changed(host, &existing_local_id, &remote_norm)?;
                        let (rec, meta) = build_record_and_meta(
                            &existing_local_id,
                            &remote,
                            &clean_title,
                            &remote_norm,
                            BTreeMap::new(),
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
                            &remote,
                            &clean_title,
                            &remote_norm,
                            BTreeMap::new(),
                        );
                        write_doc_meta(host, &existing_local_id, &meta);
                        state.records_by_outline.insert(remote.id.clone(), rec);
                        linked_refmd_ids.insert(existing_local_id);
                        summary.conflicts += usize::from(merged.has_conflicts);
                    }
                    maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
                    continue;
                }

                // Phase 4 imports document text and folder hierarchy first (zero image
                // HTTP fetches) so all documents and nested folders appear immediately.
                // Images are downloaded in Phase 4.5 within the chunk budget.
                let folder_id = folders.ensure_path(host, workspace, &desired_folder)?;
                let created = host.document_create(&CreateDocument {
                    workspace: workspace.to_owned(),
                    title: clean_title.clone(),
                    kind: None,
                    parent: folder_id,
                    text: Some(remote_norm.clone()),
                })?;

                let (rec, meta) = build_record_and_meta(
                    &created.document,
                    &remote,
                    &clean_title,
                    &remote_norm,
                    BTreeMap::new(),
                );
                write_doc_meta(host, &created.document, &meta);
                state.records_by_outline.insert(remote.id.clone(), rec);
                linked_refmd_ids.insert(created.document);
                summary.created_local += 1;
                maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
            }
        }

        // 4.5. Import Outline images across synced documents in a dedicated,
        // budget-capped pass so images never block initial document/hierarchy import.
        let mut docs_with_pending_images: Vec<String> = Vec::new();
        for (oid, rec) in &state.records_by_outline {
            if let Some(remote) = remote_by_id.get(oid) {
                let remote_norm = normalize_newlines(&remote.text);
                if has_unimported_outline_images(
                    &remote_norm,
                    client.base_url(),
                    &rec.imported_attachments,
                    &rec.skipped_attachments,
                ) {
                    docs_with_pending_images.push(oid.clone());
                }
            }
        }
        if yielded {
            summary.remaining_images += docs_with_pending_images.len();
        } else if !docs_with_pending_images.is_empty() {
            let img_docs_total = docs_with_pending_images.len();
            let mut chunk_images = 0usize;
            let mut chunk_bytes = 0usize;
            for (idx, oid) in docs_with_pending_images.into_iter().enumerate() {
                if budget_exceeded(host, started_ms)
                    || chunk_images >= MAX_IMAGES_PER_CHUNK
                    || chunk_bytes >= MAX_IMAGE_BYTES_PER_CHUNK
                {
                    summary.remaining_images += img_docs_total - idx;
                    yielded = true;
                    break;
                }
                let Some(rec) = state.records_by_outline.get(&oid).cloned() else {
                    continue;
                };
                let Some(remote) = remote_by_id.get(&oid).cloned() else {
                    continue;
                };
                host.progress_set(
                    &crate::locale::t_with(
                        lang,
                        "progress.importing_images",
                        &[("title", &remote.title)],
                    ),
                    Some(idx as u64 + 1),
                    Some(img_docs_total as u64),
                );
                let Ok(local_doc) = host.document_get(&rec.refmd_id) else {
                    continue;
                };
                let local_norm = normalize_newlines(&local_doc.text);
                let mut imported_map = rec.imported_attachments.clone();
                let mut skipped_set = rec.skipped_attachments.clone();
                let mut local_img_count = chunk_images;
                let (rewritten, img_ok, img_err, doc_bytes, had_more) =
                    import_outline_images_budgeted(
                        host,
                        client,
                        &rec.refmd_id,
                        &local_norm,
                        &mut imported_map,
                        &mut skipped_set,
                        |so_far_bytes| {
                            let stop = budget_exceeded(host, started_ms)
                                || local_img_count >= MAX_IMAGES_PER_CHUNK
                                || (chunk_bytes + so_far_bytes) >= MAX_IMAGE_BYTES_PER_CHUNK;
                            if !stop {
                                local_img_count += 1;
                            }
                            stop
                        },
                    );
                chunk_images += img_ok + img_err;
                chunk_bytes += doc_bytes;
                summary.images_imported += img_ok;
                summary.images_failed += img_err;

                // If local text no longer references an Outline image URL that
                // still appears in remote text, mark those remote-only IDs as
                // skipped so Phase 4.5 never loops over this document again.
                if img_ok == 0 && img_err == 0 && !had_more {
                    let remote_norm = normalize_newlines(&remote.text);
                    for att_id in outline_attachment_ids_in(&remote_norm, client.base_url()) {
                        if !imported_map.contains_key(&att_id) {
                            skipped_set.insert(att_id);
                        }
                    }
                }

                let skipped_changed = skipped_set != rec.skipped_attachments;
                if img_ok > 0 || img_err > 0 || skipped_changed {
                    let synced_text = if img_ok > 0 {
                        save_text_if_changed(host, &rec.refmd_id, &rewritten)?;
                        &rewritten
                    } else {
                        &local_norm
                    };
                    let (mut new_rec, meta) = build_record_and_meta(
                        &rec.refmd_id,
                        &remote,
                        &local_doc.title,
                        synced_text,
                        imported_map,
                    );
                    new_rec.skipped_attachments = skipped_set;
                    write_doc_meta(host, &rec.refmd_id, &meta);
                    state.records_by_outline.insert(oid, new_rec);
                    state.last_sync_ms = host.time_now().unwrap_or(state.last_sync_ms);
                    save_workspace_state(host, workspace, &state)?;
                    dirty_since_checkpoint = 0;
                }
                if had_more {
                    summary.remaining_images += img_docs_total - idx;
                    yielded = true;
                    break;
                }
            }
        }
    }

    // 5. Push new local Markdown documents inside `target_folder` to Outline.
    if config.sync_mode.allows_push() {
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

        if yielded {
            summary.remaining += new_locals.len();
        } else {
            let push_total = new_locals.len();
            for (idx, local_sum) in new_locals.into_iter().enumerate() {
                if budget_exceeded(host, started_ms) {
                    summary.remaining += push_total - idx;
                    break;
                }
                host.progress_set(
                    &crate::locale::t_with(
                        lang,
                        "progress.pushing_doc",
                        &[("title", &local_sum.title)],
                    ),
                    Some(idx as u64 + 1),
                    Some(push_total as u64),
                );
                let doc_folder = folders.folder_path_of_doc(local_sum);
                let rel_dir = relative_subfolder(&doc_folder, &target_folder);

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
                    publish: true,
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
                    BTreeMap::new(),
                );
                write_doc_meta(host, &local_sum.document, &meta);
                state
                    .records_by_outline
                    .insert(created_remote.id.clone(), rec);
                linked_refmd_ids.insert(local_sum.document.clone());
                summary.created_remote += 1;
                maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
            }
        }
    }

    summary.synced_total = state
        .records_by_outline
        .keys()
        .filter(|id| all_remote_ids.contains(*id))
        .count();
    state.last_sync_ms = host.time_now().unwrap_or(state.last_sync_ms);
    save_workspace_state(host, workspace, &state)?;
    if summary.has_more() {
        *cached_snapshot = Some(CollectionSnapshot {
            docs: remote_by_id,
            tree,
            missing_tree_ids,
        });
    } else {
        *cached_snapshot = None;
    }
    host.progress_set("", None, None);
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
            publish: true,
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

        let (rec, meta) = build_record_and_meta(
            &created_local.document,
            &created_remote,
            segment,
            "",
            BTreeMap::new(),
        );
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
