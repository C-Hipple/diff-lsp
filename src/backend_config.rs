//! Per-language backend settings from the editor's `initializationOptions.backends`:
//!
//! ```json
//! {"backends": {"python": {"command": "pyright-langserver", "args": ["--stdio"],
//!                          "settings": {"python": {"analysis": {}}}},
//!               "ruby": {"enabled": false}}}
//! ```
//!
//! Anything unset keeps the default from [`get_lsp_for_file_type`].  Invalid values
//! are logged and ignored.

use std::collections::HashMap;

use log::warn;
use serde_json::Value;
use strum::IntoEnumIterator;

use crate::{get_lsp_for_file_type, SupportedFileType};

/// Configuration of one language's backend.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BackendConfig {
    /// Never start a backend for this language.
    pub disabled: bool,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    /// Sent as `initializationOptions` in the backend's `initialize`.
    pub initialization_options: Option<Value>,
    /// Answers `workspace/configuration`, and is sent with `workspace/didChangeConfiguration`.
    pub settings: Option<Value>,
}

impl BackendConfig {
    /// The command and arguments to run for `file_type`.
    pub fn command_line(&self, file_type: SupportedFileType) -> (String, Vec<String>) {
        let (command, args) = get_lsp_for_file_type(file_type);
        (
            self.command.clone().unwrap_or(command),
            self.args.clone().unwrap_or_else(|| split_args(args)),
        )
    }

    /// The `initializationOptions` for `file_type`'s backend.  rust-analyzer expects
    /// its settings there as well, so they are used if no explicit options are set.
    pub fn initialization_options_for(&self, file_type: SupportedFileType) -> Option<Value> {
        self.initialization_options.clone().or_else(|| {
            let settings = self.settings.as_ref()?;
            match file_type {
                SupportedFileType::Rust => settings.get("rust-analyzer").cloned(),
                _ => None,
            }
        })
    }

    fn from_value(language: &str, value: &Value) -> Self {
        let mut config = Self::default();
        let Some(fields) = value.as_object() else {
            warn!("backends.{} must be an object; using defaults", language);
            return config;
        };
        for (key, value) in fields {
            // Editors may send unset options as null.
            if value.is_null() {
                continue;
            }
            let valid = match key.as_str() {
                "enabled" => value.as_bool().map(|b| config.disabled = !b),
                "command" => value
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| config.command = Some(s.to_string())),
                "args" => string_array(value).map(|args| config.args = Some(args)),
                "initializationOptions" => {
                    config.initialization_options = Some(value.clone());
                    Some(())
                }
                "settings" => value
                    .is_object()
                    .then(|| config.settings = Some(value.clone())),
                _ => {
                    warn!("Unknown option backends.{}.{}", language, key);
                    continue;
                }
            };
            if valid.is_none() {
                warn!("Invalid backends.{}.{}; using the default", language, key);
            }
        }
        config
    }
}

fn string_array(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// Splits a single argument string on whitespace.
pub fn split_args(args: Option<String>) -> Vec<String> {
    args.iter()
        .flat_map(|a| a.split_whitespace())
        .map(str::to_string)
        .collect()
}

/// The key for `file_type` under `backends`: `rust`, `go`, `typescript`, `cpp`, ...
pub fn language_key(file_type: SupportedFileType) -> String {
    format!("{:?}", file_type).to_lowercase()
}

/// The configured backends; languages that aren't mentioned get the defaults.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BackendConfigs(HashMap<SupportedFileType, BackendConfig>);

impl BackendConfigs {
    pub fn from_initialization_options(options: Option<&Value>) -> Self {
        let mut configs = HashMap::new();
        match options.and_then(|o| o.get("backends")) {
            None | Some(Value::Null) => (),
            Some(Value::Object(backends)) => {
                for (key, value) in backends {
                    match SupportedFileType::iter().find(|ft| language_key(*ft) == *key) {
                        Some(_) if value.is_null() => (),
                        Some(file_type) => {
                            configs.insert(file_type, BackendConfig::from_value(key, value));
                        }
                        None => warn!("Unknown language {:?} in backends", key),
                    }
                }
            }
            Some(_) => warn!("backends must be an object; using defaults"),
        }
        BackendConfigs(configs)
    }

    pub fn get(&self, file_type: SupportedFileType) -> BackendConfig {
        self.0.get(&file_type).cloned().unwrap_or_default()
    }
}

/// The value of a dotted `section` (`python.analysis`) in `settings`: all of the
/// settings without a section, null if there's no such section.
pub fn lookup_section(settings: Option<&Value>, section: Option<&str>) -> Value {
    let path = section.unwrap_or("");
    path.split('.')
        .filter(|_| !path.is_empty())
        .try_fold(settings, |value, key| Some(value?.get(key)))
        .flatten()
        .cloned()
        .unwrap_or(Value::Null)
}

/// The result for a `workspace/configuration` request: one value per requested item.
pub fn configuration_result(settings: Option<&Value>, params: Option<&Value>) -> Value {
    let items = params
        .and_then(|p| p.get("items"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    items
        .iter()
        .map(|item| lookup_section(settings, item.get("section").and_then(Value::as_str)))
        .collect()
}
