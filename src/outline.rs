//! Outline Wiki HTTPS RPC client (`POST /api/<method>`) built on top of
//! RefMD's capability-checked `network.fetch` host function.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use refmd_plugin_sdk::Error;
use refmd_plugin_sdk::host::FetchRequest;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::extract_origin;
use crate::host_bridge::HostApi;

const PAGE_LIMIT: usize = 100;
const MAX_PAGES: usize = 50;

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

    /// Lists all active (non-archived, non-deleted) documents in a collection.
    pub fn list_collection_documents(
        &self,
        collection_id: &str,
    ) -> Result<Vec<OutlineDocument>, Error> {
        let mut out = Vec::new();
        let mut offset = 0usize;

        for _ in 0..MAX_PAGES {
            let resp: Value = self.post_rpc(
                "documents.list",
                &json!({
                    "collectionId": collection_id,
                    "limit": PAGE_LIMIT,
                    "offset": offset,
                    "sort": "updatedAt",
                    "direction": "DESC",
                }),
            )?;
            let Some(items) = resp["data"].as_array() else {
                break;
            };
            let count = items.len();
            for item in items {
                if let Some(doc) = OutlineDocument::from_api_json(item)
                    && doc.is_active()
                {
                    out.push(doc);
                }
            }
            if count < PAGE_LIMIT {
                break;
            }
            offset += count;
        }
        Ok(out)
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
}
