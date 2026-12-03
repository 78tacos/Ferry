//! Per-user shell folders (Documents, Desktop…), as named in the User Shell Folders registry key.

use std::fs;
use std::path::Path;

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_System, FOLDERID_Windows, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::GUID;

use crate::infrastructure::paths::{self, replace_ci};
use crate::infrastructure::registry::RegKey;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KnownFolder {
    pub key: &'static str,
    pub display_name: &'static str,
    pub registry_value: &'static str,
    pub default_relative_path: &'static str,
    pub is_user_content: bool,
}

const fn kf(
    key: &'static str,
    display: &'static str,
    value: &'static str,
    rel: &'static str,
    user: bool,
) -> KnownFolder {
    KnownFolder { key, display_name: display, registry_value: value, default_relative_path: rel, is_user_content: user }
}

pub const DESKTOP: KnownFolder = kf("Desktop", "Desktop", "Desktop", "Desktop", true);
pub const DOCUMENTS: KnownFolder = kf("Documents", "Documents", "Personal", "Documents", true);
pub const DOWNLOADS: KnownFolder =
    kf("Downloads", "Downloads", "{374DE290-123F-4565-9164-39C4925E467B}", "Downloads", true);
pub const PICTURES: KnownFolder = kf("Pictures", "Pictures", "My Pictures", "Pictures", true);
pub const MUSIC: KnownFolder = kf("Music", "Music", "My Music", "Music", true);
pub const VIDEOS: KnownFolder = kf("Videos", "Videos", "My Video", "Videos", true);
pub const FAVORITES: KnownFolder = kf("Favorites", "Favorites", "Favorites", "Favorites", true);
pub const LINKS: KnownFolder = kf("Links", "Links", "{BFB9D5E0-C6A9-404C-B2B2-AE6DB6AF4968}", "Links", true);
pub const CONTACTS: KnownFolder =
    kf("Contacts", "Contacts", "{56784854-C6CB-462B-8169-88E350ACB882}", "Contacts", true);
pub const SAVED_GAMES: KnownFolder =
    kf("SavedGames", "Saved Games", "{4C5C32FF-BB9D-43B0-B5B4-2D72E54EAAA4}", "Saved Games", true);
pub const SEARCHES: KnownFolder =
    kf("Searches", "Searches", "{7D1D3A04-DEBB-4115-95CF-2F29DA2920DA}", "Searches", true);
pub const ROAMING_APP_DATA: KnownFolder =
    kf("RoamingAppData", "AppData (Roaming)", "AppData", r"AppData\Roaming", false);
pub const LOCAL_APP_DATA: KnownFolder = kf("LocalAppData", "AppData (Local)", "Local AppData", r"AppData\Local", false);
pub const START_MENU: KnownFolder =
    kf("StartMenu", "Start Menu", "Start Menu", r"AppData\Roaming\Microsoft\Windows\Start Menu", false);

pub const USER_CONTENT: [KnownFolder; 11] =
    [DESKTOP, DOCUMENTS, DOWNLOADS, PICTURES, MUSIC, VIDEOS, FAVORITES, LINKS, CONTACTS, SAVED_GAMES, SEARCHES];

pub const ALL: [KnownFolder; 14] = [
    DESKTOP,
    DOCUMENTS,
    DOWNLOADS,
    PICTURES,
    MUSIC,
    VIDEOS,
    FAVORITES,
    LINKS,
    CONTACTS,
    SAVED_GAMES,
    SEARCHES,
    ROAMING_APP_DATA,
    LOCAL_APP_DATA,
    START_MENU,
];

/// A shell folder of this PC (Windows, Program Files, the all-users Start menu...), or "" when Windows doesn't
/// have it, like .NET's Environment.GetFolderPath.
pub fn machine_folder(id: &GUID) -> String {
    // SAFETY: SHGetKnownFolderPath returns a NUL-terminated string allocated with CoTaskMemAlloc, freed here once
    // copied.
    unsafe {
        match SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) {
            Ok(path) => {
                let text = path.to_string().unwrap_or_default();
                CoTaskMemFree(Some(path.0 as *const _));
                text
            }
            Err(_) => String::new(),
        }
    }
}

/// The Windows folder (C:\Windows), from the shell rather than %SystemRoot%, which the caller's environment can
/// change.
pub fn windows_dir() -> String {
    non_empty_or(machine_folder(&FOLDERID_Windows), r"C:\Windows")
}

/// The System32 folder, found the same way as [`windows_dir`].
pub fn system_dir() -> String {
    non_empty_or(machine_folder(&FOLDERID_System), r"C:\Windows\System32")
}

fn non_empty_or(path: String, fallback: &str) -> String {
    if path.is_empty() { fallback.to_string() } else { path }
}

pub fn by_key(key: &str) -> Option<KnownFolder> {
    ALL.iter().copied().find(|f| f.key.eq_ignore_ascii_case(key))
}

const SHELL_FOLDERS_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders";

/// Resolves a user's folder from their own hive, expanding %USERPROFILE% to *their* profile (not ours). Falls back
/// to the default location under the profile when the hive is unavailable.
pub fn resolve(folder: KnownFolder, profile_path: &str, user_hive: Option<&RegKey>) -> String {
    if let Some(hive) = user_hive {
        if let Some(raw) = hive.open(SHELL_FOLDERS_KEY).ok().and_then(|k| k.get_text(folder.registry_value)) {
            return expand_for_user(&raw, profile_path);
        }
    }
    paths::join(profile_path, folder.default_relative_path)
}

pub fn expand_for_user(raw: &str, profile_path: &str) -> String {
    let home_path = if profile_path.len() > 2 { &profile_path[2..] } else { profile_path };
    let mut expanded = replace_ci(raw, "%USERPROFILE%", profile_path);
    expanded = replace_ci(&expanded, "%APPDATA%", &paths::join(profile_path, r"AppData\Roaming"));
    expanded = replace_ci(&expanded, "%LOCALAPPDATA%", &paths::join(profile_path, r"AppData\Local"));
    expanded = replace_ci(&expanded, "%HOMEPATH%", home_path);
    expand_environment(&expanded).trim_end_matches('\\').to_string()
}

/// Expands %VARIABLES% from this process's environment, leaving unknown ones as they are (like Windows does).
pub fn expand_environment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                match (!name.is_empty()).then(|| std::env::var(name).ok()).flatten() {
                    Some(value) => {
                        out.push_str(&value);
                        rest = &after[end + 1..];
                    }
                    None => {
                        out.push('%');
                        rest = after;
                    }
                }
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Root folders of every OneDrive account the user has set up (personal and work/school).
pub fn one_drive_roots(user_hive: Option<&RegKey>, profile_path: &str) -> Vec<String> {
    let mut roots: Vec<String> = Vec::new();
    if let Some(accounts) = user_hive.and_then(|h| h.open(r"Software\Microsoft\OneDrive\Accounts").ok()) {
        for name in accounts.subkey_names().unwrap_or_default() {
            if let Some(folder) = accounts.open(&name).ok().and_then(|a| a.get_text("UserFolder")) {
                roots.push(folder.trim_end_matches('\\').to_string());
            }
        }
    }
    if roots.is_empty() {
        // No hive access: fall back to the conventional folder names.
        if let Ok(entries) = fs::read_dir(profile_path) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if e.path().is_dir() && paths::starts_with_ci(&name, "OneDrive") {
                    roots.push(e.path().to_string_lossy().into_owned());
                }
            }
        }
    }
    let mut unique: Vec<String> = Vec::new();
    for r in roots {
        if !unique.iter().any(|u| u.eq_ignore_ascii_case(&r)) {
            unique.push(r);
        }
    }
    unique
}

pub fn is_under(path: &str, root: &str) -> bool {
    paths::is_under(Path::new(path), Path::new(root))
}
