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

use crate::backend_config::language_key;
use crate::SupportedFileType;

const BACKEND_KEY: &str = "diffLspBackend";

/// Marks an item returned by the backend for `file_type`.
pub fn tag_item(mut item: CallHierarchyItem, file_type: SupportedFileType) -> CallHierarchyItem {
    let mut data = json!({ BACKEND_KEY: language_key(file_type) });
    if let Some(original) = item.data.take() {
        data["data"] = original;
    }
    item.data = Some(data);
    item
}

/// Undoes [`tag_item`].  `None` for an item that isn't one of ours.
pub fn untag_item(mut item: CallHierarchyItem) -> Option<(SupportedFileType, CallHierarchyItem)> {
    let mut data = item.data.take()?;
    let name = data.get(BACKEND_KEY)?.as_str()?;
    let file_type = SupportedFileType::iter().find(|ft| language_key(*ft) == name)?;
    item.data = data.get_mut("data").map(Value::take);
    Some((file_type, item))
}
