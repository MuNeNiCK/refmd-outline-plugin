//! Outline Wiki HTTPS RPC client (`POST /api/<method>`) and attachment
//! downloader built on top of RefMD's capability-checked `network.fetch`.

use std::collections::BTreeMap;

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
/// Tree nodes absent from `documents.list` are returned in `missing_tree_ids` so
/// the sync engine can fetch them lazily via `documents.info` within its time budget.
#[derive(Clone, Debug, Default)]
pub struct CollectionSnapshot {
    pub docs: BTreeMap<String, OutlineDocument>,
    pub tree: BTreeMap<String, OutlineTreeEntry>,
    pub missing_tree_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadedAttachment {
    pub filename: String,
    pub media_type: String,
    pub content_base64: String,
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
}

impl OutlineDocument {
    fn from_api_json(val: &Value) -> Option<Self> {
        let id = val.get("id")?.as_str()?.to_owned();
        Some(Self {
            id,
            url_id: val["urlId"].as_str().unwrap_or_default().to_owned(),
            url: val["url"].as_str().unwrap_or_default().to_owned(),
            title: val["title"].as_str().unwrap_or("Untitled").to_owned(),
            text: val["text"].as_str().unwrap_or_default().to_owned(),
            collection_id: val["collectionId"].as_str().map(str::to_owned),
            parent_document_id: val["parentDocumentId"].as_str().map(str::to_owned),
            revision: val["revision"].as_u64().unwrap_or(0),
            updated_at: val["updatedAt"].as_str().unwrap_or_default().to_owned(),
            archived_at: val["archivedAt"].as_str().map(str::to_owned),
            deleted_at: val["deletedAt"].as_str().map(str::to_owned),
        })
    }

    pub fn is_active(&self) -> bool {
        self.archived_at.is_none() && self.deleted_at.is_none()
    }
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
            let detail = serde_json::from_slice::<Value>(&raw_body)
                .ok()
                .and_then(|v| {
                    v["message"]
                        .as_str()
                        .or_else(|| v["error"].as_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| String::from_utf8_lossy(&raw_body).trim().to_owned());
            return Err(Error::failed(format!(
                "Outline API {endpoint} failed (HTTP {}): {}",
                response.status,
                if detail.is_empty() {
                    "empty response"
                } else {
                    &detail
                }
            )));
        }

        serde_json::from_slice::<R>(&raw_body)
            .map_err(|e| Error::failed(format!("Invalid JSON from Outline API {endpoint}: {e}")))
    }

    /// Calls `POST /api/auth.info` to verify credentials and server reachability.
    pub fn auth_info(&self) -> Result<AuthInfo, Error> {
        let resp: Value = self.post_rpc("auth.info", &json!({}))?;
        let user_name = resp["data"]["user"]["name"]
            .as_str()
            .unwrap_or("Unknown User")
            .to_owned();
        let team_name = resp["data"]["team"]["name"]
            .as_str()
            .unwrap_or("Outline")
            .to_owned();
        Ok(AuthInfo {
            user_name,
            team_name,
        })
    }

    /// Lists all accessible collections via `POST /api/collections.list`.
    pub fn list_collections(&self) -> Result<Vec<OutlineCollection>, Error> {
        let mut collections = Vec::new();
        let mut offset = 0usize;

        for _ in 0..10 {
            let resp: Value = self.post_rpc(
                "collections.list",
                &json!({
                    "limit": PAGE_LIMIT,
                    "offset": offset,
                }),
            )?;
            let Some(items) = resp["data"].as_array() else {
                break;
            };
            let count = items.len();
            for item in items {
                if let (Some(id), Some(name)) = (item["id"].as_str(), item["name"].as_str()) {
                    collections.push(OutlineCollection {
                        id: id.to_owned(),
                        name: name.to_owned(),
                    });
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
        let resp: Value =
            self.post_rpc("collections.documents", &json!({ "id": collection_id }))?;
        let mut entries = BTreeMap::new();
        if let Some(roots) = resp["data"].as_array() {
            collect_tree_nodes(roots, None, 0, &mut entries);
        } else if let Some(obj) = resp["data"].as_object()
            && let Some(children) = obj.get("children").and_then(Value::as_array)
        {
            if obj.get("id").and_then(Value::as_str).is_some() {
                collect_tree_nodes(std::slice::from_ref(&resp["data"]), None, 0, &mut entries);
            } else {
                collect_tree_nodes(children, None, 0, &mut entries);
            }
        }
        Ok(entries)
    }

    /// Fetches a single document via `POST /api/documents.info`.
    pub fn get_document(&self, id: &str) -> Result<OutlineDocument, Error> {
        let resp: Value = self.post_rpc("documents.info", &json!({ "id": id }))?;
        OutlineDocument::from_api_json(&resp["data"])
            .ok_or_else(|| Error::new("not_found", format!("Outline document {id} not found")))
    }

    /// Lists all active (non-archived, non-deleted) documents in a collection,
    /// combining `collections.documents` (authoritative parent-child tree) with
    /// paginated `documents.list`. Any tree node absent from `documents.list`
    /// is returned in `missing_tree_ids` for lazy `documents.info` fetching.
    pub fn list_collection_documents(
        &self,
        collection_id: &str,
    ) -> Result<CollectionSnapshot, Error> {
        let tree = self.list_collection_tree(collection_id)?;

        let mut by_id: BTreeMap<String, OutlineDocument> = BTreeMap::new();
        let mut offset = 0usize;

        for _ in 0..MAX_PAGES {
            let resp: Value = self.post_rpc(
                "documents.list",
                &json!({
                    "collectionId": collection_id,
                    "limit": PAGE_LIMIT,
                    "offset": offset,
                    "sort": "createdAt",
                    "direction": "ASC",
                }),
            )?;
            let Some(items) = resp["data"].as_array() else {
                break;
            };
            let count = items.len();
            if count == 0 {
                break;
            }
            for item in items {
                if let Some(doc) = OutlineDocument::from_api_json(item)
                    && doc.is_active()
                {
                    by_id.entry(doc.id.clone()).or_insert(doc);
                }
            }
            let page_limit = resp["pagination"]["limit"]
                .as_u64()
                .map(|v| v as usize)
                .filter(|&v| v > 0)
                .unwrap_or(PAGE_LIMIT);
            if count < page_limit {
                break;
            }
            offset += count;
        }

        // Overlay authoritative parent relationships from `collections.documents`
        // (including root moves where `entry.parent_id` is `None`) and record any
        // tree node missing from `documents.list` for lazy fetching.
        let mut missing: Vec<(usize, String)> = Vec::new();
        for (doc_id, entry) in &tree {
            if let Some(doc) = by_id.get_mut(doc_id) {
                doc.parent_document_id = entry.parent_id.clone();
            } else {
                missing.push((entry.depth, doc_id.clone()));
            }
        }
        missing.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let missing_tree_ids = missing.into_iter().map(|(_, id)| id).collect();

        Ok(CollectionSnapshot {
            docs: by_id,
            tree,
            missing_tree_ids,
        })
    }

    /// Creates a new document in Outline via `POST /api/documents.create`.
    pub fn create_document(&self, req: &CreateOutlineDoc<'_>) -> Result<OutlineDocument, Error> {
        let resp: Value = self.post_rpc("documents.create", req)?;
        OutlineDocument::from_api_json(&resp["data"])
            .ok_or_else(|| Error::failed("Outline documents.create returned no document"))
    }

    /// Updates an existing document in Outline via `POST /api/documents.update`.
    pub fn update_document(&self, req: &UpdateOutlineDoc<'_>) -> Result<OutlineDocument, Error> {
        let resp: Value = self.post_rpc("documents.update", req)?;
        OutlineDocument::from_api_json(&resp["data"])
            .ok_or_else(|| Error::failed("Outline documents.update returned no document"))
    }

    /// Downloads an Outline attachment by UUID via `GET /api/attachments.redirect?id=<id>`,
    /// following redirects (without leaking the Outline Bearer token to cross-origin
    /// object storage like S3/R2/MinIO).
    pub fn download_attachment(&self, attachment_id: &str) -> Result<DownloadedAttachment, Error> {
        let mut url = format!(
            "{}/api/attachments.redirect?id={}",
            self.base_url.trim_end_matches('/'),
            attachment_id
        );
        let outline_origin = self.origin();

        for _ in 0..MAX_REDIRECT_HOPS {
            let mut headers = BTreeMap::new();
            headers.insert("Accept".to_owned(), "*/*".to_owned());
            if extract_origin(&url).eq_ignore_ascii_case(&outline_origin) {
                headers.insert("Authorization".to_owned(), format!("Bearer {}", self.token));
            }

            let response = self.host.fetch(&FetchRequest {
                url: url.clone(),
                method: Some("GET".to_owned()),
                headers,
                body: None,
            })?;

            if (300..400).contains(&response.status) {
                let Some(location) = header_value(&response.headers, "location") else {
                    return Err(Error::failed(format!(
                        "Outline attachment {attachment_id} returned HTTP {} without Location header",
                        response.status
                    )));
                };
                url = resolve_redirect_url(&url, location)?;
                continue;
            }

            if !(200..300).contains(&response.status) {
                return Err(Error::failed(format!(
                    "Outline attachment {attachment_id} download failed (HTTP {})",
                    response.status
                )));
            }

            let Some(b64) = response.body.filter(|s| !s.is_empty()) else {
                return Err(Error::failed(format!(
                    "Outline attachment {attachment_id} returned empty body"
                )));
            };
            let approx_bytes = (b64.len() / 4) * 3;
            if approx_bytes == 0 || approx_bytes > MAX_ATTACHMENT_BYTES {
                return Err(Error::failed(format!(
                    "Outline attachment {attachment_id} size out of bounds ({approx_bytes} bytes)"
                )));
            }
            // Only decode the first 258 bytes (344 base64 chars) for magic-byte
            // sniffing instead of decoding multi-megabyte attachments in WASM.
            let prefix_len = (b64.len().min(344) / 4) * 4;
            let head_bytes = STANDARD
                .decode(&b64[..prefix_len])
                .map_err(|e| Error::failed(format!("invalid base64 attachment body: {e}")))?;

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
                return Err(Error::failed(format!(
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

        Err(Error::failed(format!(
            "Outline attachment {attachment_id} exceeded redirect limit"
        )))
    }
}

fn collect_tree_nodes(
    nodes: &[Value],
    parent_id: Option<&str>,
    depth: usize,
    out: &mut BTreeMap<String, OutlineTreeEntry>,
) {
    for node in nodes {
        let Some(id) = node["id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let title = node["title"].as_str().unwrap_or("Untitled").to_owned();
        out.insert(
            id.to_owned(),
            OutlineTreeEntry {
                parent_id: parent_id.map(str::to_owned),
                title,
                depth,
            },
        );
        if let Some(children) = node["children"].as_array() {
            collect_tree_nodes(children, Some(id), depth + 1, out);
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
