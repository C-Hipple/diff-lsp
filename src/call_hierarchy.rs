//! Remembers which backend a call hierarchy item came from.
//!
//! `callHierarchy/incomingCalls` and `outgoingCalls` name a source file, not
//! the diff buffer, and the file's extension doesn't always say which backend
//! to ask (clangd started for C++ returns items in `.h` files).  So items carry
//! their backend in `data`, which clients send back untouched, wrapped around
//! the backend's own `data`.

use serde_json::{json, Value};
use strum::IntoEnumIterator;
use tower_lsp::lsp_types::CallHierarchyItem;

use crate::SupportedFileType;

const BACKEND_KEY: &str = "diffLspBackend";

/// Marks an item returned by the backend for `file_type`.
pub fn tag_item(mut item: CallHierarchyItem, file_type: SupportedFileType) -> CallHierarchyItem {
    let mut data = json!({ BACKEND_KEY: format!("{:?}", file_type) });
    if let Some(original) = item.data.take() {
        data["data"] = original;
    }
    item.data = Some(data);
    item
}

/// Undoes [`tag_item`].  An item without a tag is returned as it is, with the
/// backend guessed from its file's extension.
pub fn untag_item(mut item: CallHierarchyItem) -> (Option<SupportedFileType>, CallHierarchyItem) {
    let tagged = item
        .data
        .as_ref()
        .and_then(|data| data.get(BACKEND_KEY))
        .and_then(Value::as_str)
        .and_then(|name| SupportedFileType::iter().find(|ft| format!("{:?}", ft) == name));
    if tagged.is_none() {
        let file_type = SupportedFileType::from_filename(item.uri.path().to_string());
        return (file_type, item);
    }
    item.data = item
        .data
        .as_mut()
        .and_then(|data| data.get_mut("data"))
        .map(Value::take);
    (tagged, item)
}
