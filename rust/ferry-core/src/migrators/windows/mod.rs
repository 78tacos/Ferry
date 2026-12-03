//! Windows settings: Wi-Fi, printers, mapped drives, look and feel, fonts, default apps and environment variables.

mod default_apps;
mod environment;
mod fonts;
mod mapped_drives;
mod personalization;
mod printers;
mod wifi;

pub use default_apps::DefaultAppsMigrator;
pub use environment::EnvironmentMigrator;
pub use fonts::FontsMigrator;
pub use mapped_drives::MappedDrivesMigrator;
pub use personalization::PersonalizationMigrator;
pub use printers::PrintersMigrator;
pub use wifi::WifiMigrator;


use crate::infrastructure::known_folders::expand_environment;
use crate::infrastructure::registry::{REG_EXPAND_SZ, REG_SZ, RegKey, decode_string};

pub(crate) use super::join_under;
pub(crate) use crate::infrastructure::package_paths::is_rooted;
pub(crate) use crate::infrastructure::process::is_safe_quoted_value;

/// A string value the way .NET's `RegistryKey.GetValue` returns one: REG_SZ as stored, REG_EXPAND_SZ expanded,
/// None for other types.
pub(crate) fn get_sz(key: &RegKey, name: &str) -> Option<String> {
    let raw = key.get_raw(name).ok()?;
    match raw.kind {
        REG_SZ => Some(decode_string(&raw.bytes)),
        REG_EXPAND_SZ => Some(expand_environment(&decode_string(&raw.bytes))),
        _ => None,
    }
}

/// A REG_SZ or REG_EXPAND_SZ value without expanding it.
pub(crate) fn get_sz_unexpanded(key: &RegKey, name: &str) -> Option<String> {
    let raw = key.get_raw(name).ok()?;
    matches!(raw.kind, REG_SZ | REG_EXPAND_SZ).then(|| decode_string(&raw.bytes))
}

/// Compact JSON text, as 1.0 stored in item properties (`Json.ToText(value, indented: false)`).
pub(crate) fn compact_json<T: serde::Serialize + ?Sized>(value: &T) -> String {
    String::from_utf8(crate::json::to_bytes(value)).expect("serde_json writes UTF-8")
}

/// The Windows folder (C:\Windows).
pub(crate) fn windows_dir() -> String {
    std::env::var("SystemRoot").or_else(|_| std::env::var("windir")).unwrap_or_else(|_| r"C:\Windows".into())
}
