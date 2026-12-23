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
    has_unimported_outline_images, import_outline_images_budgeted, localize_known_outline_images,
    outline_attachment_ids_in, restore_outline_image_urls,
};
use crate::merge::{content_hash, merge_three_way, normalize_newlines};
use crate::outline::{
    CollectionSnapshot, CreateOutlineDoc, OutlineClient, OutlineDocument, OutlineTreeEntry,
    UpdateOutlineDoc,
};

/// Default soft wall-clock budget per sync chunk (15 seconds, leaving 45 seconds
/// of headroom below RefMD's untouched 60-second sandbox deadline so even a slow
/// single HTTP fetch + redirect + attachment write cannot time out).
pub const DEFAULT_SYNC_BUDGET_MS: u64 = 15_000;
/// Cap newly imported documents per chunk so WASM CPU stays well under RefMD's
/// 2-second per-request CPU budget.
const MAX_DOCS_PER_CHUNK: usize = 40;
/// Cap downloaded images and total base64 bytes per chunk so WASM JSON/base64
/// processing never approaches RefMD's 2-second CPU budget or 128 MiB byte cap.
const MAX_IMAGES_PER_CHUNK: usize = 8;
const MAX_IMAGE_BYTES_PER_CHUNK: usize = 6 * 1024 * 1024;
const CHECKPOINT_INTERVAL: usize = 25;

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
    /// Redirect origins denied by RefMD `network:user` (e.g. S3/R2 storage).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub denied_origins: BTreeSet<String>,
    /// Recommended delay before the next continuation chunk (e.g. HTTP 429 backoff).
    #[serde(default)]
    pub continue_delay_ms: u64,
    /// True when sync paused waiting for the user to grant a denied origin.
    #[serde(default)]
    pub paused_for_permission: bool,
    /// Most recent transient/host error during image import (if any), surfaced
    /// in status text instead of silently retrying without feedback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_image_error: Option<String>,
}

impl SyncSummary {
    pub fn has_more(&self) -> bool {
        self.remaining > 0 || self.remaining_images > 0
    }

    pub fn should_continue(&self) -> bool {
        self.has_more() && !self.paused_for_permission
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
    if replaced.is_empty() || replaced == "." || replaced == ".." {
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
    local_by_id: &mut BTreeMap<String, DocumentSummary>,
    refmd_id: &str,
    desired_folder: &str,
) -> Result<bool, Error> {
    let needs_move = local_by_id
        .get(refmd_id)
        .is_some_and(|summary_doc| folders.folder_path_of_doc(summary_doc) != desired_folder);
    if !needs_move {
        return Ok(false);
    }
    let folder_id = folders.ensure_path(host, workspace, desired_folder)?;
    host.document_move(refmd_id, folder_id.as_deref())?;
    if let Some(summary_doc) = local_by_id.get_mut(refmd_id) {
        summary_doc.parent = folder_id;
        summary_doc.path = if desired_folder.is_empty() {
            summary_doc.title.clone()
        } else {
            format!("{desired_folder}/{}", summary_doc.title)
        };
    }
    Ok(true)
}

fn budget_exceeded<H: HostApi>(host: &H, started_ms: u64, budget_ms: u64) -> bool {
    if started_ms == 0 {
        return false;
    }
    let now = host.time_now().unwrap_or(started_ms);
    now.saturating_sub(started_ms) >= budget_ms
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

fn record_belongs_to_collection(rec: &SyncedDocRecord, collection_id: &str) -> bool {
    rec.collection_id.is_empty() || rec.collection_id == collection_id
}

fn build_record_and_meta(
    refmd_id: &str,
    remote: &OutlineDocument,
    synced_title: &str,
    synced_text: &str,
    imported_attachments: BTreeMap<String, String>,
    skipped_attachments: BTreeSet<String>,
    images_done: bool,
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
        // `base_text`, `imported_attachments`, and `skipped_attachments` are
        // persisted per-document in `DocumentLinkMeta` so `WorkspaceSyncState`
        // stays tiny and fast even for collections with 686+ docs & 4000+ images.
        base_text: None,
        imported_attachments: BTreeMap::new(),
        skipped_attachments: BTreeSet::new(),
        images_done,
    };

    let meta = DocumentLinkMeta {
        outline_id: remote.id.clone(),
        outline_url: remote.url.clone(),
        collection_id,
        last_revision: remote.revision,
        base_title: synced_title.to_owned(),
        base_hash: hash,
        base_text: snap,
        imported_attachments,
        skipped_attachments,
    };

    (record, meta)
}

fn write_doc_meta<H: HostApi>(host: &H, refmd_id: &str, meta: &DocumentLinkMeta) {
    let _ = data_set(host, &DataPlace::Document(refmd_id.to_owned()), meta);
}

fn load_doc_meta<H: HostApi>(host: &H, rec: &SyncedDocRecord) -> DocumentLinkMeta {
    let mut meta =
        data_get::<H, DocumentLinkMeta>(host, &DataPlace::Document(rec.refmd_id.clone()))
            .ok()
            .flatten()
            .unwrap_or_default();
    if meta.base_text.is_none() {
        meta.base_text = rec.base_text.clone();
    }
    for (k, v) in &rec.imported_attachments {
        meta.imported_attachments
            .entry(k.clone())
            .or_insert_with(|| v.clone());
    }
    for id in &rec.skipped_attachments {
        meta.skipped_attachments.insert(id.clone());
    }
    meta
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
    synchronize_workspace_with_options(
        host,
        client,
        workspace,
        config,
        lang,
        &mut cache,
        false,
        DEFAULT_SYNC_BUDGET_MS,
    )
}

/// Synchronizes `workspace` with the configured Outline collection, optionally
/// reusing a cached `CollectionSnapshot` and skipping Phase 3 full rescanning
/// on automatic continuation chunks.
#[allow(clippy::too_many_arguments)]
pub fn synchronize_workspace_with_cache<H: HostApi>(
    host: &H,
    client: &OutlineClient<'_, H>,
    workspace: &str,
    config: &OutlineConfig,
    lang: &str,
    cached_snapshot: &mut Option<CollectionSnapshot>,
    is_continuation: bool,
) -> Result<SyncSummary, Error> {
    synchronize_workspace_with_options(
        host,
        client,
        workspace,
        config,
        lang,
        cached_snapshot,
        is_continuation,
        DEFAULT_SYNC_BUDGET_MS,
    )
}

/// Full sync entry point with configurable wall-clock budget (used by `auto-sync`).
#[allow(clippy::too_many_arguments)]
pub fn synchronize_workspace_with_options<H: HostApi>(
    host: &H,
    client: &OutlineClient<'_, H>,
    workspace: &str,
    config: &OutlineConfig,
    lang: &str,
    cached_snapshot: &mut Option<CollectionSnapshot>,
    is_continuation: bool,
    budget_ms: u64,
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
    let target_folder = normalize_folder_path(&config.target_folder);

    // 1. Fetch remote documents (with authoritative tree hierarchy) in
    // resumable time-budgeted chunks, reusing the cached snapshot across
    // automatic multi-chunk continuation.
    let existing_snapshot = if is_continuation {
        cached_snapshot.take()
    } else {
        None
    };
    let mut snapshot =
        client.list_collection_documents_budgeted(collection_id, existing_snapshot, || {
            budget_exceeded(host, started_ms, budget_ms)
        })?;
    if !snapshot.listing_complete {
        let fetched = snapshot.docs.len();
        let estimated_total = snapshot.tree.len().max(fetched);
        summary.remote_total = estimated_total;
        summary.remaining = estimated_total.saturating_sub(fetched).max(1);
        host.progress_set(
            &crate::locale::t(lang, "progress.syncing"),
            Some(fetched as u64),
            Some(estimated_total as u64),
        );
        *cached_snapshot = Some(snapshot);
        return Ok(summary);
    }

    let mut all_remote_ids: BTreeSet<String> = snapshot.docs.keys().cloned().collect();
    for id in snapshot.tree.keys() {
        all_remote_ids.insert(id.clone());
    }
    let remote_total = all_remote_ids.len();
    summary.remote_total = remote_total;
    state.last_remote_total = remote_total;

    // If listing itself consumed the soft budget, yield immediately before
    // loading local folders/documents so we stay well under the 60s sandbox cap.
    if budget_exceeded(host, started_ms, budget_ms) {
        summary.synced_total = state
            .records_by_outline
            .keys()
            .filter(|id| all_remote_ids.contains(*id))
            .count();
        summary.remaining = remote_total.saturating_sub(summary.synced_total).max(1);
        host.progress_set(
            &crate::locale::t(lang, "progress.syncing"),
            Some(summary.synced_total as u64),
            Some(remote_total as u64),
        );
        *cached_snapshot = Some(snapshot);
        return Ok(summary);
    }

    // Fast path: if this is an image-only continuation chunk (all new remote docs
    // already imported and no push work), skip `folders_list` and `documents_list`.
    let has_unimported_remote = config.sync_mode.allows_pull()
        && all_remote_ids.iter().any(|id| {
            !state.records_by_outline.contains_key(id)
                && !state.excluded_outline_ids.contains(id)
                && !snapshot.failed_tree_ids.contains(id)
        });
    let image_only_continuation = is_continuation
        && snapshot.reconciled
        && !has_unimported_remote
        && !config.sync_mode.allows_push();

    let mut yielded = false;
    let mut chunk_images = 0usize;
    let mut chunk_bytes = 0usize;

    if !image_only_continuation {
        let mut folders = FolderIndex::load(host, workspace)?;
        if !target_folder.is_empty() {
            let _ = folders.ensure_path(host, workspace, &target_folder)?;
        }

        let all_local_docs = host.documents_list(Some(workspace))?;
        let mut local_by_id: BTreeMap<String, DocumentSummary> = all_local_docs
            .into_iter()
            .filter(|d| is_markdown_kind(&d.kind))
            .map(|d| (d.document.clone(), d))
            .collect();

        // 2. Clean up state records where remote or local side was deleted (once per sync).
        if !snapshot.reconciled {
            let tracked_outline_ids: Vec<String> =
                state.records_by_outline.keys().cloned().collect();
            for outline_id in tracked_outline_ids {
                let Some(rec) = state.records_by_outline.get(&outline_id).cloned() else {
                    continue;
                };
                if !record_belongs_to_collection(&rec, collection_id) {
                    continue;
                }
                let has_local = local_by_id.contains_key(&rec.refmd_id);
                let has_remote = all_remote_ids.contains(&outline_id);

                match (has_local, has_remote) {
                    (false, _) => {
                        state.records_by_outline.remove(&outline_id);
                        if config.sync_mode != SyncMode::PullOnly {
                            state.excluded_outline_ids.insert(outline_id);
                        }
                    }
                    (true, false) => {
                        state.records_by_outline.remove(&outline_id);
                        state.excluded_refmd_ids.insert(rec.refmd_id.clone());
                        let _ = host.data_set_raw(
                            &DataPlace::Document(rec.refmd_id),
                            &serde_json::Value::Null,
                        );
                        summary.unlinked_remote_deleted += 1;
                    }
                    (true, true) => {}
                }
            }
        }

        // 3. Reconcile already-linked documents present on both sides (once per sync).
        // Never downloads images inline — Phase 4.5 handles all image downloads under budget.
        let active_outline_ids: Vec<String> = if snapshot.reconciled {
            Vec::new()
        } else {
            state
                .records_by_outline
                .iter()
                .filter(|(oid, rec)| {
                    record_belongs_to_collection(rec, collection_id)
                        && all_remote_ids.contains(*oid)
                })
                .map(|(oid, _)| oid.clone())
                .collect()
        };
        if !snapshot.reconciled {
            snapshot.reconciled = true;
        }

        let active_total = active_outline_ids.len();
        for (idx, outline_id) in active_outline_ids.into_iter().enumerate() {
            if budget_exceeded(host, started_ms, budget_ms) {
                summary.remaining += active_total - idx;
                yielded = true;
                break;
            }
            let rec = state.records_by_outline[&outline_id].clone();
            if !snapshot.docs.contains_key(&outline_id) {
                if snapshot.failed_tree_ids.contains(&outline_id) {
                    continue;
                }
                match client.get_document(&outline_id) {
                    Ok(mut fetched) if fetched.is_active() => {
                        if let Some(entry) = snapshot.tree.get(&outline_id) {
                            fetched.parent_document_id = entry.parent_id.clone();
                        }
                        if fetched.collection_id.is_none() {
                            fetched.collection_id = Some(collection_id.to_owned());
                        }
                        snapshot.docs.insert(outline_id.clone(), fetched);
                    }
                    Ok(_) => continue,
                    Err(err) => {
                        if err.code == "not_found" || err.code == "denied" {
                            snapshot.failed_tree_ids.insert(outline_id.clone());
                        }
                        summary.failed_remote += 1;
                        continue;
                    }
                }
            }
            let Some(remote) = snapshot.docs.get(&outline_id).cloned() else {
                continue;
            };

            // Fast path in PullOnly mode: if remote metadata is unchanged and
            // local folder already matches, skip loading full local text.
            if config.sync_mode == SyncMode::PullOnly
                && remote.revision == rec.last_revision
                && remote.updated_at == rec.last_updated_at
                && remote.title == rec.base_title
                && remote.parent_document_id == rec.parent_outline_id
            {
                let desired_folder = outline_target_folder_for(
                    &remote,
                    &snapshot.docs,
                    &snapshot.tree,
                    &target_folder,
                );
                if ensure_doc_folder(
                    host,
                    workspace,
                    &mut folders,
                    &mut local_by_id,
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
            let doc_meta = load_doc_meta(host, &rec);
            let local_norm = normalize_newlines(&local_doc.text);
            let remote_norm = normalize_newlines(&remote.text);
            let remote_localized = localize_known_outline_images(
                &remote_norm,
                client.base_url(),
                &doc_meta.imported_attachments,
            );
            let local_hash = content_hash(&local_norm);
            let remote_hash = content_hash(&remote_localized);

            let local_changed = local_hash != rec.base_hash || local_doc.title != rec.base_title;
            let remote_changed = remote_hash != rec.base_hash
                || remote.title != rec.base_title
                || remote.parent_document_id != rec.parent_outline_id;

            match (local_changed, remote_changed, config.sync_mode) {
                (false, false, _) => {
                    if config.sync_mode.allows_pull() {
                        let desired_folder = outline_target_folder_for(
                            &remote,
                            &snapshot.docs,
                            &snapshot.tree,
                            &target_folder,
                        );
                        let moved = ensure_doc_folder(
                            host,
                            workspace,
                            &mut folders,
                            &mut local_by_id,
                            &rec.refmd_id,
                            &desired_folder,
                        )?;
                        if moved {
                            let (new_rec, meta) = build_record_and_meta(
                                &rec.refmd_id,
                                &remote,
                                &local_doc.title,
                                &local_norm,
                                doc_meta.imported_attachments.clone(),
                                doc_meta.skipped_attachments.clone(),
                                rec.images_done,
                            );
                            write_doc_meta(host, &rec.refmd_id, &meta);
                            state.records_by_outline.insert(outline_id, new_rec);
                            summary.pulled += 1;
                            maybe_checkpoint(
                                host,
                                workspace,
                                &mut state,
                                &mut dirty_since_checkpoint,
                            )?;
                        }
                    }
                }
                (false, true, mode) if mode.allows_pull() => {
                    let desired_title = sanitize_title_segment(&remote.title);
                    if local_doc.title != desired_title {
                        host.document_rename(&rec.refmd_id, &desired_title)?;
                    }
                    let desired_folder = outline_target_folder_for(
                        &remote,
                        &snapshot.docs,
                        &snapshot.tree,
                        &target_folder,
                    );
                    let _ = ensure_doc_folder(
                        host,
                        workspace,
                        &mut folders,
                        &mut local_by_id,
                        &rec.refmd_id,
                        &desired_folder,
                    )?;
                    save_text_if_changed(host, &rec.refmd_id, &remote_localized)?;
                    let images_done = !has_unimported_outline_images(
                        &remote_norm,
                        client.base_url(),
                        &doc_meta.imported_attachments,
                        &doc_meta.skipped_attachments,
                    );
                    let (new_rec, meta) = build_record_and_meta(
                        &rec.refmd_id,
                        &remote,
                        &desired_title,
                        &remote_localized,
                        doc_meta.imported_attachments.clone(),
                        doc_meta.skipped_attachments.clone(),
                        images_done,
                    );
                    write_doc_meta(host, &rec.refmd_id, &meta);
                    state.records_by_outline.insert(outline_id, new_rec);
                    summary.pulled += 1;
                    maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
                }
                (true, false, mode) if mode.allows_push() => {
                    let push_text =
                        restore_outline_image_urls(&local_norm, &doc_meta.imported_attachments);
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
                        doc_meta.imported_attachments.clone(),
                        doc_meta.skipped_attachments.clone(),
                        rec.images_done,
                    );
                    write_doc_meta(host, &rec.refmd_id, &meta);
                    state.records_by_outline.insert(outline_id, new_rec);
                    summary.pushed += 1;
                    maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
                }
                (true, true, SyncMode::Bidirectional) => {
                    let desired_folder = outline_target_folder_for(
                        &remote,
                        &snapshot.docs,
                        &snapshot.tree,
                        &target_folder,
                    );
                    let _ = ensure_doc_folder(
                        host,
                        workspace,
                        &mut folders,
                        &mut local_by_id,
                        &rec.refmd_id,
                        &desired_folder,
                    )?;
                    let base = doc_meta.base_text.as_deref().unwrap_or("");
                    let merged = merge_three_way(base, &local_norm, &remote_localized);
                    let chosen_title = if remote.title != rec.base_title {
                        sanitize_title_segment(&remote.title)
                    } else {
                        local_doc.title.clone()
                    };

                    if local_doc.title != chosen_title {
                        host.document_rename(&rec.refmd_id, &chosen_title)?;
                    }
                    save_text_if_changed(host, &rec.refmd_id, &merged.text)?;
                    let images_done = !has_unimported_outline_images(
                        &remote_norm,
                        client.base_url(),
                        &doc_meta.imported_attachments,
                        &doc_meta.skipped_attachments,
                    );

                    if merged.has_conflicts {
                        let (new_rec, meta) = build_record_and_meta(
                            &rec.refmd_id,
                            &remote,
                            &chosen_title,
                            &remote_localized,
                            doc_meta.imported_attachments.clone(),
                            doc_meta.skipped_attachments.clone(),
                            images_done,
                        );
                        write_doc_meta(host, &rec.refmd_id, &meta);
                        state.records_by_outline.insert(outline_id, new_rec);
                        summary.conflicts += 1;
                    } else {
                        let push_text = restore_outline_image_urls(
                            &merged.text,
                            &doc_meta.imported_attachments,
                        );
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
                            doc_meta.imported_attachments.clone(),
                            doc_meta.skipped_attachments.clone(),
                            images_done,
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
                    let desired_folder = outline_target_folder_for(
                        &remote,
                        &snapshot.docs,
                        &snapshot.tree,
                        &target_folder,
                    );
                    let _ = ensure_doc_folder(
                        host,
                        workspace,
                        &mut folders,
                        &mut local_by_id,
                        &rec.refmd_id,
                        &desired_folder,
                    )?;
                    save_text_if_changed(host, &rec.refmd_id, &remote_localized)?;
                    let images_done = !has_unimported_outline_images(
                        &remote_norm,
                        client.base_url(),
                        &doc_meta.imported_attachments,
                        &doc_meta.skipped_attachments,
                    );
                    let (new_rec, meta) = build_record_and_meta(
                        &rec.refmd_id,
                        &remote,
                        &desired_title,
                        &remote_localized,
                        doc_meta.imported_attachments.clone(),
                        doc_meta.skipped_attachments.clone(),
                        images_done,
                    );
                    write_doc_meta(host, &rec.refmd_id, &meta);
                    state.records_by_outline.insert(outline_id, new_rec);
                    summary.pulled += 1;
                    maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
                }
                (true, true, SyncMode::PushOnly) => {
                    let push_text =
                        restore_outline_image_urls(&local_norm, &doc_meta.imported_attachments);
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
                        doc_meta.imported_attachments.clone(),
                        doc_meta.skipped_attachments.clone(),
                        rec.images_done,
                    );
                    write_doc_meta(host, &rec.refmd_id, &meta);
                    state.records_by_outline.insert(outline_id, new_rec);
                    summary.pushed += 1;
                    maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
                }
                _ => {}
            }
        }

        // Index currently linked RefMD document IDs and unlinked local docs in target scope.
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

        // 4. Import new Outline documents (top-down by ancestor depth, text-first).
        if config.sync_mode.allows_pull() {
            let mut new_remote_ids: Vec<String> = all_remote_ids
                .iter()
                .filter(|id| {
                    !state.records_by_outline.contains_key(*id)
                        && !state.excluded_outline_ids.contains(*id)
                        && !snapshot.failed_tree_ids.contains(*id)
                })
                .cloned()
                .collect();
            new_remote_ids.sort_by_key(|id| {
                let fallback_parent = snapshot
                    .docs
                    .get(id)
                    .and_then(|d| d.parent_document_id.as_deref());
                outline_target_folder_for_id(
                    id,
                    fallback_parent,
                    &snapshot.docs,
                    &snapshot.tree,
                    &target_folder,
                )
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
                    if idx >= MAX_DOCS_PER_CHUNK || budget_exceeded(host, started_ms, budget_ms) {
                        summary.remaining += import_total - idx;
                        yielded = true;
                        break;
                    }
                    if !snapshot.docs.contains_key(&remote_id) {
                        match client.get_document(&remote_id) {
                            Ok(mut fetched) if fetched.is_active() => {
                                if let Some(entry) = snapshot.tree.get(&remote_id) {
                                    fetched.parent_document_id = entry.parent_id.clone();
                                }
                                if fetched.collection_id.is_none() {
                                    fetched.collection_id = Some(collection_id.to_owned());
                                }
                                snapshot.docs.insert(remote_id.clone(), fetched);
                            }
                            Ok(_) => {
                                snapshot.failed_tree_ids.insert(remote_id);
                                continue;
                            }
                            Err(err) => {
                                if err.code == "not_found" || err.code == "denied" {
                                    snapshot.failed_tree_ids.insert(remote_id);
                                }
                                summary.failed_remote += 1;
                                continue;
                            }
                        }
                    }
                    let Some(remote) = snapshot.docs.get(&remote_id).cloned() else {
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
                    let desired_folder = outline_target_folder_for(
                        &remote,
                        &snapshot.docs,
                        &snapshot.tree,
                        &target_folder,
                    );
                    let clean_title = sanitize_title_segment(&remote.title);
                    let remote_norm = normalize_newlines(&remote.text);

                    let mut imported_map = BTreeMap::new();
                    let mut skipped_set = BTreeSet::new();
                    let mut final_text = remote_norm.clone();
                    let mut images_done = !remote_norm.contains("attachments.redirect");
                    let mut stop_after_doc = false;

                    let doc_id = if let Some(existing_local_id) = unlinked_local_by_path
                        .remove(&(desired_folder.clone(), clean_title.clone()))
                    {
                        let local_full = host.document_get(&existing_local_id)?;
                        let local_norm = normalize_newlines(&local_full.text);
                        if config.sync_mode == SyncMode::PullOnly
                            || local_norm == remote_norm
                            || local_norm.trim().is_empty()
                        {
                            save_text_if_changed(host, &existing_local_id, &remote_norm)?;
                            summary.pulled += 1;
                        } else {
                            let merged = merge_three_way("", &local_norm, &remote_norm);
                            final_text = merged.text;
                            save_text_if_changed(host, &existing_local_id, &final_text)?;
                            summary.conflicts += usize::from(merged.has_conflicts);
                        }
                        existing_local_id
                    } else {
                        let folder_id = folders.ensure_path(host, workspace, &desired_folder)?;
                        let created = host.document_create(&CreateDocument {
                            workspace: workspace.to_owned(),
                            title: clean_title.clone(),
                            kind: None,
                            parent: folder_id,
                            text: Some(final_text.clone()),
                        })?;
                        summary.created_local += 1;
                        created.document
                    };

                    // Import this document's images inline under the shared chunk budget
                    // so images appear immediately alongside the imported document.
                    if final_text.contains("attachments.redirect") {
                        let mut local_img_count = chunk_images;
                        let outcome = import_outline_images_budgeted(
                            host,
                            client,
                            &doc_id,
                            &final_text,
                            &mut imported_map,
                            &mut skipped_set,
                            |so_far_bytes| {
                                let stop = budget_exceeded(host, started_ms, budget_ms)
                                    || local_img_count >= MAX_IMAGES_PER_CHUNK
                                    || (chunk_bytes + so_far_bytes) >= MAX_IMAGE_BYTES_PER_CHUNK;
                                if !stop {
                                    local_img_count += 1;
                                }
                                stop
                            },
                        );
                        chunk_images += outcome.imported + outcome.permanent_failed;
                        chunk_bytes += outcome.bytes_transferred;
                        summary.images_imported += outcome.imported;
                        summary.images_failed += outcome.permanent_failed;
                        if outcome.imported > 0 {
                            final_text = outcome.text;
                            save_text_if_changed(host, &doc_id, &final_text)?;
                        }
                        images_done = !outcome.had_more
                            && outcome.denied_origin.is_none()
                            && outcome.backoff_ms.is_none();
                        if let Some(origin) = outcome.denied_origin {
                            summary.denied_origins.insert(origin);
                            summary.paused_for_permission = true;
                            stop_after_doc = true;
                        } else if let Some(delay) = outcome.backoff_ms {
                            summary.continue_delay_ms = summary.continue_delay_ms.max(delay);
                            if outcome.last_error.is_some() {
                                summary.last_image_error = outcome.last_error;
                            }
                            stop_after_doc = true;
                        } else if !images_done {
                            stop_after_doc = true;
                        }
                    }

                    let base_for_record = if imported_map.is_empty() {
                        remote_norm.clone()
                    } else {
                        localize_known_outline_images(
                            &remote_norm,
                            client.base_url(),
                            &imported_map,
                        )
                    };
                    let (rec, meta) = build_record_and_meta(
                        &doc_id,
                        &remote,
                        &clean_title,
                        &base_for_record,
                        imported_map,
                        skipped_set,
                        images_done,
                    );
                    write_doc_meta(host, &doc_id, &meta);
                    state.records_by_outline.insert(remote.id.clone(), rec);
                    linked_refmd_ids.insert(doc_id);
                    if !images_done && !snapshot.pending_image_docs.contains(&remote.id) {
                        snapshot.pending_image_docs.push_front(remote.id.clone());
                    }
                    maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;

                    if stop_after_doc {
                        summary.remaining += import_total - (idx + 1);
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
                if !record_belongs_to_collection(rec, collection_id) {
                    continue;
                }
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
                    if budget_exceeded(host, started_ms, budget_ms) {
                        summary.remaining += push_total - idx;
                        yielded = true;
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
                            &mut all_remote_ids,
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
                        BTreeSet::new(),
                        true,
                    );
                    write_doc_meta(host, &local_sum.document, &meta);
                    all_remote_ids.insert(created_remote.id.clone());
                    state
                        .records_by_outline
                        .insert(created_remote.id.clone(), rec);
                    linked_refmd_ids.insert(local_sum.document.clone());
                    summary.created_remote += 1;
                    maybe_checkpoint(host, workspace, &mut state, &mut dirty_since_checkpoint)?;
                }
            }
        }
    }

    // 4.5. Import Outline images across synced documents using a precomputed O(1)
    // queue stored inside `snapshot.pending_image_docs` (no 686-doc rescan per chunk).
    if config.sync_mode.allows_pull() && !yielded {
        if !snapshot.pending_image_docs_initialized {
            snapshot.pending_image_docs.clear();
            for (oid, rec) in &state.records_by_outline {
                if !record_belongs_to_collection(rec, collection_id) || rec.images_done {
                    continue;
                }
                if let Some(remote) = snapshot.docs.get(oid)
                    && remote.text.contains("attachments.redirect")
                {
                    snapshot.pending_image_docs.push_back(oid.clone());
                }
            }
            snapshot.initial_image_docs_total = snapshot.pending_image_docs.len();
            snapshot.pending_image_docs_initialized = true;
        }

        let total_img_docs = snapshot
            .initial_image_docs_total
            .max(snapshot.pending_image_docs.len());

        while let Some(oid) = snapshot.pending_image_docs.pop_front() {
            if budget_exceeded(host, started_ms, budget_ms)
                || chunk_images >= MAX_IMAGES_PER_CHUNK
                || chunk_bytes >= MAX_IMAGE_BYTES_PER_CHUNK
            {
                snapshot.pending_image_docs.push_front(oid);
                break;
            }
            let Some(rec) = state.records_by_outline.get(&oid).cloned() else {
                continue;
            };
            let Some(remote) = snapshot.docs.get(&oid).cloned() else {
                continue;
            };
            let completed_so_far = total_img_docs.saturating_sub(snapshot.pending_image_docs.len());
            host.progress_set(
                &crate::locale::t_with(
                    lang,
                    "progress.importing_images",
                    &[("title", &remote.title)],
                ),
                Some(completed_so_far as u64),
                Some(total_img_docs as u64),
            );
            let Ok(local_doc) = host.document_get(&rec.refmd_id) else {
                continue;
            };
            let doc_meta = load_doc_meta(host, &rec);
            let local_norm = normalize_newlines(&local_doc.text);
            let mut imported_map = doc_meta.imported_attachments.clone();
            let mut skipped_set = doc_meta.skipped_attachments.clone();
            let mut local_img_count = chunk_images;

            let outcome = import_outline_images_budgeted(
                host,
                client,
                &rec.refmd_id,
                &local_norm,
                &mut imported_map,
                &mut skipped_set,
                |so_far_bytes| {
                    let stop = budget_exceeded(host, started_ms, budget_ms)
                        || local_img_count >= MAX_IMAGES_PER_CHUNK
                        || (chunk_bytes + so_far_bytes) >= MAX_IMAGE_BYTES_PER_CHUNK;
                    if !stop {
                        local_img_count += 1;
                    }
                    stop
                },
            );
            chunk_images += outcome.imported + outcome.permanent_failed;
            chunk_bytes += outcome.bytes_transferred;
            summary.images_imported += outcome.imported;
            summary.images_failed += outcome.permanent_failed;

            let doc_images_complete = !outcome.had_more
                && outcome.denied_origin.is_none()
                && outcome.backoff_ms.is_none();

            if outcome.imported == 0 && outcome.permanent_failed == 0 && doc_images_complete {
                for att_id in outline_attachment_ids_in(&remote.text, client.base_url()) {
                    if !imported_map.contains_key(&att_id) {
                        skipped_set.insert(att_id);
                    }
                }
            }

            let skipped_changed = skipped_set != doc_meta.skipped_attachments;
            let done_changed = doc_images_complete && !rec.images_done;
            if outcome.imported > 0
                || outcome.permanent_failed > 0
                || skipped_changed
                || done_changed
            {
                if outcome.imported > 0 {
                    save_text_if_changed(host, &rec.refmd_id, &outcome.text)?;
                }
                let new_base_text = if content_hash(&local_norm) == rec.base_hash {
                    outcome.text.clone()
                } else if let Some(prev_base) = doc_meta.base_text.as_deref() {
                    localize_known_outline_images(prev_base, client.base_url(), &imported_map)
                } else {
                    localize_known_outline_images(
                        &normalize_newlines(&remote.text),
                        client.base_url(),
                        &imported_map,
                    )
                };
                let (new_rec, meta) = build_record_and_meta(
                    &rec.refmd_id,
                    &remote,
                    &rec.base_title,
                    &new_base_text,
                    imported_map,
                    skipped_set,
                    doc_images_complete,
                );
                write_doc_meta(host, &rec.refmd_id, &meta);
                state.records_by_outline.insert(oid.clone(), new_rec);
            }

            if let Some(origin) = outcome.denied_origin {
                summary.denied_origins.insert(origin);
                summary.paused_for_permission = true;
                snapshot.pending_image_docs.push_front(oid);
                break;
            }
            if let Some(delay) = outcome.backoff_ms {
                summary.continue_delay_ms = summary.continue_delay_ms.max(delay);
                if outcome.last_error.is_some() {
                    summary.last_image_error = outcome.last_error;
                }
                snapshot.pending_image_docs.push_front(oid);
                break;
            }
            if outcome.had_more {
                snapshot.pending_image_docs.push_front(oid);
                break;
            }
        }

        summary.remaining_images = snapshot.pending_image_docs.len();
    } else if config.sync_mode.allows_pull() && !snapshot.pending_image_docs.is_empty() {
        summary.remaining_images = snapshot.pending_image_docs.len();
    }

    summary.remote_total = all_remote_ids.len();
    state.last_remote_total = summary.remote_total;
    summary.synced_total = state
        .records_by_outline
        .keys()
        .filter(|id| all_remote_ids.contains(*id))
        .count();
    state.last_sync_ms = host.time_now().unwrap_or(state.last_sync_ms);
    save_workspace_state(host, workspace, &state)?;

    if summary.should_continue() {
        *cached_snapshot = Some(snapshot);
    } else {
        *cached_snapshot = None;
        host.progress_set("", None, None);
    }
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
    all_remote_ids: &mut BTreeSet<String>,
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
            BTreeSet::new(),
            true,
        );
        write_doc_meta(host, &created_local.document, &meta);
        all_remote_ids.insert(created_remote.id.clone());
        state
            .records_by_outline
            .insert(created_remote.id.clone(), rec);
        path_to_outline_id.insert(cur_rel.clone(), created_remote.id.clone());
        parent_oid = Some(created_remote.id);
        summary.created_remote += 1;
    }

    parent_oid.ok_or_else(|| Error::failed("Failed to resolve parent Outline document"))
}
