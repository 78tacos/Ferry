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

use std::path::Path;

use crate::engine::{EntryStream, RestoreContext};
use crate::error::Result;
use crate::infrastructure::known_folders::expand_environment;
use crate::infrastructure::paths;
use crate::infrastructure::registry::{REG_EXPAND_SZ, REG_SZ, RegKey, decode_string};
use crate::model::InventoryItem;

/// True when `value` can sit inside a tool's own double quotes (`name="…"`, `/n"…"`) without breaking out of them
/// or being read as a new switch.
pub(crate) fn is_safe_quoted_value(value: Option<&str>) -> bool {
    match value {
        None | Some("") => true,
        Some(v) => !v.starts_with('-') && !v.contains(['"', '\r', '\n']),
    }
}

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

/// `root` plus `relative`, for a relative path taken from a package. None when `relative` is rooted, contains a
/// ".." segment, or the full path of the result leaves `root`: entry names are not authenticated, so they must not
/// be able to write outside the folder the migrator chose.
pub(crate) fn try_combine_under(root: &str, relative: &str) -> Option<String> {
    if root.is_empty() || is_rooted(relative) || has_parent_segment(relative) {
        return None;
    }
    let combined = paths::join(root, relative);
    let root_full = std::path::absolute(Path::new(root)).ok()?;
    let combined_full = std::path::absolute(Path::new(&combined)).ok()?;
    stays_under(&root_full.to_string_lossy(), &combined_full.to_string_lossy()).then_some(combined)
}

pub(crate) fn is_rooted(path: &str) -> bool {
    let b = path.as_bytes();
    // Joining drops the destination when the relative part is rooted ("C:\...", "\Windows", "C:foo").
    !b.is_empty() && (b[0] == b'\\' || b[0] == b'/' || (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()))
}

/// Package paths use either separator. ".." anywhere in them walks out of the destination.
fn has_parent_segment(path: &str) -> bool {
    path.split(['\\', '/']).any(|segment| segment == "..")
}

/// True when `candidate` is `root` or a child of it (case-insensitive, trailing separators ignored).
fn stays_under(root: &str, candidate: &str) -> bool {
    let root = root.trim_end_matches('\\');
    let candidate = candidate.trim_end_matches('\\');
    if root.is_empty() {
        return false;
    }
    if candidate.eq_ignore_ascii_case(root) {
        return true;
    }
    paths::starts_with_ci(candidate, &format!("{root}\\"))
}

/// The destination for one package entry. None when `relative` would leave `root`: the entry is counted as a
/// failed file, its content is discarded, and the rest of the restore continues.
pub(crate) fn join_under(
    ctx: &RestoreContext,
    item: &InventoryItem,
    entry: &mut EntryStream,
    root: &str,
    relative: &str,
) -> Result<Option<String>> {
    if let Some(path) = try_combine_under(root, relative) {
        return Ok(Some(path));
    }
    let shown = if relative.is_empty() { entry.name().to_string() } else { relative.to_string() };
    ctx.results.file_failed(item, &shown, "it points outside the destination folder, so it was not restored.");
    entry.skip()?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_values_reject_breakout_characters() {
        for (value, safe) in [
            (Some("Cafe WiFi"), true),
            (Some("it's fine"), true),
            (Some("My-Network"), true),
            (Some("カフェ"), true),
            (Some(""), true),
            (None, true),
            (Some(" -still a name"), true),
            (Some("a\"b"), false),
            (Some("a\nb"), false),
            (Some("a\rb"), false),
            (Some("a\r\nb"), false),
            (Some("-flag"), false),
            (Some("-"), false),
        ] {
            assert_eq!(is_safe_quoted_value(value), safe, "{value:?}");
        }
    }

    #[test]
    fn relative_paths_stay_inside_the_destination() {
        let parent = crate::packaging::tests::temp_dir("paths");
        let dest = parent.join("Dest");
        std::fs::create_dir_all(&dest).unwrap();
        let dest = dest.to_string_lossy().into_owned();

        let inside = try_combine_under(&format!("{dest}\\"), r"notes\a.txt").unwrap();
        assert!(paths::ends_with_ci(&inside, r"Dest\notes\a.txt"), "{inside}");
        assert!(try_combine_under(&format!("{dest}\\"), "notes/readme.txt").is_some());

        assert!(try_combine_under(&dest, r"..\outside.txt").is_none());
        assert!(try_combine_under(&dest, r"..\..\..\Windows\System32\x.dll").is_none());
        assert!(try_combine_under(&dest, r"sub\..\file.txt").is_none());
        assert!(try_combine_under(r"C:\Users\alex\Documents", r"..\..\..\Windows\System32\x.dll").is_none());
        assert!(try_combine_under(r"C:\Users\alex\Documents", r"C:\Windows\System32\x.dll").is_none());
        assert!(try_combine_under(r"C:\Users\alex\Documents", r"\Windows\System32\x.dll").is_none());
        assert!(try_combine_under(&dest, &parent.join("outside.txt").to_string_lossy()).is_none());
        let _ = std::fs::remove_dir_all(parent);
    }
}
