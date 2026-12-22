//! Outline Wiki HTTPS RPC client (`POST /api/<method>`) and attachment
//! downloader built on top of RefMD's capability-checked `network.fetch`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use refmd_sdk::Error;
use refmd_sdk::host::FetchRequest;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::extract_origin;
use crate::host_bridge::HostApi;

const PAGE_LIMIT: usize = 100;
const MAX_PAGES: usize = 200;
const MAX_REDIRECT_HOPS: usize = 4;
const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthInfo {
    pub user_name: String,
    pub team_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineCollection {
    pub id: String,
    pub name: String,
}

/// Authoritative parent link and title from `POST /api/collections.documents`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlineTreeEntry {
    pub parent_id: Option<String>,
    pub title: String,
    pub depth: usize,
}

/// Snapshot of an Outline collection combining `collections.documents` (authoritative
/// parent-child hierarchy) and paginated `documents.list` (document contents).
/// Reused across automatic continuation chunks so chunk 2..N avoid re-fetching
/// the collection or re-scanning all documents for pending images.
#[derive(Clone, Debug, Default)]
pub struct CollectionSnapshot {
    pub docs: BTreeMap<String, OutlineDocument>,
    pub tree: BTreeMap<String, OutlineTreeEntry>,
    pub missing_tree_ids: Vec<String>,
    /// Tree nodes whose `documents.info` returned a permanent failure (403/404)
    /// during this sync session, so continuation chunks do not retry them.
    pub failed_tree_ids: BTreeSet<String>,
    /// Precomputed queue of Outline document IDs that still have pending images.
    pub pending_image_docs: VecDeque<String>,
    pub pending_image_docs_initialized: bool,
    pub initial_image_docs_total: usize,
    /// Next `documents.list` pagination offset when listing spans multiple chunks.
    pub next_offset: usize,
    /// Whether `documents.list` pagination has finished for this snapshot.
    pub listing_complete: bool,
    /// Whether Phase 2/3 cleanup & reconciliation have run for this snapshot.
    pub reconciled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadedAttachment {
    pub filename: String,
    pub media_type: String,
    pub content_base64: String,
}

/// Classified error from downloading an Outline attachment so transient /
/// rate-limit / permission-denied failures are NEVER permanently blacklisted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachmentError {
    /// RefMD `network:user` capability denied for `origin` (e.g. S3/R2 redirect).
    Denied { origin: String, message: String },
    /// Outline or object storage returned HTTP 429 Too Many Requests.
    RateLimited { retry_after_ms: u64 },
    /// Transient server (5xx), timeout (408), or network error.
    Transient(String),
    /// Permanent error (400/403/404/410, invalid content-type, oversized).
    Permanent(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineDocument {
    pub id: String,
    #[serde(default)]
    pub url_id: String,
    #[serde(default)]
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub collection_id: Option<String>,
    #[serde(default)]
    pub parent_document_id: Option<String>,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub archived_at: Option<String>,
    #[serde(default)]
    pub deleted_at: Option<String>,
    #[serde(default)]
    pub template: bool,
}

impl OutlineDocument {
    pub fn is_active(&self) -> bool {
        self.archived_at.is_none() && self.deleted_at.is_none() && !self.template
    }
}

// --- Typed serde response structs (avoid allocating untyped `serde_json::Value` trees) ---

#[derive(Deserialize)]
struct ApiErrorBody {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct AuthInfoResponse {
    #[serde(default)]
    data: AuthInfoData,
}

#[derive(Default, Deserialize)]
struct AuthInfoData {
    #[serde(default)]
    user: AuthName,
    #[serde(default)]
    team: AuthName,
}

#[derive(Default, Deserialize)]
struct AuthName {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct CollectionsListResponse {
    #[serde(default)]
    data: Vec<ApiCollection>,
}

#[derive(Deserialize)]
struct ApiCollection {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CollectionTreeData {
    Array(Vec<ApiTreeNode>),
    Node(ApiTreeNode),
}

#[derive(Deserialize)]
struct CollectionTreeResponse {
    #[serde(default)]
    data: Option<CollectionTreeData>,
}

#[derive(Deserialize)]
struct ApiTreeNode {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    children: Vec<ApiTreeNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiOutlineDocument {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    url_id: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    collection_id: Option<String>,
    #[serde(default)]
    parent_document_id: Option<String>,
    #[serde(default)]
    revision: Option<u64>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    archived_at: Option<String>,
    #[serde(default)]
    deleted_at: Option<String>,
    #[serde(default)]
    template: bool,
}

impl ApiOutlineDocument {
    fn into_document(self) -> Option<OutlineDocument> {
        let id = self.id.filter(|s| !s.is_empty())?;
        Some(OutlineDocument {
            id,
            url_id: self.url_id.unwrap_or_default(),
            url: self.url.unwrap_or_default(),
            title: self.title.unwrap_or_else(|| "Untitled".to_owned()),
            text: self.text.unwrap_or_default(),
            collection_id: self.collection_id,
            parent_document_id: self.parent_document_id,
            revision: self.revision.unwrap_or(0),
            updated_at: self.updated_at.unwrap_or_default(),
            archived_at: self.archived_at,
            deleted_at: self.deleted_at,
            template: self.template,
        })
    }
}

#[derive(Deserialize)]
struct DocumentsListResponse {
    #[serde(default)]
    data: Vec<ApiOutlineDocument>,
    #[serde(default)]
    pagination: Option<ApiPagination>,
}

#[derive(Deserialize)]
struct ApiPagination {
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct DocumentInfoResponse {
    #[serde(default)]
    data: Option<ApiOutlineDocument>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CreateOutlineDoc<'a> {
    pub title: &'a str,
    pub text: &'a str,
    #[serde(rename = "collectionId")]
    pub collection_id: &'a str,
    #[serde(rename = "parentDocumentId", skip_serializing_if = "Option::is_none")]
    pub parent_document_id: Option<&'a str>,
    pub publish: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct UpdateOutlineDoc<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish: Option<bool>,
}

pub struct OutlineClient<'a, H: HostApi> {
    host: &'a H,
    base_url: String,
    token: String,
}

impl<'a, H: HostApi> OutlineClient<'a, H> {
    pub fn new(host: &'a H, base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            host,
            base_url: base_url.into(),
            token: token.into(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn origin(&self) -> String {
        extract_origin(&self.base_url)
    }

    fn post_rpc<P: Serialize, R: DeserializeOwned>(
        &self,
        endpoint: &str,
        payload: &P,
    ) -> Result<R, Error> {
        let url = format!("{}/api/{}", self.base_url.trim_end_matches('/'), endpoint);
        let json_bytes = serde_json::to_vec(payload).map_err(|e| Error::failed(e.to_string()))?;

        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_owned(), format!("Bearer {}", self.token));
        headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        headers.insert("Accept".to_owned(), "application/json".to_owned());

        let response = self
            .host
            .fetch(&FetchRequest {
                url,
                method: Some("POST".to_owned()),
                headers,
                body: Some(STANDARD.encode(&json_bytes)),
            })
            .map_err(|err| {
                if err.code == "denied" {
                    Error::new(
                        "denied",
                        format!(
                            "Network access denied for {}. Grant this server origin in RefMD Plugin Settings.",
                            self.origin()
                        ),
                    )
                } else {
                    err
                }
            })?;

        let raw_body = match response.body.as_deref() {
            Some(b64) if !b64.is_empty() => STANDARD
                .decode(b64)
                .map_err(|e| Error::failed(format!("invalid base64 HTTP body: {e}")))?,
            _ => Vec::new(),
        };

        if !(200..300).contains(&response.status) {
            let detail = serde_json::from_slice::<ApiErrorBody>(&raw_body)
                .ok()
                .and_then(|v| v.message.or(v.error))
                .unwrap_or_else(|| String::from_utf8_lossy(&raw_body).trim().to_owned());
            let code = if response.status == 429 {
                "rate_limited"
            } else if response.status == 404 {
                "not_found"
            } else if response.status == 401 || response.status == 403 {
                "denied"
            } else {
                "failed"
            };
            return Err(Error::new(
                code,
                format!(
                    "Outline API {endpoint} failed (HTTP {}): {}",
                    response.status,
                    if detail.is_empty() {
                        "empty response"
                    } else {
                        &detail
                    }
                ),
            ));
        }

        serde_json::from_slice::<R>(&raw_body)
            .map_err(|e| Error::failed(format!("Invalid JSON from Outline API {endpoint}: {e}")))
    }

    /// Calls `POST /api/auth.info` to verify credentials and server reachability.
    pub fn auth_info(&self) -> Result<AuthInfo, Error> {
        let resp: AuthInfoResponse = self.post_rpc("auth.info", &json!({}))?;
        Ok(AuthInfo {
            user_name: resp
                .data
                .user
                .name
                .unwrap_or_else(|| "Unknown User".to_owned()),
            team_name: resp.data.team.name.unwrap_or_else(|| "Outline".to_owned()),
        })
    }

    /// Lists all accessible collections via `POST /api/collections.list`.
    pub fn list_collections(&self) -> Result<Vec<OutlineCollection>, Error> {
        let mut collections = Vec::new();
        let mut offset = 0usize;

        for _ in 0..10 {
            let resp: CollectionsListResponse = self.post_rpc(
                "collections.list",
                &json!({
                    "limit": PAGE_LIMIT,
                    "offset": offset,
                }),
            )?;
            let count = resp.data.len();
            for item in resp.data {
                if let (Some(id), Some(name)) = (item.id, item.name) {
                    collections.push(OutlineCollection { id, name });
                }
            }
            if count < PAGE_LIMIT {
                break;
            }
            offset += count;
        }
        Ok(collections)
    }

    /// Fetches the authoritative nested document tree for a collection via
    /// `POST /api/collections.documents`.
    pub fn list_collection_tree(
        &self,
        collection_id: &str,
    ) -> Result<BTreeMap<String, OutlineTreeEntry>, Error> {
        let resp: CollectionTreeResponse =
            self.post_rpc("collections.documents", &json!({ "id": collection_id }))?;
        let mut entries = BTreeMap::new();
        match resp.data {
            Some(CollectionTreeData::Array(roots)) => {
                collect_tree_nodes(&roots, None, 0, &mut entries);
            }
            Some(CollectionTreeData::Node(root)) => {
                if root.id.as_deref().is_some_and(|s| !s.is_empty()) {
                    collect_tree_nodes(&[root], None, 0, &mut entries);
                } else {
                    collect_tree_nodes(&root.children, None, 0, &mut entries);
                }
            }
            None => {}
        }
        Ok(entries)
    }

    /// Fetches a single document via `POST /api/documents.info`.
    pub fn get_document(&self, id: &str) -> Result<OutlineDocument, Error> {
        let resp: DocumentInfoResponse = self.post_rpc("documents.info", &json!({ "id": id }))?;
        resp.data
            .and_then(ApiOutlineDocument::into_document)
            .ok_or_else(|| Error::new("not_found", format!("Outline document {id} not found")))
    }

    /// Lists all active (non-archived, non-deleted, non-template) documents in a
    /// Lists all non-archived, non-deleted, non-template documents in a
    /// collection, combining `collections.documents` (authoritative parent-child
    /// tree) with paginated `documents.list`. Any tree node absent from
    /// `documents.list` is returned in `missing_tree_ids` for lazy `documents.info`
    /// fetching.
    #[allow(dead_code)]
    pub fn list_collection_documents(
        &self,
        collection_id: &str,
    ) -> Result<CollectionSnapshot, Error> {
        self.list_collection_documents_budgeted(collection_id, None, || false)
    }

    /// Resumable, time-budgeted variant of [`Self::list_collection_documents`].
    ///
    /// Fetches `collections.documents` once (if `existing` is `None`), then
    /// paginates `documents.list` starting from `snapshot.next_offset`,
    /// checking `should_stop()` before each additional page so large or slow
    /// collections never exceed RefMD's 60-second sandbox deadline.
    pub fn list_collection_documents_budgeted<F: FnMut() -> bool>(
        &self,
        collection_id: &str,
        existing: Option<CollectionSnapshot>,
        mut should_stop: F,
    ) -> Result<CollectionSnapshot, Error> {
        let mut snapshot = match existing {
            Some(snap) => {
                if snap.listing_complete {
                    return Ok(snap);
                }
                snap
            }
            None => {
                let tree = self.list_collection_tree(collection_id)?;
                CollectionSnapshot {
                    tree,
                    listing_complete: false,
                    ..CollectionSnapshot::default()
                }
            }
        };

        let mut reached_end = false;

        for pages_this_chunk in 0..MAX_PAGES {
            if pages_this_chunk > 0 && should_stop() {
                break;
            }
            let resp: DocumentsListResponse = self.post_rpc(
                "documents.list",
                &json!({
                    "collectionId": collection_id,
                    "limit": PAGE_LIMIT,
                    "offset": snapshot.next_offset,
                    "sort": "createdAt",
                    "direction": "ASC",
                }),
            )?;
            let count = resp.data.len();
            if count == 0 {
                reached_end = true;
                break;
            }
            for item in resp.data {
                if let Some(doc) = item.into_document()
                    && doc.is_active()
                {
                    snapshot.docs.entry(doc.id.clone()).or_insert(doc);
                }
            }
            let page_limit = resp
                .pagination
                .and_then(|p| p.limit)
                .filter(|&v| v > 0)
                .unwrap_or(PAGE_LIMIT);
            snapshot.next_offset += count;
            if count < page_limit {
                reached_end = true;
                break;
            }
        }

        if reached_end || snapshot.next_offset >= MAX_PAGES * PAGE_LIMIT {
            // Overlay authoritative parent relationships from `collections.documents`
            // (including root moves where `entry.parent_id` is `None`) and record any
            // tree node missing from `documents.list` for lazy fetching.
            let mut missing: Vec<(usize, String)> = Vec::new();
            for (doc_id, entry) in &snapshot.tree {
                if let Some(doc) = snapshot.docs.get_mut(doc_id) {
                    doc.parent_document_id = entry.parent_id.clone();
                } else {
                    missing.push((entry.depth, doc_id.clone()));
                }
            }
            missing.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            snapshot.missing_tree_ids = missing.into_iter().map(|(_, id)| id).collect();
            snapshot.listing_complete = true;
        }

        Ok(snapshot)
    }

    /// Creates a new document in Outline via `POST /api/documents.create`.
    pub fn create_document(&self, req: &CreateOutlineDoc<'_>) -> Result<OutlineDocument, Error> {
        let resp: DocumentInfoResponse = self.post_rpc("documents.create", req)?;
        resp.data
            .and_then(ApiOutlineDocument::into_document)
            .ok_or_else(|| Error::failed("Outline documents.create returned no document"))
    }

    /// Updates an existing document in Outline via `POST /api/documents.update`.
    pub fn update_document(&self, req: &UpdateOutlineDoc<'_>) -> Result<OutlineDocument, Error> {
        let resp: DocumentInfoResponse = self.post_rpc("documents.update", req)?;
        resp.data
            .and_then(ApiOutlineDocument::into_document)
            .ok_or_else(|| Error::failed("Outline documents.update returned no document"))
    }

    /// Downloads an Outline attachment by UUID via `GET /api/attachments.redirect?id=<id>`,
    /// following redirects (without leaking the Outline Bearer token to cross-origin
    /// object storage like S3/R2/MinIO).
    pub fn download_attachment(
        &self,
        attachment_id: &str,
    ) -> Result<DownloadedAttachment, AttachmentError> {
        let mut url = format!(
            "{}/api/attachments.redirect?id={}",
            self.base_url.trim_end_matches('/'),
            attachment_id
        );
        let outline_origin = self.origin();

        for _ in 0..MAX_REDIRECT_HOPS {
            let cur_origin = extract_origin(&url);
            let mut headers = BTreeMap::new();
            headers.insert("Accept".to_owned(), "*/*".to_owned());
            if cur_origin.eq_ignore_ascii_case(&outline_origin) {
                headers.insert("Authorization".to_owned(), format!("Bearer {}", self.token));
            }

            let response = self
                .host
                .fetch(&FetchRequest {
                    url: url.clone(),
                    method: Some("GET".to_owned()),
                    headers,
                    body: None,
                })
                .map_err(|err| {
                    if err.code == "denied" {
                        AttachmentError::Denied {
                            origin: cur_origin.clone(),
                            message: err.message,
                        }
                    } else {
                        AttachmentError::Transient(err.message)
                    }
                })?;

            if (300..400).contains(&response.status) {
                let Some(location) = header_value(&response.headers, "location") else {
                    return Err(AttachmentError::Permanent(format!(
                        "Outline attachment {attachment_id} returned HTTP {} without Location header",
                        response.status
                    )));
                };
                url = resolve_redirect_url(&url, location)
                    .map_err(|e| AttachmentError::Permanent(e.message))?;
                continue;
            }

            if response.status == 429 {
                let retry_after_ms = header_value(&response.headers, "retry-after")
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(|secs| secs.saturating_mul(1_000).clamp(1_000, 5_000))
                    .unwrap_or(2_500);
                return Err(AttachmentError::RateLimited { retry_after_ms });
            }

            if response.status == 408 || response.status >= 500 {
                return Err(AttachmentError::Transient(format!(
                    "Outline attachment {attachment_id} temporary error (HTTP {})",
                    response.status
                )));
            }

            if !(200..300).contains(&response.status) {
                return Err(AttachmentError::Permanent(format!(
                    "Outline attachment {attachment_id} download failed (HTTP {})",
                    response.status
                )));
            }

            let Some(b64) = response.body.filter(|s| !s.is_empty()) else {
                return Err(AttachmentError::Permanent(format!(
                    "Outline attachment {attachment_id} returned empty body"
                )));
            };
            let approx_bytes = (b64.len() / 4) * 3;
            if approx_bytes == 0 || approx_bytes > MAX_ATTACHMENT_BYTES {
                return Err(AttachmentError::Permanent(format!(
                    "Outline attachment {attachment_id} size out of bounds ({approx_bytes} bytes)"
                )));
            }
            // Only decode the first 258 bytes (344 base64 chars) for magic-byte
            // sniffing instead of decoding multi-megabyte attachments in WASM.
            let prefix_len = (b64.len().min(344) / 4) * 4;
            let head_bytes = STANDARD.decode(&b64[..prefix_len]).map_err(|e| {
                AttachmentError::Permanent(format!("invalid base64 attachment body: {e}"))
            })?;

            let raw_ct = header_value(&response.headers, "content-type")
                .map(|ct| {
                    ct.split(';')
                        .next()
                        .unwrap_or(ct)
                        .trim()
                        .to_ascii_lowercase()
                })
                .unwrap_or_default();
            if raw_ct == "text/html" || raw_ct == "application/json" {
                return Err(AttachmentError::Permanent(format!(
                    "Outline attachment {attachment_id} returned unexpected content-type {raw_ct}"
                )));
            }

            let media_type = if raw_ct.starts_with("image/") {
                raw_ct
            } else if let Some(sniffed) = sniff_image_media_type(&head_bytes) {
                sniffed.to_owned()
            } else if !raw_ct.is_empty() && raw_ct != "application/octet-stream" {
                raw_ct
            } else {
                "application/octet-stream".to_owned()
            };

            let ext = extension_for_media_type(&media_type);
            let filename = header_value(&response.headers, "content-disposition")
                .and_then(parse_content_disposition_filename)
                .or_else(|| filename_from_url(&url))
                .map(|name| ensure_safe_filename(&name, attachment_id, ext))
                .unwrap_or_else(|| default_attachment_filename(attachment_id, ext));

            return Ok(DownloadedAttachment {
                filename,
                media_type,
                content_base64: b64,
            });
        }

        Err(AttachmentError::Permanent(format!(
            "Outline attachment {attachment_id} exceeded redirect limit"
        )))
    }
}

fn collect_tree_nodes(
    nodes: &[ApiTreeNode],
    parent_id: Option<&str>,
    depth: usize,
    out: &mut BTreeMap<String, OutlineTreeEntry>,
) {
    for node in nodes {
        let Some(id) = node.id.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let title = node.title.as_deref().unwrap_or("Untitled").to_owned();
        out.insert(
            id.to_owned(),
            OutlineTreeEntry {
                parent_id: parent_id.map(str::to_owned),
                title,
                depth,
            },
        );
        if !node.children.is_empty() {
            collect_tree_nodes(&node.children, Some(id), depth + 1, out);
        }
    }
}

fn header_value<'a>(headers: &'a Value, wanted: &str) -> Option<&'a str> {
    let obj = headers.as_object()?;
    for (k, v) in obj {
        if k.eq_ignore_ascii_case(wanted)
            && let Some(s) = v.as_str()
        {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn resolve_redirect_url(current: &str, location: &str) -> Result<String, Error> {
    let loc = location.trim();
    if loc.starts_with("https://") {
        return Ok(loc.to_owned());
    }
    if loc.starts_with('/') {
        return Ok(format!("{}{}", extract_origin(current), loc));
    }
    Err(Error::invalid(format!(
        "Unsupported non-HTTPS redirect location: {loc}"
    )))
}

fn sniff_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis")
    {
        return Some("image/avif");
    }
    let head = std::str::from_utf8(&bytes[..bytes.len().min(256)])
        .ok()
        .map(str::trim_start)
        .unwrap_or_default();
    if head.starts_with("<svg") || (head.starts_with("<?xml") && head.contains("<svg")) {
        return Some("image/svg+xml");
    }
    None
}

fn extension_for_media_type(media_type: &str) -> &'static str {
    match media_type {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/avif" => "avif",
        "image/bmp" => "bmp",
        _ => "bin",
    }
}

fn parse_content_disposition_filename(header: &str) -> Option<String> {
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some(rest) = trimmed.strip_prefix("filename*=") {
            let val = rest.trim().trim_matches('"');
            let raw = val.split("''").nth(1).unwrap_or(val);
            let decoded = percent_decode_lossy(raw);
            if !decoded.trim().is_empty() {
                return Some(decoded);
            }
        }
    }
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some(rest) = trimmed.strip_prefix("filename=") {
            let val = rest.trim().trim_matches('"');
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
    }
    None
}

fn filename_from_url(url: &str) -> Option<String> {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let last = without_query.rsplit('/').next()?;
    let decoded = percent_decode_lossy(last);
    if decoded.contains('.')
        && !decoded.starts_with("attachments.")
        && !decoded.starts_with("files.")
    {
        Some(decoded)
    } else {
        None
    }
}

fn default_attachment_filename(attachment_id: &str, ext: &str) -> String {
    let short: String = attachment_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(12)
        .collect();
    let stem = if short.is_empty() { "image" } else { &short };
    format!("outline-{stem}.{ext}")
}

fn ensure_safe_filename(raw: &str, attachment_id: &str, fallback_ext: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\r' | '\n' | '\0' => '_',
            _ => c,
        })
        .take(120)
        .collect();
    let cleaned = cleaned.trim().trim_matches('.');
    if cleaned.is_empty() {
        return default_attachment_filename(attachment_id, fallback_ext);
    }
    if cleaned.contains('.') {
        cleaned.to_owned()
    } else {
        format!("{cleaned}.{fallback_ext}")
    }
}

fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
