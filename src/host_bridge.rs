//! Host API abstraction over `refmd_plugin_sdk::host`, enabling deterministic
//! unit and integration testing outside WebAssembly while compiling to zero-cost
//! direct SDK calls on `wasm32-wasip1`.

use refmd_plugin_sdk::Error;
use refmd_plugin_sdk::host::{
    CreateAttachment, CreateDocument, CreatedAttachment, CreatedDocument, CreatedFolder, DataPlace,
    Document, DocumentSummary, EditDocument, FetchRequest, FetchResponse, FolderSummary,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

pub trait HostApi {
    fn documents_list(&self, workspace: Option<&str>) -> Result<Vec<DocumentSummary>, Error>;
    fn folders_list(&self, workspace: Option<&str>) -> Result<Vec<FolderSummary>, Error>;
    fn document_get(&self, document: &str) -> Result<Document, Error>;
    fn document_create(&self, request: &CreateDocument) -> Result<CreatedDocument, Error>;
    fn document_edit(&self, request: &EditDocument) -> Result<(), Error>;
    fn document_rename(&self, document: &str, title: &str) -> Result<(), Error>;
    fn document_move(&self, document: &str, parent: Option<&str>) -> Result<(), Error>;
    fn folder_create(
        &self,
        workspace: &str,
        title: &str,
        parent: Option<&str>,
    ) -> Result<CreatedFolder, Error>;
    fn attachment_create(&self, request: &CreateAttachment) -> Result<CreatedAttachment, Error>;
    fn data_get_raw(&self, place: &DataPlace) -> Result<Value, Error>;
    fn data_set_raw(&self, place: &DataPlace, value: &Value) -> Result<(), Error>;
    fn credential_get(&self, name: &str) -> Result<Option<String>, Error>;
    fn credential_set(&self, name: &str, value: Option<&str>) -> Result<(), Error>;
    fn fetch(&self, request: &FetchRequest) -> Result<FetchResponse, Error>;
    fn notify(&self, title: &str, body: &str) -> Result<(), Error>;
    fn progress_set(&self, label: &str, current: Option<u64>, total: Option<u64>);
    fn settings_get_raw(&self) -> Result<Value, Error>;
    fn settings_set_raw(&self, value: &Value) -> Result<(), Error>;
    fn time_now(&self) -> Result<u64, Error>;
}

pub fn data_get<H: HostApi, T: DeserializeOwned>(
    host: &H,
    place: &DataPlace,
) -> Result<Option<T>, Error> {
    let raw = host.data_get_raw(place)?;
    if raw.is_null() {
        return Ok(None);
    }
    serde_json::from_value(raw)
        .map(Some)
        .map_err(|e| Error::failed(e.to_string()))
}

pub fn data_set<H: HostApi, T: Serialize>(
    host: &H,
    place: &DataPlace,
    value: &T,
) -> Result<(), Error> {
    let raw = serde_json::to_value(value).map_err(|e| Error::failed(e.to_string()))?;
    host.data_set_raw(place, &raw)
}

pub fn settings_get<H: HostApi, T: DeserializeOwned>(host: &H) -> Result<Option<T>, Error> {
    let raw = host.settings_get_raw()?;
    if raw.is_null() {
        return Ok(None);
    }
    serde_json::from_value(raw)
        .map(Some)
        .map_err(|e| Error::failed(e.to_string()))
}

pub fn settings_set<H: HostApi, T: Serialize>(host: &H, value: &T) -> Result<(), Error> {
    let raw = serde_json::to_value(value).map_err(|e| Error::failed(e.to_string()))?;
    host.settings_set_raw(&raw)
}

pub fn save_text_if_changed<H: HostApi>(
    host: &H,
    document: &str,
    next_text: &str,
) -> Result<bool, Error> {
    let current = host.document_get(document)?.text;
    if current == next_text {
        return Ok(false);
    }
    host.document_edit(&EditDocument::replace_range(
        document,
        0,
        current.len(),
        next_text,
    ))?;
    Ok(true)
}

/// Production host backed by `refmd_plugin_sdk`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SdkHost;

impl HostApi for SdkHost {
    fn documents_list(&self, workspace: Option<&str>) -> Result<Vec<DocumentSummary>, Error> {
        refmd_plugin_sdk::host::documents_list(workspace)
    }

    fn folders_list(&self, workspace: Option<&str>) -> Result<Vec<FolderSummary>, Error> {
        refmd_plugin_sdk::host::folders_list(workspace)
    }

    fn document_get(&self, document: &str) -> Result<Document, Error> {
        refmd_plugin_sdk::host::document_get(document)
    }

    fn document_create(&self, request: &CreateDocument) -> Result<CreatedDocument, Error> {
        refmd_plugin_sdk::host::document_create(request)
    }

    fn document_edit(&self, request: &EditDocument) -> Result<(), Error> {
        refmd_plugin_sdk::host::document_edit(request)
    }

    fn document_rename(&self, document: &str, title: &str) -> Result<(), Error> {
        refmd_plugin_sdk::host::document_rename(document, title)
    }

    fn document_move(&self, document: &str, parent: Option<&str>) -> Result<(), Error> {
        refmd_plugin_sdk::host::document_move(document, parent)
    }

    fn folder_create(
        &self,
        workspace: &str,
        title: &str,
        parent: Option<&str>,
    ) -> Result<CreatedFolder, Error> {
        refmd_plugin_sdk::host::folder_create(workspace, title, parent)
    }

    fn attachment_create(&self, request: &CreateAttachment) -> Result<CreatedAttachment, Error> {
        refmd_plugin_sdk::host::attachment_create(request)
    }

    fn data_get_raw(&self, place: &DataPlace) -> Result<Value, Error> {
        Ok(refmd_plugin_sdk::host::data_get::<Value>(place)?.unwrap_or(Value::Null))
    }

    fn data_set_raw(&self, place: &DataPlace, value: &Value) -> Result<(), Error> {
        refmd_plugin_sdk::host::data_set(place, value)
    }

    fn credential_get(&self, name: &str) -> Result<Option<String>, Error> {
        refmd_plugin_sdk::host::credential_get(name)
    }

    fn credential_set(&self, name: &str, value: Option<&str>) -> Result<(), Error> {
        refmd_plugin_sdk::host::credential_set(name, value)
    }

    fn fetch(&self, request: &FetchRequest) -> Result<FetchResponse, Error> {
        refmd_plugin_sdk::host::fetch(request)
    }

    fn notify(&self, title: &str, body: &str) -> Result<(), Error> {
        refmd_plugin_sdk::host::notify(title, body)
    }

    fn progress_set(&self, label: &str, current: Option<u64>, total: Option<u64>) {
        let payload = serde_json::json!({
            "label": label,
            "current": current,
            "total": total,
        });
        let _ = refmd_plugin_sdk::call::<_, Value>("progress.set", &payload);
    }

    fn settings_get_raw(&self) -> Result<Value, Error> {
        Ok(refmd_plugin_sdk::host::settings_get::<Value>()?.unwrap_or(Value::Null))
    }

    fn settings_set_raw(&self, value: &Value) -> Result<(), Error> {
        refmd_plugin_sdk::host::settings_set(value)
    }

    fn time_now(&self) -> Result<u64, Error> {
        refmd_plugin_sdk::host::time_now()
    }
}
